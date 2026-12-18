use super::*;

impl Runtime {
    pub(in crate::app) fn usage(&self) -> &crate::chat::Usage {
        &self.snapshot.usage
    }

    pub(in crate::app) fn completion_token(&self) -> Option<completion::Token> {
        let caret = self.composer.cursor();
        // A selection is text the reader is about to act on, not a word they
        // are still spelling.
        if caret.selection.is_some() {
            return None;
        }
        let token = self.composer.with_line(caret.position.line, |line| {
            completion::Token::at(
                &line.text,
                caret.position,
                &completion::sigils(&self.snapshot),
                || {
                    (0..caret.position.line).all(|earlier| {
                        self.composer
                            .with_line(earlier, |line| line.text.trim().is_empty())
                            .unwrap_or(false)
                    })
                },
            )
        })??;
        (self.completion.dismissed != Some((token.line, token.start))).then_some(token)
    }

    /// The word the caret is naming something with and the rows offered for
    /// it, or `None` while there is nothing to offer.
    pub(in crate::app) fn completion(
        &self,
    ) -> Option<(completion::Token, Vec<completion::Candidate<'_>>)> {
        let mut token = self.completion_token()?;
        let rows = if token.sigil == '@' {
            self.file_suggestions
                .candidates(&self.session.launch.recipe.working_directory, &token.query)
        } else {
            completion::candidates(&self.snapshot, &token)
        };
        token.fit(&rows);
        (!rows.is_empty()).then_some((token, rows))
    }

    pub(in crate::app) fn file_completion_word(&self) -> Option<(usize, usize)> {
        self.completion_token()
            .filter(|token| token.sigil == '@')
            .map(|token| (token.line, token.start))
    }

    pub(in crate::app) fn file_suggestion_failure(&self) -> Option<std::borrow::Cow<'static, str>> {
        self.file_suggestions
            .failure_message(&self.session.launch.recipe.working_directory)
    }

    /// A new listing can move the highlighted path while the reader browses.
    pub(in crate::app) fn finish_file_suggestions(
        &mut self,
        request: file_suggestions::Request,
        result: Result<file_suggestions::ReadResult, file_suggestions::ReadError>,
    ) -> Option<f32> {
        if !self.is_visible() {
            self.file_suggestions.discard_answer(&request);
            return None;
        }
        let checkout = &self.session.launch.recipe.working_directory;
        let token = result
            .is_ok()
            .then(|| self.completion_token())
            .flatten()
            .filter(|token| token.sigil == '@');
        let highlighted = token.as_ref().and_then(|token| {
            let rows = self.file_suggestions.candidates(checkout, &token.query);
            let index = self
                .completion
                .highlighted
                .min(rows.len().saturating_sub(1));
            rows.get(index).map(|row| row.name.to_owned())
        });
        if !self
            .file_suggestions
            .finish(checkout, request, result, Instant::now())
        {
            return None;
        }

        let token = token?;
        let rows = self.file_suggestions.candidates(checkout, &token.query);
        let Some(index) = highlighted.and_then(|path| rows.iter().position(|row| row.name == path))
        else {
            return self.completion.restart(false).then_some(0.0);
        };
        self.completion.highlighted = index;
        let (row, viewport, inset) = view::completion_extent(rows.len());
        let offset = crate::interaction::selection_offset(
            inset + index as f32 * row,
            row,
            viewport,
            rows.len() as f32 * row + 2.0 * inset,
            self.completion.offset(),
        );
        let previous = self.completion.replace_offset(offset);
        (offset != previous).then_some(offset)
    }

    /// Puts `insertion` over `token` as one edit of the draft, which ends any
    /// history browsing and invalidates attachment positions read before it.
    pub(in crate::app) fn apply_completion(&mut self, token: &completion::Token, insertion: &str) {
        let before = self.composer.selection_span();
        let inline = self.inline_references();
        if let Some(change) = completion::apply(&mut self.composer, token, insertion) {
            self.composer_undo.record(
                change,
                crate::editor_history::EditKind::Other,
                before,
                self.composer.cursor(),
                std::time::Instant::now(),
            );
        }
        self.reconcile_references(inline, TrayPlace::BesideReferences);
        self.named_in_draft();
    }

    /// Settles the draft after a name was put in it: the edit moved text
    /// under any attachment placed by position, ends the completion and
    /// history walk it came from, and leaves the tray marking the image the
    /// caret is now on.
    pub(in crate::app) fn named_in_draft(&mut self) {
        self.mutate_attachment_draft(draft_input::Mutation::Replace(self.target.into()));
        self.dictation_lost_place();
        self.completion = completion::State::default();
        self.revision = self.revision.wrapping_add(1);
        self.end_history_walk();
        // The caret moved with the name, onto or off an image's reference.
        self.follow_caret_reference();
    }

    /// Retain exact receipt metadata across take-back, queue edits and retry.
    pub(in crate::app) fn merge_attachments(
        &mut self,
        attachments: impl IntoIterator<Item = Attachment>,
    ) {
        let before = self.attachments.len();
        for attachment in attachments {
            if !self
                .attachments
                .iter()
                .any(|old| match (&old.reference, &attachment.reference) {
                    (Some(a), Some(b)) => a.id == b.id && a.device == b.device,
                    (None, None) => old.path == attachment.path,
                    _ => false,
                })
            {
                self.attachments.push(attachment);
            }
        }
        draft_images::forget(&mut self.detached_attachments, &self.attachments);
        if self.reference_counts.is_none() {
            self.refresh_reference_counts();
        }
        self.sync_thumbnails();
        if self.attachments.len() != before {
            self.revision = self.revision.wrapping_add(1);
        }
    }

    /// Legacy test/helper files carry no inferred identity.
    #[cfg(test)]
    pub(in crate::app) fn attach(&mut self, paths: impl IntoIterator<Item = PathBuf>) {
        self.merge_attachments(paths.into_iter().map(Attachment::file));
    }

    /// Every edit is measured: the undo history records it, pending image
    /// insertions follow it, and the images whose references it touched
    /// follow the text.
    pub(in crate::app) fn composer_action(&mut self, action: text_editor::Action) {
        let scrolled = matches!(action, text_editor::Action::Scroll { .. });
        match action {
            text_editor::Action::Edit(edit) => {
                let revision_before = self.revision;
                self.revision = self.revision.wrapping_add(1);
                let previous_typing = self.completion_typing.take();
                let typed = matches!(edit, text_editor::Edit::Insert(_));
                self.end_history_walk();
                // An edit takes an image's reference whole or not at all.
                // Undo returns to the cursor as the edit found it once whole,
                // not to the reference a Backspace beside it selects.
                self.keep_references_whole(draft_images::Toward::Outward);
                let before = self.composer.selection_span();
                if let Some(live) = self.live_references()
                    && let Some(whole) = draft_images::deleted_whole(&self.composer, &live, &edit)
                {
                    attachment_draft::move_to(&mut self.composer, whole);
                }
                let kind =
                    draft_images::kind(&edit, self.composer.selection_span().selection.is_some());
                if self.reference_counts.is_none() {
                    self.refresh_reference_counts();
                }
                if let Some(change) = attachment_draft::edit(&mut self.composer, edit) {
                    self.reconcile_changed_references(&change);
                    self.mutate_attachment_draft(draft_input::Mutation::Text(&change));
                    self.dictation_edited(&change);
                    if typed {
                        self.completion_typing = completion::Typing::extend(
                            previous_typing,
                            revision_before,
                            self.revision,
                            &change,
                        );
                    }
                    self.composer_undo.record(
                        change,
                        kind,
                        before,
                        self.composer.cursor(),
                        std::time::Instant::now(),
                    );
                }
            }
            other => {
                // A step ends where the caret leaves it.
                if !scrolled {
                    self.composer_undo.seal();
                }
                let toward = match &other {
                    text_editor::Action::Move(motion) | text_editor::Action::Select(motion) => {
                        Some(draft_images::Toward::of(*motion))
                    }
                    text_editor::Action::Click(_) | text_editor::Action::Drag(_) => {
                        Some(draft_images::Toward::Nearer)
                    }
                    text_editor::Action::SelectWord
                    | text_editor::Action::SelectLine
                    | text_editor::Action::SelectAll => Some(draft_images::Toward::Outward),
                    // Scrolling and clearing a selection move no end.
                    text_editor::Action::Scroll { .. }
                    | text_editor::Action::ClearSelection
                    | text_editor::Action::Edit(_) => None,
                };
                self.composer.perform(other);
                if let Some(toward) = toward {
                    self.keep_references_whole(toward);
                }
            }
        }
        self.settle_restored_notice();
        // Scrolling leaves the caret where it was.
        if !scrolled {
            self.follow_caret_reference();
        }
    }

    /// The numbers of the draft's images, which the caret and selection keep
    /// whole; `None` while it holds none.
    pub(in crate::app) fn live_references(&self) -> Option<HashSet<u64>> {
        let live = draft_images::live_numbers(&self.attachments);
        (!live.is_empty()).then_some(live)
    }

    /// Moves the end of the cursor the reader moved out of any image's
    /// reference it landed inside, `toward` one of its sides, and the other
    /// end of a selection outward, so a selection holds references whole.
    pub(in crate::app) fn keep_references_whole(&mut self, toward: draft_images::Toward) {
        if let Some(live) = self.live_references()
            && let Some(whole) = draft_images::whole(&self.composer, &live, toward)
        {
            attachment_draft::move_to(&mut self.composer, whole);
        }
    }

    /// Attaches the images a paste brought from another draft, whose
    /// references it put in this one; see [`draft_images::Copied`]. Those
    /// this chat can't take stay text, and the composer says why.
    pub(in crate::app) fn carry_images(&mut self, carried: attachment_inserts::CarriedImages) {
        let holds = |attachments: &[Attachment], image: &Attachment| {
            attachments.iter().any(|held| {
                held.reference.as_ref().map(|r| r.id) == image.reference.as_ref().map(|r| r.id)
            })
        };
        let fits: Vec<Attachment> = carried
            .into_images()
            .into_iter()
            .filter(|image| !holds(&self.attachments, image))
            .collect();
        if fits.is_empty() {
            return;
        }
        if !self.accepts_draft_attachments() {
            let labels = fits.iter().map(Attachment::label).collect();
            if let Some(note) = not_attached(labels, IMAGES_NOT_ACCEPTED) {
                self.note_attempt(note);
            }
            return;
        }
        self.merge_attachments(fits);
        self.follow_caret_reference();
    }

    pub(in crate::app) fn forget_unused_reference_counts(&mut self) {
        if !draft_images::tracked(&self.attachments, &self.detached_attachments) {
            self.reference_counts = None;
        }
    }

    pub(in crate::app) fn refresh_reference_counts(&mut self) {
        self.reference_counts =
            draft_images::tracked(&self.attachments, &self.detached_attachments)
                .then(|| draft_images::ReferenceCounts::read(&self.composer));
    }

    /// Which tracked images are named before a bulk draft operation.
    pub(in crate::app) fn inline_references(&mut self) -> Option<HashSet<uuid::Uuid>> {
        if self.reference_counts.is_none() {
            self.refresh_reference_counts();
        }
        let counts = self.reference_counts.as_ref()?;
        Some(
            draft_images::references(&self.attachments, &self.detached_attachments)
                .filter(|reference| counts.contains(reference.number))
                .map(|reference| reference.id)
                .collect(),
        )
    }

    pub(in crate::app) fn reconcile_changed_references(
        &mut self,
        change: &crate::editor_history::TextChange,
    ) {
        let Some(counts) = &mut self.reference_counts else {
            return;
        };
        let previous = counts.update(&self.composer, change);
        if previous.is_empty() {
            return;
        }
        let references = draft_images::references(&self.attachments, &self.detached_attachments);
        let before = references
            .filter(|reference| {
                previous
                    .get(&reference.number)
                    .copied()
                    .unwrap_or_else(|| counts.contains(reference.number))
            })
            .map(|reference| reference.id)
            .collect();
        self.reconcile_named_references(&before, TrayPlace::BesideReferences);
    }

    /// Brings the attachments in line with the text after a bulk edit.
    /// Answers whether the edit brought back any image.
    pub(in crate::app) fn reconcile_references(
        &mut self,
        inline: Option<HashSet<uuid::Uuid>>,
        place: TrayPlace,
    ) -> bool {
        self.refresh_reference_counts();
        inline.is_some_and(|inline| self.reconcile_named_references(&inline, place))
    }

    pub(in crate::app) fn reconcile_named_references(
        &mut self,
        inline: &HashSet<uuid::Uuid>,
        place: TrayPlace,
    ) -> bool {
        let Some(counts) = self.reference_counts.as_ref() else {
            return false;
        };
        // An image a reference brings back is not refused for the current
        // model, as the images the draft holds are not dropped when the
        // model changes: undo restores the draft as it was, which may be
        // before the provider has said what it takes.
        let reconciled = draft_images::reconcile_by(
            inline,
            &mut self.attachments,
            &mut self.detached_attachments,
            |reference| counts.contains(reference.number),
        );
        draft_images::place_restored(
            &self.composer,
            &mut self.attachments,
            &reconciled.restored,
            place,
        );
        if reconciled.changed {
            self.sync_thumbnails();
            self.revision = self.revision.wrapping_add(1);
        }
        !reconciled.restored.is_empty()
    }

    /// Steps the composer's undo history back, or forward with `redo`. The
    /// images whose references the step moves go and come with them.
    /// Answers whether there was a step.
    pub(in crate::app) fn undo_composer(&mut self, redo: bool) -> bool {
        let inline = self.inline_references();
        // An insertion still loading, and where dictation writes next,
        // follow the step's text as they follow any edit; only one whose
        // place the step rewrote is given up.
        let track_inputs = self.attachment_inserts.has_jobs()
            || self.attachment_inserts.admission.has_pending_send();
        let mut edited = false;
        let mut cleanup = draft_input::Cleanup::default();
        let admission = &mut self.attachment_inserts.admission;
        let mut observe = |change: &crate::editor_history::TextChange| {
            edited = true;
            let step = admission.mutate(
                draft_input::Mutation::Text(change),
                attachment_draft::mapped,
            );
            cleanup.cancelled.extend(step.cancelled);
            cleanup.retry = cleanup.retry.take().or(step.retry);
        };
        let mut draft = draft_images::Draft {
            text: draft_images::Buffer(&mut self.composer),
            observe_edit: if track_inputs {
                Some(&mut observe)
            } else {
                None
            },
            followers: self
                .dictation
                .as_mut()
                .map_or_else(Vec::new, dictation::Pane::places),
            attachments: &mut self.attachments,
            changed: false,
        };
        let replay = if redo {
            self.composer_undo.redo(&mut draft)
        } else {
            self.composer_undo.undo(&mut draft)
        };
        if replay == crate::editor_history::Replay::Empty {
            return false;
        }
        let changed = draft.changed;
        if !edited {
            self.mutate_attachment_draft(draft_input::Mutation::Attachments);
        }
        self.cleanup_attachment_input(cleanup);
        if changed {
            self.sync_thumbnails();
        }
        // Undo returns an image the undone edit took out, to the place it
        // left; Redo replays an edit made by hand, which placed it by the text.
        let place = if redo {
            TrayPlace::BesideReferences
        } else {
            TrayPlace::Saved
        };
        self.reconcile_references(inline, place);
        self.completion.restart(true);
        self.revision = self.revision.wrapping_add(1);
        self.end_history_walk();
        self.settle_restored_notice();
        self.follow_caret_reference();
        true
    }

    /// The image whose `[Image N]` reference holds the caret, which its tile
    /// marks so the reader can tell which picture the text names.
    pub(in crate::app) fn follow_caret_reference(&mut self) {
        self.caret_reference = draft_images::at_caret(&self.composer, &self.attachments);
    }

    /// The restored-messages notice describes the draft; once the reader
    /// has cleared the draft away, there is nothing left for it to describe.
    pub(in crate::app) fn settle_restored_notice(&mut self) {
        if self.restored_waiting.is_some()
            && self.attachments.is_empty()
            && (0..self.composer.line_count()).all(|index| {
                self.composer
                    .with_line(index, |line| line.text.trim().is_empty())
                    == Some(true)
            })
        {
            self.restored_waiting = None;
        }
    }

    /// Takes every `[Image N]` of `token` out of the text as one undo step,
    /// which detaches its image. Answers whether the text held one.
    pub(in crate::app) fn remove_image_token(&mut self, token: &str) -> bool {
        let text = self.composer.text();
        let found: Vec<usize> = text.match_indices(token).map(|(at, _)| at).collect();
        if found.is_empty() {
            return false;
        }
        let excerpt = attachment_draft::excerpt(
            &self.composer,
            0,
            self.composer.line_count().saturating_sub(1),
        );
        let inline = self.inline_references();
        let started = self.composer.selection_span();
        let mut changes = Vec::new();
        for offset in found.into_iter().rev() {
            let current = self.composer.selection_span();
            attachment_draft::move_to(
                &mut self.composer,
                text_editor::Cursor {
                    position: excerpt.position(offset + token.len()),
                    selection: Some(excerpt.position(offset)),
                },
            );
            if let Some(change) = attachment_draft::edit(
                &mut self.composer,
                text_editor::Edit::Paste(Arc::new(String::new())),
            ) {
                self.mutate_attachment_draft(draft_input::Mutation::Text(&change));
                self.dictation_edited(&change);
                if let Some(mapped) = attachment_draft::mapped(current, &change) {
                    attachment_draft::move_to(&mut self.composer, mapped);
                }
                changes.push(change);
            }
        }
        // Removing a tile is one step, whose undo brings the image back with
        // every reference to it.
        self.composer_undo.record_group(
            changes,
            started,
            self.composer.cursor(),
            std::time::Instant::now(),
        );
        self.reconcile_references(inline, TrayPlace::BesideReferences);
        self.end_history_walk();
        true
    }

    /// Removes the tray's `index`th attachment as one undoable step. An image
    /// goes the way its reference does: taking every `[Image N]` for it out
    /// of the text detaches it. One the text holds no reference to, and a
    /// file, the step takes off the tray itself. Answers whether it went.
    pub(in crate::app) fn remove_attachment(&mut self, index: usize) -> bool {
        let Some(attachment) = self.attachments.get(index) else {
            return false;
        };
        let token = attachment
            .reference
            .as_ref()
            .map(|reference| reference.token());
        if !token.is_some_and(|token| self.remove_image_token(&token)) {
            let Some(removed) = draft_images::remove(&mut self.attachments, index) else {
                return false;
            };
            self.composer_undo.record_effect(
                removed,
                self.composer.selection_span(),
                std::time::Instant::now(),
            );
            // Like any edit, it makes the message shown the draft.
            self.end_history_walk();
            self.forget_unused_reference_counts();
        }
        self.mutate_attachment_draft(draft_input::Mutation::Attachments);
        self.sync_thumbnails();
        self.revision = self.revision.wrapping_add(1);
        self.settle_restored_notice();
        self.follow_caret_reference();
        true
    }

    /// The draft's attachments leave with the draft, when it is sent or held,
    /// and so does what the restored-messages notice said about it.
    /// Their previews stay: the message they leave with shows them until
    /// the conversation has it, and the next sync lets them go.
    pub(in crate::app) fn take_attachments(&mut self) -> Vec<Attachment> {
        self.clear_composer_notes();
        self.restored_waiting = None;
        self.opening_attachment = None;
        let attachments = std::mem::take(&mut self.attachments);
        self.forget_unused_reference_counts();
        attachments
    }

    pub(in crate::app) fn replace_attachments(
        &mut self,
        attachments: Vec<Attachment>,
    ) -> Vec<Attachment> {
        let old = std::mem::replace(&mut self.attachments, attachments);
        if old != self.attachments {
            self.mutate_attachment_draft(draft_input::Mutation::Attachments);
        }
        // The counts follow the text alone, so ones already read still hold;
        // a draft given its images after its text, as a restored one is,
        // reads them now, or its images would stand in the tray rather than
        // as chips until the first edit.
        if self.reference_counts.is_some() {
            self.forget_unused_reference_counts();
        } else {
            self.refresh_reference_counts();
        }
        self.sync_thumbnails();
        old
    }

    /// Previews for the draft's images and for those of the reader's
    /// messages shown ahead of the conversation, the draft's first.
    pub(in crate::app) fn sync_thumbnails(&mut self) {
        if self
            .opening_attachment
            .as_ref()
            .is_some_and(|(_, attachment)| !self.attachments.contains(attachment))
        {
            self.opening_attachment = None;
        }
        let shown = self
            .queued
            .iter()
            .map(|queued| &queued.prompt)
            .chain(
                self.commands
                    .unconfirmed()
                    .iter()
                    .map(|unconfirmed| &unconfirmed.outgoing)
                    .chain(self.commands.outgoing())
                    .filter(|outgoing| outgoing.in_transcript())
                    .map(|outgoing| &outgoing.prompt),
            )
            .flat_map(|prompt| &prompt.attachments);
        let attachments: Vec<&Attachment> = shown.chain(&self.attachments).collect();
        self.thumbnails.sync(attachments);
    }

    /// Puts a message that was waiting back in the composer, ahead of
    /// whatever was typed after it, with the files it was queued with.
    pub(in crate::app) fn take_back(
        &mut self,
        text: &str,
        attachments: Vec<Attachment>,
        queued: PromptMode,
    ) {
        self.prepend_to_draft(text, attachments);
        self.resend = Some(queued);
    }

    pub(super) fn restore_refused_omp_prompt(
        &mut self,
        prompt: prompt::LocalPrompt,
        source: Option<cagents_ui_composer::history::RecoverySource>,
    ) {
        let text = prompt.text().to_owned();
        let attachments = prompt.attachments;
        if let Some(source) = source.filter(|source| source != self.history.recovery_source()) {
            self.history
                .remember_recoverable_for(source, text, attachments);
            return;
        }
        if self.has_unsent_words_or_attachments() || self.history.is_browsing() {
            self.history.remember_recoverable(text, attachments);
            self.note(
                "At the start of the composer, press Up to recall the refused prompt.".into(),
            );
        } else {
            self.show_refused_prompt(text, attachments);
        }
        self.prepare_local_prompt();
    }

    /// Puts `text` in the composer ahead of whatever is typed there, with the
    /// caret at its end, and adds `attachments` before the draft's own.
    pub(in crate::app) fn prepend_to_draft(&mut self, text: &str, attachments: Vec<Attachment>) {
        self.prepend_to_draft_with_selection(text, attachments, false);
    }

    pub(in crate::app) fn prepend_to_draft_with_selection(
        &mut self,
        text: &str,
        attachments: Vec<Attachment>,
        keep_selection: bool,
    ) {
        if self.history.recalling_recoverable() {
            self.restore_unsent_after_recall();
        }
        let text = text.trim_end();
        let draft = self.unsent_text();
        let draft_empty = if keep_selection {
            draft.is_empty()
        } else {
            draft.trim().is_empty()
        };
        let combined = match (text.is_empty(), draft_empty) {
            (_, true) => text.to_owned(),
            (true, false) => draft,
            (false, false) => format!("{text}\n{draft}"),
        };
        let mut composer = text_editor::Content::with_text(&combined);
        // The caret lands where revising the message continues from.
        let last = text.lines().next_back().unwrap_or_default();
        composer.move_to(text_editor::Cursor {
            position: text_editor::Position {
                line: text.lines().count().saturating_sub(1),
                // A column counts bytes of its line.
                column: last.len(),
            },
            selection: None,
        });
        if keep_selection && !draft_empty {
            pending_admission::keep_selection_after_insert(
                self.unsent_composer(),
                &mut composer,
                0,
            );
        }
        self.replace_draft(composer);
        // The draft a walk through sent messages set aside is in `combined`,
        // and its attachments rather than the recalled message's follow it.
        let shown = self.replace_attachments(attachments);
        let later = self.history.take_draft_attachments().unwrap_or(shown);
        self.merge_attachments(later);
    }

    /// The provider queue as it should be saved: what the provider last said
    /// it holds, less what has already come back to the composer. A parked
    /// runtime does not refresh its snapshot, so the connection is asked.
    pub(in crate::app) fn waiting_messages(&self) -> Vec<chat::QueuedMessage> {
        self.waiting_messages_in(&self.latest_snapshot())
    }

    pub(in crate::app) fn latest_snapshot(&self) -> Arc<Snapshot> {
        self.handle()
            .map_or_else(|| Arc::clone(&self.snapshot), |handle| handle.snapshot())
    }

    pub(in crate::app) fn waiting_messages_in(
        &self,
        snapshot: &Snapshot,
    ) -> Vec<chat::QueuedMessage> {
        if self.complete_exit_queue {
            return Vec::new();
        }
        snapshot
            .queued_messages
            .iter()
            .filter(|message| !self.queue_taken_back(&message.id))
            .cloned()
            .collect()
    }

    /// Opens the queue if it is folded and has emptied, so the next message
    /// is not hidden as it arrives.
    pub(in crate::app) fn unfold_emptied_queue(&mut self) {
        if self.queue_collapsed && self.queue_is_empty() {
            self.queue_collapsed = false;
        }
    }

    /// Whether the queue docked on the composer has no row: the same
    /// sources [`Self::queue_view`] lists, in the same way.
    pub(in crate::app) fn queue_is_empty(&self) -> bool {
        self.snapshot
            .queued_messages
            .iter()
            .all(|queued| self.queue_taken_back(&queued.id))
            && self
                .commands
                .unconfirmed()
                .iter()
                .all(|unconfirmed| unconfirmed.outgoing.in_transcript())
            && self
                .commands
                .accepted()
                .chain(self.commands.unsent())
                .all(|outgoing| outgoing.in_transcript())
            && self.followups.is_empty()
    }

    pub(in crate::app) fn queue_taken_back(&self, id: &str) -> bool {
        self.taken_back.iter().any(|taken| taken == id)
            || self
                .restored_queue
                .as_ref()
                .is_some_and(|receipt| receipt.source == self.session.id && receipt.contains(id))
    }

    /// Only a provider-confirmed exit ends the queue. A disconnected owner
    /// can still be running, even while the pane offers to reconnect.
    pub(in crate::app) fn restore_exited_queue(&mut self) -> bool {
        let snapshot = self.latest_snapshot();
        if self.complete_exit_queue
            || !snapshot.exited
            || self.session.closes_without_hosted_actor()
        {
            return false;
        }

        self.restore_confirmed_queue(
            &snapshot,
            &snapshot.queued_messages,
            RecoveredDelivery::for_provider_exit(self.session.launch.provider),
        )
    }

    /// Reconcile the exact exit queue against the draft and transcript, then
    /// keep its IDs with the draft so replay after restart is idempotent.
    pub(super) fn restore_confirmed_queue(
        &mut self,
        snapshot: &Snapshot,
        queue: &[chat::QueuedMessage],
        delivery: RecoveredDelivery,
    ) -> bool {
        if queue.is_empty() {
            return false;
        }
        let source = self.session.id;
        let mut restored = Vec::new();
        let mut receipt_changed = false;
        if self
            .restored_queue
            .as_ref()
            .is_some_and(|receipt| receipt.source != source)
        {
            self.restored_queue = None;
        }
        for message in queue {
            if !self.queue_taken_back(&message.id) && !queue_message_in_history(snapshot, message) {
                restored.push(message.clone());
            }
            if !message.editable {
                continue;
            }
            let receipt = self.restored_queue.get_or_insert_with(|| RestoredQueue {
                source,
                ids: Vec::new(),
            });
            receipt_changed |= receipt.remember(&message.id);
        }
        let changed = receipt_changed || !restored.is_empty();
        if let Some((text, attachments, notice)) = RestoredWaiting::collect(&restored, delivery) {
            self.insert_recovered_queue(&text, attachments);
            self.restored_waiting = Some(notice.including(self.restored_waiting));
        }
        changed
    }

    pub(in crate::app) fn insert_recovered_queue(
        &mut self,
        text: &str,
        attachments: Vec<Attachment>,
    ) {
        if text.is_empty() && attachments.is_empty() {
            return;
        }
        let (bytes, files) = if matches!(self.queue_draft_position, QueueDraftPosition::Beginning) {
            let boundary = (text.len(), attachments.len());
            self.prepend_to_draft_with_selection(text, attachments, true);
            boundary
        } else {
            if self.history.recalling_recoverable() {
                self.restore_unsent_after_recall();
            }
            let mut draft = self.unsent_text();
            let existing = self.unsent_attachments().to_vec();
            let (offset, file_offset) = match self.queue_draft_position {
                QueueDraftPosition::AfterRecovered {
                    revision,
                    bytes,
                    files,
                } if revision == self.revision
                    && draft.is_char_boundary(bytes)
                    && files <= existing.len() =>
                {
                    (bytes, files)
                }
                // An edit can replace the old prefix. Preserve the complete
                // draft and put the new receipt after whatever remains.
                _ => (draft.len(), existing.len()),
            };
            let mut end = offset;
            if !text.is_empty() {
                let before = offset > 0 && !draft[..offset].ends_with('\n');
                let after = offset < draft.len() && !draft[offset..].starts_with('\n');
                let separator = if before { "\n" } else { "" };
                let insertion = format!("{separator}{text}");
                draft.insert_str(offset, &insertion);
                end += insertion.len();
                if after {
                    draft.insert(end, '\n');
                }
            }
            let before_caret = &draft[..end];
            let mut composer = text_editor::Content::with_text(&draft);
            composer.move_to(text_editor::Cursor {
                position: text_editor::Position {
                    line: before_caret.bytes().filter(|byte| *byte == b'\n').count(),
                    column: before_caret.rsplit('\n').next().unwrap_or_default().len(),
                },
                selection: None,
            });
            pending_admission::keep_selection_after_insert(
                self.unsent_composer(),
                &mut composer,
                offset,
            );
            self.replace_edited_draft(composer);
            let previous_count = existing.len();
            self.replace_attachments(existing);
            self.merge_attachments(attachments);
            let added = self.attachments.len() - previous_count;
            self.attachments[file_offset..].rotate_right(added);
            (end, file_offset + added)
        };
        self.queue_draft_position = QueueDraftPosition::AfterRecovered {
            revision: self.revision,
            bytes,
            files,
        };
    }

    /// Returns to the composer the messages a provider that did not come back
    /// was holding. They are never sent from here: the provider may have
    /// started on any of them before it went, so the reader decides.
    pub(in crate::app) fn restore_waiting(&mut self, messages: Vec<chat::QueuedMessage>) {
        if let Some((text, attachments, notice)) =
            RestoredWaiting::collect(&messages, RecoveredDelivery::Uncertain)
        {
            self.prepend_to_draft_with_selection(&text, attachments, true);
            self.restored_waiting = Some(notice.including(self.restored_waiting));
        }
    }

    /// Holds `text` for the turn after the running one, as a message written
    /// in the composer and queued would be.
    #[cfg(test)]
    pub(in crate::app) fn hold_followup(&mut self, text: String) {
        let id = self.next_written;
        self.next_written += 1;
        let anchor = self.held_prompt_anchor();
        self.followups
            .push(Followup::new(id, text, Vec::new(), anchor));
        let _ = self.present();
    }

    pub(in crate::app) fn discard_superseded_resumes(&mut self) -> bool {
        if self.resume_guards.is_empty() || !self.commands.is_idle() {
            return false;
        }
        let snapshot = self.latest_snapshot();
        let provider = self.session.launch.provider;
        let before = self.followups.len();
        self.followups.retain(|followup| {
            !self.resume_guards.iter().any(|guard| {
                guard.id == followup.id
                    && (!guard.point.matches_launch(&self.session.launch)
                        || guard.point.advanced_in(provider, &snapshot))
            })
        });
        self.resume_guards.retain(|guard| {
            self.followups
                .iter()
                .any(|followup| followup.id == guard.id)
        });
        if before == self.followups.len() {
            return false;
        }
        let _ = self.present();
        true
    }

    /// Returns every held follow-up to the composer, in the order written.
    pub(in crate::app) fn restore_followups(&mut self) {
        if self.return_followups() {
            let _ = self.present();
        }
    }

    /// [`Self::restore_followups`], leaving the pane to be presented by its
    /// caller. Whether there were any.
    pub(in crate::app) fn return_followups(&mut self) -> bool {
        if self.followups.is_empty() {
            return false;
        }
        let (text, attachments) = self.combined_followups();
        self.followups.clear();
        self.take_back(&text, attachments, PromptMode::Queue);
        true
    }

    /// The held follow-ups as the one prompt they are sent as: their text in
    /// order, and each file once.
    pub(in crate::app) fn combined_followups(&self) -> (String, Vec<Attachment>) {
        combine_followups(self.followups.iter())
    }

    /// Whether a command is carrying held follow-ups to the provider.
    pub(in crate::app) fn followups_sending(&self) -> bool {
        self.commands.carrying_followups()
    }

    /// Whether the held follow-up `id` is on its way to the provider, and so
    /// no longer the reader's to take back or remove.
    pub(in crate::app) fn followup_sending(&self, id: u64) -> bool {
        self.commands
            .iter()
            .any(|pending| pending.followups.contains(&id))
    }

    /// Whether `message`, held by the provider, can return to the composer.
    /// One already with the agent cannot be withdrawn.
    pub(in crate::app) fn provider_take_back(&self, message: &chat::QueuedMessage) -> bool {
        message.delivery != chat::QueueDelivery::WithAgent
            && !self.provider_stopped()
            && self.snapshot.capabilities.queue_remove
            && message.editable
            && !self.taken_back.contains(&message.id)
            && !self.is_recalling(&message.id)
    }

    pub(in crate::app) fn is_recalling(&self, id: &str) -> bool {
        self.recalling.iter().any(|recall| recall.message.id == id)
    }

    /// Settles each message asked back or removed against what the provider
    /// now says. One the provider keeps is said at the composer, where it
    /// was asked for: the conversation itself did nothing wrong.
    pub(in crate::app) fn settle_recalls(&mut self, snapshot: &Snapshot) {
        let label = self.session.launch.provider.label();
        let mut kept = None;
        for recall in std::mem::take(&mut self.recalling) {
            let id = &recall.message.id;
            let answer = snapshot
                .queue_removals
                .iter()
                .filter(|removal| &removal.id == id)
                .skip(recall.answered)
                .last();
            let listed = snapshot
                .queued_messages
                .iter()
                .any(|queued| &queued.id == id);
            match answer {
                Some(removal) if removal.removed && !recall.returns => {}
                Some(removal) if removal.removed => {
                    let queued = match recall.message.delivery {
                        chat::QueueDelivery::NextStep | chat::QueueDelivery::WithAgent => {
                            PromptMode::Steer
                        }
                        chat::QueueDelivery::NextTurn => PromptMode::Queue,
                    };
                    match recall.batch {
                        Some(member) => self.return_to_batch(
                            member,
                            &recall.message.text,
                            recall.message.attachments,
                            queued,
                        ),
                        None => {
                            self.take_back(&recall.message.text, recall.message.attachments, queued)
                        }
                    }
                    self.taken_back.push(recall.message.id);
                }
                Some(_) => kept = Some(recall.refused(label, listed, None)),
                None if listed => self.recalling.push(recall),
                // Gone without an answer: the agent started on it, unless
                // it was only being removed, which is then done.
                None if !recall.returns => {}
                None => kept = Some(recall.refused(label, false, None)),
            }
        }
        // Said of the draft as any message that did come back left it.
        if let Some(kept) = kept {
            self.note_attempt(kept);
        }
        // Once every message of a batch has been answered, where the rest
        // would go no longer matters.
        if let Some(batch) = &self.recall_batch
            && !self
                .recalling
                .iter()
                .any(|recall| recall.batch.is_some_and(|member| member.batch == batch.id))
        {
            self.recall_batch = None;
        }
    }

    /// Whether any waiting message can come back to the composer now.
    #[cfg(test)]
    pub(in crate::app) fn can_take_back_all(&self) -> bool {
        self.followups
            .iter()
            .any(|followup| !self.followup_sending(followup.id))
            || self.snapshot.queued_messages.iter().any(|message| {
                !self.queue_taken_back(&message.id) && self.provider_take_back(message)
            })
    }

    /// Whether Ctrl+Up is the queue's: anything waits or is coming back, so
    /// a press either takes them back or says why it can't.
    pub(in crate::app) fn take_back_all_answers(&self) -> bool {
        !self.recalling.is_empty()
            || !self.followups.is_empty()
            || self
                .snapshot
                .queued_messages
                .iter()
                .any(|message| !self.queue_taken_back(&message.id))
    }

    /// Why a take-back of every waiting message brought nothing back.
    pub(in crate::app) fn take_back_all_refusal(&self) -> String {
        let label = self.session.launch.provider.label();
        let waiting: Vec<&chat::QueuedMessage> = self
            .snapshot
            .queued_messages
            .iter()
            .filter(|message| !self.queue_taken_back(&message.id))
            .collect();
        if self.recalling.iter().any(|recall| recall.returns) {
            "Those messages are already on their way back to the composer.".into()
        } else if !self.recalling.is_empty() {
            "Those messages are being removed from the queue, so they can't be taken back.".into()
        } else if !waiting.is_empty() && self.provider_stopped() {
            format!("{label} isn't running, so the queued messages can't be taken back now.")
        } else if !waiting.is_empty()
            && waiting
                .iter()
                .all(|message| message.delivery == chat::QueueDelivery::WithAgent)
        {
            format!("Those messages are already with {label}, so they can't be taken back.")
        } else if !waiting.is_empty() && !self.snapshot.capabilities.queue_remove {
            format!("{label} can't give queued messages back.")
        } else if !waiting.is_empty() && waiting.iter().all(|message| !message.editable) {
            "Those messages are too large to edit here, so they can't be taken back.".into()
        } else if !self.followups.is_empty() {
            "Those messages are already being sent, so they can't be taken back.".into()
        } else {
            "None of the queued messages can be taken back now.".into()
        }
    }

    /// Starts taking back every waiting message that can come back, in the
    /// order they wait: what the provider holds, then the follow-ups held
    /// here, which go after it. The follow-ups come back now, ahead of the
    /// draft; returns the provider's, each with its place in the batch, for
    /// the caller to ask back, or nothing when none can come. One already
    /// with the agent, on its way to it or back, or too large to edit here
    /// stays where it is. While an earlier take-back of them all is still
    /// coming back, these join it, after its last, so a second press keeps
    /// the order the first began.
    pub(in crate::app) fn begin_take_back_all(
        &mut self,
    ) -> Option<(u64, Vec<(usize, chat::QueuedMessage)>)> {
        let provider: Vec<chat::QueuedMessage> = self
            .snapshot
            .queued_messages
            .iter()
            .filter(|message| {
                !self.queue_taken_back(&message.id) && self.provider_take_back(message)
            })
            .cloned()
            .collect();
        let held: Vec<u64> = self
            .followups
            .iter()
            .filter(|followup| !self.followup_sending(followup.id))
            .map(|followup| followup.id)
            .collect();
        if provider.is_empty() && held.is_empty() {
            return None;
        }
        let pending = self.recall_batch.as_ref().and_then(|batch| {
            let members = self
                .recalling
                .iter()
                .filter_map(|recall| recall.batch)
                .filter(|member| member.batch == batch.id)
                .map(|member| member.place);
            let placed = batch.placed.iter().map(|placed| placed.place);
            members.chain(placed).max().map(|last| (batch.id, last + 1))
        });
        let (id, first) = match pending {
            Some(joined) => joined,
            None => {
                self.recall_batches = self.recall_batches.wrapping_add(1);
                self.recall_batch = Some(RecallBatch::new(self.recall_batches));
                (self.recall_batches, 0)
            }
        };
        let first_held = first + provider.len();
        for (offset, followup_id) in held.into_iter().enumerate() {
            let Some(index) = self
                .followups
                .iter()
                .position(|followup| followup.id == followup_id)
            else {
                continue;
            };
            let followup = self.followups.remove(index);
            self.return_to_batch(
                BatchMember {
                    batch: id,
                    place: first_held + offset,
                },
                &followup.text,
                followup.attachments,
                PromptMode::Queue,
            );
        }
        Some((
            id,
            provider
                .into_iter()
                .enumerate()
                .map(|(offset, message)| (first + offset, message))
                .collect(),
        ))
    }

    /// Puts a message of the batch `member` names back in the draft: after
    /// those of its batch that waited ahead of it and are already back, or
    /// ahead of the draft when none are, each set apart by a blank line.
    /// Its files go the same way among the draft's. The draft and its own
    /// files stay, after the batch.
    pub(super) fn return_to_batch(
        &mut self,
        member: BatchMember,
        text: &str,
        attachments: Vec<Attachment>,
        queued: PromptMode,
    ) {
        if self.history.recalling_recoverable() {
            self.restore_unsent_after_recall();
        }
        let mut batch = self
            .recall_batch
            .take()
            .filter(|batch| batch.id == member.batch)
            .unwrap_or_else(|| RecallBatch::new(member.batch));
        let mut draft = self.unsent_text();
        let mut files = self.unsent_attachments().to_vec();
        // An edit inside what came back, or running on from its last, may
        // have moved what the batch points into. What comes back then goes
        // ahead of the draft, as a single take-back does, and nothing is
        // lost.
        let intact = draft.strip_prefix(&batch.prefix).is_some_and(|rest| {
            batch.prefix.is_empty() || rest.is_empty() || rest.starts_with(TAKEN_BACK_SEPARATOR)
        });
        if !intact || !files.starts_with(&batch.prefix_files) {
            batch.placed.clear();
        }
        if batch.placed.is_empty() && draft.trim().is_empty() {
            draft.clear();
        }
        let (bytes, file_offset) = batch
            .placed
            .iter()
            .filter(|placed| placed.place < member.place)
            .max_by_key(|placed| placed.place)
            .map_or((0, 0), |placed| (placed.bytes, placed.files));
        let (bytes, file_offset) = if draft.is_char_boundary(bytes) && file_offset <= files.len() {
            (bytes, file_offset)
        } else {
            (0, 0)
        };
        let text = text.trim_end();
        let (insertion, end) = if text.is_empty() {
            (String::new(), bytes)
        } else if bytes > 0 {
            let insertion = format!("{TAKEN_BACK_SEPARATOR}{text}");
            let end = bytes + insertion.len();
            (insertion, end)
        } else if draft.is_empty() {
            (text.to_owned(), text.len())
        } else {
            (format!("{text}{TAKEN_BACK_SEPARATOR}"), text.len())
        };
        draft.insert_str(bytes, &insertion);
        // The same image or file already in the draft stays where it is.
        let fresh: Vec<Attachment> = attachments
            .into_iter()
            .filter(|attachment| {
                !files
                    .iter()
                    .any(|old| match (&old.reference, &attachment.reference) {
                        (Some(a), Some(b)) => a.id == b.id && a.device == b.device,
                        (None, None) => old.path == attachment.path,
                        _ => false,
                    })
            })
            .collect();
        let added = fresh.len();
        files.splice(file_offset..file_offset, fresh);
        for placed in &mut batch.placed {
            if placed.place > member.place {
                placed.bytes += insertion.len();
                placed.files += added;
            }
        }
        batch.placed.push(Placed {
            place: member.place,
            bytes: end,
            files: file_offset + added,
        });
        if batch.resend.is_none_or(|(place, _)| member.place < place) {
            batch.resend = Some((member.place, queued));
        }
        // The caret lands at the end of what came back, where revising it
        // continues from.
        let caret = batch
            .placed
            .iter()
            .map(|placed| placed.bytes)
            .max()
            .unwrap_or(end);
        let last_file = batch
            .placed
            .iter()
            .map(|placed| placed.files)
            .max()
            .unwrap_or_default();
        batch.prefix = draft[..caret].to_owned();
        batch.prefix_files = files[..last_file].to_vec();
        let before_caret = &draft[..caret];
        let mut composer = text_editor::Content::with_text(&draft);
        composer.move_to(text_editor::Cursor {
            position: text_editor::Position {
                line: before_caret.bytes().filter(|byte| *byte == b'\n').count(),
                column: before_caret.rsplit('\n').next().unwrap_or_default().len(),
            },
            selection: None,
        });
        self.replace_edited_draft(composer);
        self.replace_attachments(files);
        // The text and images both changed: what `[Image N]` names is read
        // again from both, so deleting one's reference lets the image go.
        self.refresh_reference_counts();
        self.resend = batch.resend.map(|(_, mode)| mode);
        self.recall_batch = Some(batch);
    }

    /// The waiting message the keyboard takes back: the newest one that can
    /// be. Held follow-ups are sent after everything the provider holds.
    pub(in crate::app) fn newest_take_back(&self) -> Option<QueueEntry> {
        match self.followups.last() {
            // One on its way is no longer the reader's to take back.
            Some(followup) => {
                (!self.followup_sending(followup.id)).then_some(QueueEntry::Local(followup.id))
            }
            None => self
                .snapshot
                .queued_messages
                .iter()
                .rev()
                .find(|message| self.provider_take_back(message))
                .map(|message| QueueEntry::Provider(message.id.clone())),
        }
    }

    /// Checks carried-over unsent text against the message `echo` names,
    /// once the transcript shows it.
    pub(super) fn await_draft_echo(&mut self, echo: DraftEcho) {
        self.draft_echo = Some((self.revision, echo));
        self.settle_draft_echo();
    }

    pub(in crate::app) fn await_reconnected_draft_echo(
        &mut self,
        source: &chat::Session,
        after: SentAfter,
    ) {
        match after {
            SentAfter::Different => self.await_draft_echo(DraftEcho::Latest),
            SentAfter::Same(anchor) => {
                if let Some(delivery) =
                    ChatDraftDelivery::new(source, anchor, &self.composer.text())
                {
                    self.await_draft_echo(DraftEcho::Repeat(delivery));
                }
            }
            SentAfter::Unseen => self.draft_echo = None,
        }
    }

    pub(in crate::app) fn pending_draft_delivery(
        &self,
        text: &str,
        attachments: &[Attachment],
    ) -> Option<&ChatDraftDelivery> {
        let (revision, DraftEcho::Repeat(delivery)) = self.draft_echo.as_ref()? else {
            return None;
        };
        (*revision == self.revision
            && attachments.is_empty()
            && !self.attachment_inserts.has_jobs()
            && delivery.matches_session(&self.session)
            && delivery.matches_draft(text))
        .then_some(delivery)
    }

    /// Drops from the composer the message it may repeat, which the
    /// conversation already has, so it is not offered again: the whole text
    /// where it is exactly that message, or, for one still being sent as its
    /// chat closed, the lines it leads. Any other text is the reader's own
    /// and stays.
    pub(in crate::app) fn settle_draft_echo(&mut self) {
        let Some((revision, mut echo)) = self.draft_echo.take() else {
            return;
        };
        if revision != self.revision
            || !self.attachments.is_empty()
            || self.attachment_inserts.has_jobs()
        {
            // The original composer has changed.
            return;
        }
        if let DraftEcho::Repeat(delivery) = &mut echo
            && !delivery.rebind_session(&self.session)
        {
            return;
        }
        if self.snapshot.history_loading
            || !self.visible.load(Ordering::Relaxed)
            || (self.snapshot.has_later && matches!(echo, DraftEcho::Repeat(_)))
        {
            self.draft_echo = Some((revision, echo));
            return;
        }
        let repeated = {
            let mut sent = user_messages(&self.snapshot);
            let message = match &echo {
                // The first message counts only where the transcript starts.
                DraftEcho::First => sent
                    .next()
                    .filter(|_| !self.snapshot.has_earlier)
                    .map(|(_, text)| text),
                DraftEcho::Latest => sent.next_back().map(|(_, text)| text),
                DraftEcho::Repeat(delivery) => {
                    let items = &self.snapshot.items;
                    let anchor = items.iter().enumerate().rev().find_map(|(index, item)| {
                        let (id, text) = user_message(item)?;
                        (id == delivery.anchor).then_some((index, text))
                    });
                    if anchor.is_none() && sent.next_back().is_some() {
                        // An unrecognizable or paged-out anchor proves no
                        // ordering among the messages that are in view.
                        return;
                    }
                    let provider = self.session.launch.provider;
                    let Some((_, original)) = anchor.filter(|(index, original)| {
                        complete_user_block(&self.snapshot, *index, original)
                            && (*index + 1..items.len()).any(|later| {
                                user_message(&items[later]).is_some_and(|(_, text)| {
                                    text.trim() == original.trim()
                                        && complete_user_block(&self.snapshot, later, text)
                                        && standalone_user_block(provider, items, later)
                                })
                            })
                    }) else {
                        // The repeat may still be on its way, even if other
                        // user messages arrived first.
                        self.draft_echo = Some((revision, echo));
                        return;
                    };
                    Some(original)
                }
            };
            let Some(message) = message else {
                if !self.snapshot.has_earlier {
                    // The transcript may yet show it.
                    self.draft_echo = Some((revision, echo));
                }
                // Otherwise the message is not in view, so nothing can be shown
                // to repeat it.
                return;
            };
            // A message still being sent leads what was written after it,
            // which is the reader's own however it went.
            let composer = self.composer.text();
            if matches!(&echo, DraftEcho::Repeat(delivery) if !delivery.matches_draft(&composer)) {
                return;
            }
            match &echo {
                DraftEcho::First => (composer.trim() == message.trim()).then(String::new),
                DraftEcho::Latest | DraftEcho::Repeat(_) => {
                    leading(&composer, message).map(|rest| rest.trim_end().to_owned())
                }
            }
        };
        if let Some(rest) = repeated {
            self.replace_draft(text_editor::Content::with_text(&rest));
            self.draft_echo_settled = true;
        }
    }

    /// A first prompt is still local work until the provider accepts it, as
    /// are follow-ups held for a provider with no queue of its own. Keep them
    /// and any later composer edits together as an inert recovery draft, in
    /// the order they were written; restoring it never automatically submits
    /// any part.
    pub(in crate::app) fn persistent_draft(&self) -> (String, Vec<Attachment>) {
        self.unsent_with_held(self.queued.as_ref())
    }

    /// The composer's text and attachments, after `queued`, the messages on
    /// their way the provider has not taken yet, and the held follow-ups,
    /// each part on its own line, every attachment once.
    pub(super) fn unsent_with_held(&self, queued: Option<&Queued>) -> (String, Vec<Attachment>) {
        self.unsent_with(queued, |_| true)
    }

    /// [`Self::unsent_with_held`], with only the held follow-ups `kept`.
    pub(super) fn unsent_with(
        &self,
        queued: Option<&Queued>,
        kept: impl Fn(&Followup) -> bool,
    ) -> (String, Vec<Attachment>) {
        let followups =
            self.followups.iter().any(&kept).then(|| {
                combine_followups(self.followups.iter().filter(|followup| kept(followup)))
            });
        let held = queued
            .map(|queued| &queued.prompt)
            .into_iter()
            .chain(self.commands.unsent().map(|outgoing| &outgoing.prompt))
            .map(|prompt| (prompt.text(), prompt.attachments.as_slice()))
            .chain(
                followups
                    .iter()
                    .map(|(text, attachments)| (text.as_str(), attachments.as_slice())),
            );
        let draft = self.unsent_text();
        let mut text = String::new();
        let mut attachments: Vec<Attachment> = Vec::new();
        for (part, files) in held.chain([(draft.as_str(), self.unsent_attachments())]) {
            if !part.is_empty() {
                if !text.is_empty() {
                    text.push('\n');
                }
                text.push_str(part);
            }
            for attachment in files {
                if !attachments.contains(attachment) {
                    attachments.push(attachment.clone());
                }
            }
        }
        (text, attachments)
    }

    /// An empty draft can show a suggestion only for its exact current turn.
    pub(in crate::app) fn prompt_suggestion(&self) -> Option<&chat::PromptSuggestion> {
        let suggestion = self.snapshot.prompt_suggestion.as_ref()?;
        if self.disconnected
            || !self.commands.is_idle()
            || self.queued.is_some()
            || self.handle().is_none()
            || self.turn_under_way()
            || !self.snapshot.ready
            || self.snapshot.exited
            || !self.composer.text().trim_end_matches('\n').is_empty()
            || !self.attachments.is_empty()
            || self.snapshot.session_id.as_deref() != Some(suggestion.session_id.as_str())
            || self.snapshot.turn_generation != suggestion.turn_generation
            || self
                .suggestion_dismissed
                .as_ref()
                .is_some_and(|(session, generation)| {
                    session == &self.snapshot.session_id
                        && *generation == self.snapshot.turn_generation
                })
            || !chat::PromptSuggestion::valid_text(&suggestion.text)
        {
            return None;
        }
        Some(suggestion)
    }

    pub(in crate::app) fn dismiss_suggestion(&mut self) {
        self.suggestion_dismissed = Some((
            self.snapshot.session_id.clone(),
            self.snapshot.turn_generation,
        ));
    }

    pub(in crate::app) fn accept_suggestion(&mut self, expected: &chat::PromptSuggestion) -> bool {
        if self.prompt_suggestion() != Some(expected) {
            return false;
        }
        self.dismiss_suggestion();
        self.replace_edited_draft(text_editor::Content::with_text(&expected.text));
        true
    }

    /// Callback targets are lifetime fences. Moving a retained runtime must
    /// retire old insert ownership before those callbacks become unreachable.
    pub(in crate::app) fn retarget(&mut self, target: Target) {
        if self.target != target {
            self.opening_attachment = None;
            self.reopening_queue_source = None;
            self.deferred_hold = false;
            // A look back scheduled for restored prompts is addressed to
            // the old target, and would not find this runtime.
            self.restored_wait = None;
            self.selection_document.get_mut().retarget();
            self.file_suggestions.clear();
            self.mutate_attachment_draft(draft_input::Mutation::Replace(target.into()));
            if self.draft_permission.pending.is_some() {
                // A failed first send can restore this recipe under the new
                // target. The old target's worker cannot answer it.
                self.draft_permission = DraftPermissionPreview::default();
            }
            self.target = target;
        }
    }

    /// Puts a whole new draft in the composer. Whatever the completion list
    /// was doing belonged to the old one.
    pub(in crate::app) fn replace_draft(
        &mut self,
        composer: text_editor::Content<cosmic::Renderer>,
    ) {
        self.opening_attachment = None;
        self.mutate_attachment_draft(draft_input::Mutation::Replace(self.target.into()));
        self.composer = composer;
        // Its history and the images it set aside describe the old text.
        self.composer_undo.clear();
        self.detached_attachments.clear();
        self.refresh_reference_counts();
        self.caret_reference = None;
        self.completion = completion::State::default();
        self.revision = self.revision.wrapping_add(1);
        self.resend = None;
        self.dictation_draft_replaced();
    }

    pub(super) fn new(
        target: Target,
        session: chat::Session,
        connection: Connection,
        visible: bool,
        syntax_theme: crate::settings::SyntaxTheme,
    ) -> Self {
        let permission_mode =
            match recipe_permission_mode(&session.launch.recipe, session.launch.provider) {
                PermissionPreview::Known(mode) => mode,
                PermissionPreview::ReadConfig => None,
            };
        let mut runtime = Self {
            preparation: preparation::State::default(),
            draft_permission: DraftPermissionPreview::default(),
            draft_model_chosen: false,
            target,
            session,
            snapshot: Arc::new(Snapshot {
                permission_mode,
                ..Snapshot::default()
            }),
            provider_queue: std::cell::RefCell::default(),
            source_clock: None,
            shared_source_clock: disclosure::SharedSourceClock::default(),
            status: Default::default(),
            finished_stamp: None,
            stamps_change_at: None,
            connection,
            reopening: None,
            reopening_queue_source: None,
            closed_elsewhere: false,
            files_elsewhere: None,
            usage_limit: None,
            limit_refresh_pending: false,
            visible_limit_episode: None,
            agent_addresses: Default::default(),
            agents_beside: std::cell::Cell::new(false),
            helper_rows: std::cell::RefCell::new(None),
            queued: None,
            followups: Vec::new(),
            update_holds: false,
            restored_wait: None,
            resume_guards: Vec::new(),
            next_written: 0,
            recalling: Vec::new(),
            recall_batch: None,
            recall_batches: 0,
            queue_collapsed: false,
            taken_back: Vec::new(),
            restored_queue: None,
            complete_exit_queue: false,
            resend: None,
            restored_waiting: None,
            queue_draft_position: QueueDraftPosition::Beginning,
            parked_queue: Vec::new(),
            composer_actions: false,
            composer_actions_query: String::new(),
            composer_search_focused: false,
            mode_before_plan: None,
            mode_to_remember: None,
            branch_picker: false,
            schedule_stops: Vec::new(),
            schedule_shown: None,
            changes: changes::State::default(),
            logical_prose: logical_prose::State::default(),
            prose_layout: Arc::default(),
            fork_requested: false,
            fork_seen: None,
            file_suggestions: Default::default(),
            find: None,
            find_matches: Revised::default(),
            find_disclosure: find::Disclosure::default(),
            child_find_disclosure: HashMap::new(),
            find_index: 0,
            find_navigation: find_navigation::State::default(),
            copy_feedback: None,
            interrupt_armed: None,
            plan_turn: 0,
            drop_hover: false,
            cache: Revised::default(),
            child_cache: HashMap::new(),
            child_cache_context: None,
            kept_children: VecDeque::new(),
            presentation_revision: 0,
            presentation_evicted: false,
            last_presented_tail: None,
            preview_request: None,
            preview_gallery: Vec::new(),
            syntax_theme,
            pull_request_labels: Arc::default(),
            pull_request_live: pull_request_links::Live::default(),
            pull_request_inspected: Default::default(),
            pull_request_tooled: Default::default(),
            pull_request_labels_built_from: None,
            turns: Revised::default(),
            reports: HashMap::new(),
            selected_subagent: None,
            scroll_aliases: Default::default(),
            transcript_memo: Default::default(),
            dirty_transcript_items: Default::default(),
            snapshot_synced: std::cell::RefCell::new(Weak::new()),
            parent_item_ids_stamp: revised::Stamp::fresh(),
            cache_synced_stamp: std::cell::Cell::new(None),
            disclosure_synced_stamp: std::cell::Cell::new(None),
            observed_scroll: Default::default(),
            scroll_memory: Default::default(),
            figures: Default::default(),
            page_previews: Default::default(),
            image_viewer: None,
            agents_hold: None,
            finished_agents_shown: false,
            agents_limit: agents::PAGE,
            agents_memo: Default::default(),
            activity: Default::default(),
            automations_unfolded: false,
            child_ordinals: Default::default(),
            agent_work: Default::default(),
            asked_after: HashSet::new(),
            asked: HashSet::new(),
            opened: Revised::default(),
            edits_unfolded: Revised::default(),
            tool_groups_expanded: false,
            composer: text_editor::Content::new(),
            revision: 0,
            attachments: Vec::new(),
            detached_attachments: Vec::new(),
            reference_counts: None,
            composer_undo: draft_images::History::new(),
            caret_reference: None,
            opening_attachment: None,
            thumbnails: thumbnails::Cache::default(),
            attachment_inserts: attachment_inserts::Pending::new(target),
            draft_echo: None,
            draft_echo_settled: false,
            expanded: Revised::default(),
            colliding_row_ids: HashSet::new(),
            parent_cache_keys: HashMap::new(),
            child_cache_keys: HashMap::new(),
            row_owners: row_owners::Owners::default(),
            row_expansions: Revised::default(),
            row_unfolded: Revised::default(),
            find_expanded_rows: Revised::default(),
            find_unfolded_rows: Revised::default(),
            child_expanded: HashMap::new(),
            child_unfolded: HashMap::new(),
            unfolded: Revised::default(),
            answers: HashMap::new(),
            plans: HashMap::new(),
            commands: commands::Commands::default(),
            next_command: 0,
            disconnected: false,
            rejoin: reattach::Rejoin::Left,
            listed_models: 0,
            visible: AtomicBool::new(visible),
            warm: None,
            error: None,
            composer_notes: composer_note::Notes::default(),
            declined_started: false,
            side_question: None,
            dictation: None,
            dictation_progress: None,
            capacity_refusal: None,
            view_refused: None,
            close_refusal: None,
            resume_failed: false,
            idle_resume: None,
            terminal_handoff_stopped: false,
            start_blocked: None,
            update_wait: UpdateWait::default(),
            resume_source_pinned: false,
            failures: Vec::new(),
            unplaced_failures: Vec::new(),
            failure_ui: failure::State::default(),
            permission_picker: false,
            permissions_form: permissions::Form::default(),
            account_picker: false,
            account_query: None,
            picker_focus: 0,
            picker_keyboard: false,
            picker_opener: None,
            history: Default::default(),
            selection_bookmarks: Default::default(),
            selection_document: Default::default(),
            denial_inputs: Default::default(),
            scroll: view::Scroll::default(),
            history_estimate: Default::default(),
            sought: None,
            window_held: false,
            deferred_hold: false,
            subagent_scroll: HashMap::new(),
            page_request: None,
            deferred_page: None,
            earlier_page_failed: false,
            unseen_activity: false,
            earlier_asked: None,
            later_asked: None,
            model_picker: None,
            completion: completion::State::default(),
            completion_typing: None,
            suggestion_dismissed: None,
        };
        // Messages laid out before the chat has labels of its own read their
        // cards through the chat's handle too.
        let labels =
            Arc::new(pull_request_links::Labels::default().live_in(&runtime.pull_request_live));
        runtime.pull_request_live.publish(&labels);
        runtime.pull_request_labels = labels.clone();
        runtime.preparation.set_labels(labels);
        runtime.refresh();
        runtime
    }
    /// Drops everything drawn from the conversation's transcript, for a card
    /// going back to a draft, which has none.
    pub(in crate::app) fn forget_transcript(&mut self) {
        self.provider_queue.borrow_mut().clear();
        self.preparation.clear();
        self.cache.edit().clear();
        self.child_cache.clear();
        self.child_cache_context = None;
        self.kept_children.clear();
        self.presentation_evicted = false;
        self.last_presented_tail = None;
        self.turns = Revised::default();
        self.reports.clear();
        self.selected_subagent = None;
        self.dismiss_image_viewer();
        self.subagent_scroll.clear();
        self.page_request = None;
        self.deferred_page = None;
        self.earlier_page_failed = false;
        self.scroll = view::Scroll::default();
        self.history_estimate.take();
        self.sought = None;
        self.window_held = false;
        self.deferred_hold = false;
        self.observed_scroll.borrow_mut().clear();
        self.scroll_memory.clear();
        self.selection_document.get_mut().clear();
        self.scroll_aliases.get_mut().take();
        *self.transcript_memo.get_mut() = view::TranscriptMemo::default();
        self.dirty_transcript_items.get_mut().mark_all();
        *self.snapshot_synced.get_mut() = Weak::new();
        self.parent_item_ids_stamp = revised::Stamp::fresh();
        self.cache_synced_stamp.set(None);
        self.disclosure_synced_stamp.set(None);
        self.selection_bookmarks.get_mut().clear();
        self.asked_after.clear();
        self.asked.clear();
        self.find_disclosure = find::Disclosure::default();
        self.child_find_disclosure.clear();
        self.opened = Revised::default();
        self.expanded = Revised::default();
        self.colliding_row_ids.clear();
        self.parent_cache_keys.clear();
        self.child_cache_keys.clear();
        self.row_owners.clear();
        self.row_expansions.edit().clear();
        self.row_unfolded.edit().clear();
        self.find_expanded_rows.edit().clear();
        self.find_unfolded_rows.edit().clear();
        self.child_expanded.clear();
        self.child_unfolded.clear();
        self.answers.clear();
        self.failures.clear();
        self.unplaced_failures.clear();
        self.failure_ui = failure::State::default();
        self.visible_limit_episode = None;
        self.limit_refresh_pending = false;
        self.agents_hold = None;
        self.finished_agents_shown = false;
        self.agents_limit = agents::PAGE;
        self.activity = Arc::default();
        self.automations_unfolded = false;
        self.listed_models = 0;
        self.earlier_asked = None;
        self.later_asked = None;
    }
    pub(super) fn notice_anchor<'a>(
        &self,
        snapshot: &'a Snapshot,
        turns: &'a [turn::Turn],
    ) -> Option<&'a str> {
        failure::prompt_anchor(self.session.launch.provider, &snapshot.items)
            .or_else(|| turns.last().map(|turn| turn.key.as_str()))
    }
    /// Groups `snapshot`'s items as this transcript draws them.
    pub(super) fn transcript_turns(&self, snapshot: &Snapshot) -> Vec<turn::Turn> {
        turn::group(
            &snapshot.items,
            &self.asked_after,
            Grouping {
                presentations: Presentations(&self.cache),
                provider: self.session.launch.provider,
                failures: &self.failures,
                working: working_on_newest(snapshot),
                subagents: &snapshot.subagents,
                addresses: &self.agent_addresses,
                plan_pinned: view::pinned_plan(snapshot, self.plan_turn).is_some(),
                directory: &self.session.launch.recipe.working_directory,
            },
        )
    }
    /// Groups the installed snapshot's items again, for a change to what
    /// grouping reads beside them, carrying the reader's disclosures over.
    pub(in crate::app) fn regroup(&mut self) {
        let turns = self.transcript_turns(&self.snapshot);
        carry_step_disclosures(
            &mut self.opened,
            &mut self.find_disclosure,
            &self.turns,
            &self.snapshot.items,
            &turns,
            &self.snapshot.items,
        );
        open_folded_messages(
            &mut self.opened,
            &mut self.find_disclosure,
            &self.expanded,
            &self.turns,
            &turns,
            &self.snapshot.items,
        );
        let reports = reports_by_launch(&turns, &self.snapshot.items);
        // An open row a report newly folds into shows it, so it is prepared.
        let shown = reports.iter().any(|(id, &(launch, report))| {
            self.reports.get(id) != Some(&(launch, report))
                && self
                    .snapshot
                    .items
                    .get(launch)
                    .is_some_and(|launch| self.row_expanded(launch))
        });
        self.reports = reports;
        self.turns = turns.into();
        reconcile_disclosure(&mut self.opened, &self.turns);
        if shown && self.selected_subagent.is_none() && self.visible.load(Ordering::Relaxed) {
            let snapshot = self.snapshot.clone();
            self.prepare_transcript_cache(&snapshot);
        }
    }

    /// Whether `report` is folded into a launch whose row is open, which
    /// then shows it as its own open row would.
    pub(in crate::app) fn shows_folded_report(&self, report: &chat::Item) -> bool {
        self.selected_subagent.is_none()
            && self.reports.values().any(|&(launch, folded)| {
                self.snapshot
                    .items
                    .get(folded)
                    .is_some_and(|folded| folded.id == report.id)
                    && self
                        .snapshot
                        .items
                        .get(launch)
                        .is_some_and(|launch| self.row_expanded(launch))
            })
    }

    /// Records whether the pane's inspector lists this conversation's
    /// subagents beside the transcript about to be drawn.
    pub(in crate::app) fn show_agents_beside(&self, shown: bool) {
        self.agents_beside.set(shown);
    }

    /// Takes how the provider addresses this conversation's subagents now.
    /// A report names its agent by one of them, so a new one can fold a
    /// report into its agent's launch.
    pub(in crate::app) fn set_agent_addresses(
        &mut self,
        addresses: crate::chat::client::AgentAddresses,
    ) {
        if Arc::ptr_eq(&self.agent_addresses, &addresses) || self.agent_addresses == addresses {
            return;
        }
        self.agent_addresses = addresses;
        if !self.snapshot.items.is_empty() {
            self.regroup();
        }
    }

    /// Records a notice in the transcript, after the message it concerns.
    pub(in crate::app) fn note(&mut self, notice: String) {
        if self.snapshot.has_later {
            self.defer_note(notice);
            self.refresh_failure_ui();
            return;
        }
        let anchor = self
            .notice_anchor(&self.snapshot, &self.turns)
            .map(str::to_owned);
        let after = failure::closing_item(&self.snapshot, &self.turns).map(str::to_owned);
        if self.note_at(anchor, after, notice) {
            self.refresh_failure_ui();
        }
    }
    pub(in crate::app) fn defer_note(&mut self, notice: String) {
        if !self.unplaced_failures.contains(&notice) {
            if self.unplaced_failures.len() == 32 {
                self.unplaced_failures.remove(0);
            }
            self.unplaced_failures.push(notice);
        }
    }
    /// Records `notice` for the prompt message `anchor`, drawn after the
    /// group containing the item `after`: work a delivery started after that
    /// prompt still precedes the notice. Returns whether the notes changed;
    /// the caller refreshes their presentation once its inputs agree.
    pub(in crate::app) fn note_at(
        &mut self,
        anchor: Option<String>,
        after: Option<String>,
        notice: String,
    ) -> bool {
        let provider = self.session.launch.provider;
        let mut changed = false;
        if chat::requires_sign_in(provider, &notice) {
            // An updated verification failure replaces this exchange's active
            // auth warning; other exchanges and tool failures remain history.
            let before = self.failures.len();
            self.failures.retain(|note| {
                !failure::same_prompt(provider, note.message.as_deref(), anchor.as_deref())
                    || !chat::requires_sign_in(provider, &note.text)
            });
            changed = self.failures.len() != before;
        }
        if let Some(index) = self.failures.iter().position(|note| {
            failure::same_prompt(provider, note.message.as_deref(), anchor.as_deref())
                && note.text == notice
        }) {
            // The same failure recurring later in this exchange is still one
            // notice, now after the work that produced it again. It becomes
            // the latest note, which places an incident it shares.
            if after.is_some() && self.failures[index].after != after {
                let mut note = self.failures.remove(index);
                note.after = after;
                self.failures.push(note);
                changed = true;
            }
            return changed;
        }
        if self.failures.len() == 32 {
            self.failures.remove(0);
        }
        self.failures.push(failure::Note {
            message: anchor,
            after,
            text: notice,
        });
        true
    }
    /// Puts a first message that was never sent back in the composer, ahead
    /// of anything written since, with its attachments.
    pub(in crate::app) fn unqueue(&mut self) -> Option<chat::Session> {
        let mut queued = self.queued.take()?;
        self.preparation.clear_local();
        // Nothing waits on the snapshot of a hidden card any more; a
        // connection that has gone has nothing to be told.
        let _ = self.present();
        let written = self.composer.text();
        let text = if written.is_empty() {
            queued.prompt.text().to_owned()
        } else {
            format!("{}\n{written}", queued.prompt.text())
        };
        self.replace_draft(text_editor::Content::with_text(&text));
        let written = self.replace_attachments(std::mem::take(&mut queued.prompt.attachments));
        self.merge_attachments(written);
        if let Some(recipe) = queued.device_draft_recipe.take() {
            queued.draft.launch.recipe = recipe;
        }
        Some(queued.draft)
    }
    /// A conversation that has not started, showing `snapshot` until it does.
    pub(in crate::app) fn draft(
        target: Target,
        session: chat::Session,
        snapshot: Snapshot,
        visible: bool,
        syntax_theme: crate::settings::SyntaxTheme,
    ) -> Self {
        let mut runtime = Self::new(target, session, Connection::Draft, visible, syntax_theme);
        runtime.snapshot = Arc::new(snapshot);
        runtime
    }
    /// The live connection, once the conversation has started.
    pub(in crate::app) fn handle(&self) -> Option<&Arc<ClientHandle>> {
        match &self.connection {
            Connection::Draft | Connection::AwaitingAdmission | Connection::Connecting => None,
            Connection::Live(handle) => Some(handle),
        }
    }
    /// The current confirmed connection's owner, without issuing a request.
    pub(in crate::app) fn startup_host_proof(&self) -> Option<crate::model::HostSessionProof> {
        if self.disconnected {
            return None;
        }
        self.handle()
            .filter(|handle| handle.is_connected())
            .and_then(|handle| handle.proof())
            .filter(|proof| proof.is_complete())
    }

    /// Readiness for the updater's saved-pane gate; no provider is launched here.
    pub(in crate::app) fn restored_pane_ready(&self) -> Result<bool, String> {
        if self.is_draft() {
            return Err("A hosted conversation became an unstarted draft".into());
        }
        if self.disconnected {
            return Err(self
                .error
                .clone()
                .unwrap_or_else(|| "Conversation is disconnected".into()));
        }
        let handle = self
            .handle()
            .ok_or("Conversation has no native attachment")?;
        if !handle.is_connected() {
            return Err("Conversation connection closed during recovery".into());
        }
        let snapshot = handle.snapshot();
        if self.is_saved_history_snapshot(&snapshot) {
            return Ok(!snapshot.history_loading);
        }
        if snapshot.exited || snapshot.read_only_reason.is_some() {
            return Err("Conversation cannot accept a message after recovery".into());
        }
        Ok(snapshot.ready && !snapshot.history_loading)
    }

    pub(in crate::app) fn is_saved_history_snapshot(&self, snapshot: &Snapshot) -> bool {
        // The attached reader has already passed the daemon's lineage check.
        // Rendering uses its actual read-only snapshot, never an on-disk index
        // which an update helper may change while this window is still open.
        matches!(
            self.session.native_continuity,
            chat::NativeContinuity::ReconnectOnly
        ) && self.session.terminal.is_none()
            && self.session.owned_codex_listener.is_none()
            && self
                .session
                .proof
                .as_ref()
                .is_some_and(HostSessionProof::is_complete)
            && snapshot.exited
            && snapshot.read_only_reason.is_some()
            && snapshot.session_id == self.session.launch.session_id
            && self.handle().is_some_and(|handle| {
                handle.attached_session_id() == snapshot.session_id.as_deref()
            })
            && matches!(
                snapshot.native_continuity,
                crate::chat::NativeContinuity::ReconnectOnly
            )
            && snapshot.error.is_none()
            && !snapshot.busy
            && !snapshot.waiting
            && snapshot.requests.is_empty()
    }

    pub(in crate::app) fn has_connected_saved_history(&self, snapshot: &Snapshot) -> bool {
        !self.disconnected
            && self.handle().is_some_and(|handle| handle.is_connected())
            && self.is_saved_history_snapshot(snapshot)
    }

    /// A history reader has no provider commands, but its local draft can
    /// still hold Claude attachments for an explicit, separately admitted
    /// resume. Do not turn this into a provider capability or send permission.
    pub(in crate::app) fn accepts_draft_attachments(&self) -> bool {
        self.snapshot.capabilities.attachments || self.has_connected_saved_history(&self.snapshot)
    }

    /// A failed handoff can prove the provider stopped before its last
    /// presentation snapshot reaches this pane.
    pub(in crate::app) fn provider_stopped(&self) -> bool {
        self.terminal_handoff_stopped || self.resume_failed || self.snapshot.exited
    }

    /// Whether the provider was cleanly parked while idle and can wake in place
    /// transparently on the next user action without showing stopped/resume
    /// recovery controls.
    pub(in crate::app) fn silently_parked(&self) -> bool {
        self.snapshot.provider_parked
            && self.resumes_in_place()
            && !self.resume_failed
            && !self.disconnected
            && !self.closed_elsewhere
            && self.start_blocked.is_none()
            && !self.capacity_refused()
            && self.auth_error().is_none()
            && !self.terminal_handoff_stopped
            && !self.has_connected_saved_history(&self.snapshot)
            && !self.offers_fresh_conversation()
            && self.snapshot.read_only_reason.is_none()
    }

    pub(in crate::app) fn can_send_after_idle_resume(&self) -> bool {
        self.silently_parked()
    }

    pub(in crate::app) fn observed_activity(&self, state: crate::agent::ActivityState) -> Activity {
        let state = if state == crate::agent::ActivityState::Unknown && self.silently_parked() {
            crate::agent::ActivityState::Idle
        } else {
            state
        };
        Activity::new(self.session.launch.provider, state)
    }

    /// A conversation attached to here whose first start has yet to finish. Its
    /// provider would refuse a message, so one waits in the composer until it
    /// can go. One with history that isn't ready has lost its provider instead,
    /// and sending there is what tells the reader so.
    pub(in crate::app) fn provider_coming_up(&self) -> bool {
        !self.is_draft()
            && self.connected()
            && !self.snapshot.ready
            && !self.provider_stopped()
            && self.snapshot.error.is_none()
            && self.snapshot.items.is_empty()
            && self.queued.is_none()
    }

    /// Whether the composer takes a message now. A first or queued message
    /// still waiting goes before anything else is sent. A command on its way
    /// never closes it: what is given meanwhile waits behind that command.
    pub(in crate::app) fn composer_available(&self, transitioning: bool) -> bool {
        !transitioning
            && !self.closed_elsewhere
            && !self.disconnected
            && (!self.provider_stopped() || self.can_send_after_idle_resume())
            && self.queued.is_none()
    }

    pub(in crate::app) fn workspace_holds_submission(&self, waiting_for_workspace: bool) -> bool {
        if !waiting_for_workspace || !self.is_draft() {
            return false;
        }
        let text = self.composer.text();
        // These commands only open local controls (or explain why a side
        // question needs an existing conversation).
        resume_invocation(&text).is_none()
            && side_question::invocation(&text).is_none()
            && !matches!(
                slash_invocation(&text, &self.snapshot),
                Some(SlashInvocation::Permissions | SlashInvocation::PermissionsArguments)
            )
    }

    /// Whether this conversation can be forked now: it is settled, between
    /// turns, with nothing of its own on the way that a fork would leave
    /// behind. Fork and its fork points are offered on these terms, so a
    /// press is never dropped for a reason they don't show.
    pub(in crate::app) fn can_fork(&self, transitioning: bool) -> bool {
        let snapshot = &self.snapshot;
        let parked = self.silently_parked();
        self.composer_available(transitioning)
            && (snapshot.ready || parked)
            && (!snapshot.exited || parked)
            && snapshot.read_only_reason.is_none()
            && snapshot.capabilities.branch
            && self.commands.is_idle()
            && !self.turn_under_way()
    }

    /// The `+` menu's rows in the order it lists them, each with whether it
    /// can be pressed now. Attaching stays listed while a draft cannot take
    /// one, as the paperclip it replaced stayed visible but disabled.
    pub(in crate::app) fn composer_action_rows(
        &self,
        transitioning: bool,
    ) -> Vec<(ComposerRow, bool)> {
        let snapshot = &self.snapshot;
        let parked = self.silently_parked();
        let available = self.composer_available(transitioning);
        let commands = available
            && (snapshot.ready || parked)
            && !snapshot.busy
            && snapshot.read_only_reason.is_none();
        let attach = !transitioning
            && (!self.provider_stopped() || parked || self.has_connected_saved_history(snapshot))
            && !self.closed_elsewhere
            && !self.disconnected
            && self.queued.is_none();
        [
            (
                self.accepts_draft_attachments(),
                ComposerRow::Attach,
                attach,
            ),
            (
                self.plan_toggle().is_some(),
                ComposerRow::Plan,
                // The footer's mode control is offered on the same terms.
                !transitioning
                    && !(self.session.launch.provider == Provider::Codex && snapshot.busy),
            ),
            (
                !snapshot.capabilities.interrupt_modes.is_empty(),
                ComposerRow::Steering,
                available,
            ),
            (
                snapshot.capabilities.branch,
                ComposerRow::Fork,
                self.can_fork(transitioning),
            ),
            (
                snapshot.capabilities.compact,
                ComposerRow::Compact,
                commands,
            ),
        ]
        .into_iter()
        .filter_map(|(listed, row, enabled)| listed.then_some((row, enabled)))
        .collect()
    }

    /// The permission mode the `+` menu's plan row switches to: plan mode,
    /// or out of it to the mode it replaced. `None` where the provider has no
    /// plan mode, or nothing else to return to.
    pub(in crate::app) fn plan_toggle(&self) -> Option<&str> {
        let modes = &self.snapshot.capabilities.permission_modes;
        modes.iter().any(|mode| mode == PLAN_MODE).then_some(())?;
        if self.chosen_permission_mode() != Some(PLAN_MODE) {
            return Some(PLAN_MODE);
        }
        let other = |mode: &&String| mode.as_str() != PLAN_MODE;
        self.mode_before_plan
            .as_ref()
            .filter(|mode| modes.contains(mode))
            .filter(other)
            .or_else(|| {
                modes
                    .iter()
                    .find(|mode| matches!(mode.as_str(), "default" | "manual"))
            })
            .or_else(|| modes.iter().find(other))
            .map(String::as_str)
    }

    /// What pressing a row of the `+` menu does: the action the control it
    /// stands for has always sent.
    pub(in crate::app) fn composer_row_action(&self, row: ComposerRow) -> Action {
        let target = self.target;
        match row {
            ComposerRow::Attach => Action::Attach(target),
            ComposerRow::Plan => {
                Action::PermissionMode(target, self.plan_toggle().unwrap_or(PLAN_MODE).to_owned())
            }
            ComposerRow::Steering => {
                let wait = self.snapshot.interrupt_mode.as_deref() == Some("wait");
                Action::Command(
                    target,
                    Command::SetInterruptMode {
                        mode: if wait { "immediate" } else { "wait" }.into(),
                    },
                )
            }
            ComposerRow::Fork => Action::BranchPicker(target, true),
            ComposerRow::Compact => Action::Command(target, Command::Compact),
        }
    }

    /// The commands and skills the `+` menu names into the draft: the ones
    /// slash completion offers for a `/` at the caret, matching the menu's
    /// search. Commands are offered only for an empty draft, the one place
    /// the provider reads them as commands, as completion offers them only
    /// at the head of a message. Compaction has a row of its own.
    pub(in crate::app) fn composer_menu_names(&self) -> Vec<completion::Candidate<'_>> {
        let blank = self.attachments.is_empty()
            && self
                .composer
                .lines()
                .all(|line| line.text.trim().is_empty());
        self.names_matching(&self.composer_actions_search(), blank)
    }

    /// The menu's search as it is matched: a slash or skill sigil typed out
    /// of habit is not part of any name.
    pub(in crate::app) fn composer_actions_search(&self) -> String {
        self.composer_actions_query
            .trim()
            .trim_start_matches([completion::COMMAND_SIGIL, '$'])
            .to_lowercase()
    }

    /// Whether the `+` menu has commands or skills to search among, which
    /// with the composer's own `/resume` is every chat it is offered in. It
    /// does not depend on the draft, so the search keeps its place while
    /// words typed into the draft set the commands aside, and while a query
    /// narrows the list to nothing, so it can be undone.
    pub(in crate::app) fn composer_menu_searchable(&self) -> bool {
        !self.names_matching("", true).is_empty()
    }

    pub(in crate::app) fn names_matching(
        &self,
        query: &str,
        blank: bool,
    ) -> Vec<completion::Candidate<'_>> {
        completion::candidates(
            &self.snapshot,
            &completion::Token {
                line: 0,
                start: 0,
                end: 0,
                sigil: completion::COMMAND_SIGIL,
                query: query.to_owned(),
                tail: String::new(),
                leading: blank,
            },
        )
        .into_iter()
        .filter(|row| !(row.kind == completion::Kind::Command && row.name == COMPACT_COMMAND))
        .collect()
    }

    /// The `+` menu in the order it lists its entries, narrowed by its
    /// search, each with whether it can be pressed now.
    pub(super) fn composer_menu(&self, transitioning: bool) -> Vec<(MenuEntry<'_>, bool)> {
        let query = self.composer_actions_search();
        // Every word searched for starts a word of what the row does.
        let found = |row: ComposerRow| {
            query.split_whitespace().all(|word| {
                row.keywords()
                    .split_whitespace()
                    .any(|keyword| keyword.starts_with(word))
            })
        };
        // Naming something changes only the draft, which stays editable
        // while a turn runs and while a message waits to go.
        let names = !transitioning && !self.closed_elsewhere && !self.disconnected;
        self.composer_action_rows(transitioning)
            .into_iter()
            .filter(|(row, _)| found(*row))
            .map(|(row, enabled)| (MenuEntry::Row(row), enabled))
            .chain(
                self.composer_menu_names()
                    .into_iter()
                    .map(|name| (MenuEntry::Named(name), names)),
            )
            .collect()
    }

    /// Names `insertion` in the draft as a word of its own, through the same
    /// edit completion makes: at the caret, or at the head of the message for
    /// a skill the provider would not load from the caret, as Claude Code
    /// loads only a skill the message opens with. The caret stays with the
    /// words it was among.
    pub(in crate::app) fn name_in_draft(&mut self, insertion: &str, kind: completion::Kind) {
        let caret = self.composer.cursor().position;
        let at_caret = self.spaced_name(caret, insertion);
        // A message that opens with a command or a shell escape is read as
        // that, so a skill is never put ahead of it.
        let opened = self
            .composer
            .text()
            .trim_start()
            .starts_with([completion::COMMAND_SIGIL, '!']);
        let lead = kind == completion::Kind::Skill && !opened && {
            let offset = self
                .composer
                .lines()
                .take(caret.line)
                .map(|line| line.text.len() + line.ending.as_str().len())
                .sum::<usize>()
                + caret.column;
            let mut message = self.composer.text();
            message.insert_str(offset.min(message.len()), &at_caret);
            completion::unloaded(
                &message,
                &self.snapshot.skills,
                self.snapshot.capabilities.skill_reach,
            )
            .contains(&insertion)
        };
        let at = if lead {
            text_editor::Position { line: 0, column: 0 }
        } else {
            caret
        };
        let named = if lead {
            self.spaced_name(at, insertion)
        } else {
            at_caret
        };
        let before = self.composer.selection_span();
        let inline = self.inline_references();
        attachment_draft::move_to(
            &mut self.composer,
            text_editor::Cursor {
                position: at,
                selection: None,
            },
        );
        let edited = attachment_draft::edit(
            &mut self.composer,
            text_editor::Edit::Paste(Arc::new(named.clone())),
        );
        if lead {
            let column = caret.column + if caret.line == 0 { named.len() } else { 0 };
            self.composer.move_to(text_editor::Cursor {
                position: text_editor::Position { column, ..caret },
                selection: None,
            });
        }
        // Like any other edit, the name is one undo step, and a reference it
        // splits takes its image out with it.
        if let Some(change) = edited {
            self.composer_undo.record(
                change,
                crate::editor_history::EditKind::Other,
                before,
                self.composer.cursor(),
                std::time::Instant::now(),
            );
        }
        self.reconcile_references(inline, TrayPlace::BesideReferences);
        self.named_in_draft();
    }

    /// `insertion` as it is put in the draft at `at`: set apart by a space
    /// from a word before it and from what follows, unless that is a space
    /// already or punctuation that closes a phrase, and followed by one at
    /// the end of a line, ready for the rest of the sentence.
    pub(in crate::app) fn spaced_name(&self, at: text_editor::Position, insertion: &str) -> String {
        let line = self.composer.line(at.line);
        let text = line.as_ref().map_or("", |line| &line.text);
        let before = text
            .get(..at.column)
            .and_then(|text| text.chars().next_back());
        let after = text.get(at.column..).and_then(|text| text.chars().next());
        let lead = if before.is_some_and(|before| !before.is_whitespace()) {
            " "
        } else {
            ""
        };
        let trail = match after {
            Some(after) if after.is_whitespace() || ",.;!?)]}".contains(after) => "",
            _ => " ",
        };
        format!("{lead}{insertion}{trail}")
    }

    pub(in crate::app) fn parent_transcript_selected(&self) -> bool {
        self.selected_subagent.is_none()
    }

    /// Whether nothing has started yet, a start for the first message
    /// included.
    pub(in crate::app) fn is_draft(&self) -> bool {
        matches!(self.connection, Connection::Draft)
    }

    /// Has the chat's pull request links labeled again after this update.
    pub(in crate::app) fn relabel_pull_requests(&mut self) {
        self.pull_request_labels_built_from = None;
    }

    /// Whether the daemon's refusal of a new chat is still what this pane
    /// shows; any later error replaces it.
    pub(in crate::app) fn capacity_refused(&self) -> bool {
        self.capacity_refusal.is_some() && self.capacity_refusal == self.error
    }
    /// The draft's own model and effort, once chosen or restored. A draft
    /// still on its provider's remembered choice keeps following that.
    pub(in crate::app) fn draft_model(&self) -> Option<ChatDraftModel> {
        (self.is_draft() && self.draft_model_chosen).then(|| ChatDraftModel {
            session: self.session.id,
            provider: self.session.launch.provider,
            model: self.snapshot.selected_model.clone(),
            reasoning: self.snapshot.reasoning.clone(),
        })
    }
    /// Whether a first message the update restore refused may go again:
    /// the daemon no longer holds the restore, and the pane offers Send again.
    pub(in crate::app) fn update_restore_released(&self) -> bool {
        self.is_draft()
            && self.start_blocked == Some(blocked_recovery::Reopen::UpdateRecovery)
            && !self.update_wait.holds()
    }

    /// Lift a permanent first-start refusal once the draft names a different
    /// launch. That refusal and its diagnostic answered the previous one.
    pub(in crate::app) fn release_start_block(&mut self) {
        if self.start_blocked.take().is_some() {
            self.error = None;
        }
    }
    /// Close the account picker and forget its search, so nothing reads a
    /// query the popup no longer shows.
    pub(in crate::app) fn close_account_picker(&mut self) {
        self.account_picker = false;
        self.account_query = None;
    }
    /// Whether this draft's provider, model and account can still change: it
    /// has not started, and its first message is not on its way.
    pub(in crate::app) fn choosing(&self) -> bool {
        self.is_draft() && self.queued.is_none() && !self.choosing_attachments()
    }

    /// Why this draft's `what` (its model, its permissions) can't change
    /// now, said at the composer when one is chosen. `None` when it can, or
    /// this is no draft.
    pub(in crate::app) fn draft_choice_refusal(&self, what: &str) -> Option<String> {
        if !self.is_draft() || self.choosing() {
            return None;
        }
        Some(if self.choosing_attachments() {
            format!("Finish or cancel the file chooser before changing {what}.")
        } else {
            format!("Your first message is still being sent. Change {what} after it.")
        })
    }

    pub(in crate::app) fn permission_change_waits_for_turn(&self) -> bool {
        chat::permission_mode::changes_between_turns(self.session.launch.provider)
            && self.turn_under_way()
    }

    pub(in crate::app) fn permission_change_turn_refusal(&self) -> String {
        chat::permission_mode::between_turns_refusal(self.session.launch.provider)
    }

    pub(in crate::app) fn draft_start_refusal(&self) -> Option<(SendRefusal, &'static str)> {
        if self.choosing_attachments() {
            Some((SendRefusal::FileChooserOpen, CHOOSING_REFUSAL))
        } else if self.queued.is_some() {
            Some((SendRefusal::FirstMessagePending, FIRST_MESSAGE_PENDING))
        } else if !self.is_draft() {
            Some((SendRefusal::DraftAlreadyStarted, ALREADY_STARTED))
        } else {
            None
        }
    }

    pub(in crate::app) fn inherits_antigravity_permissions(&self) -> bool {
        self.is_draft()
            && self.session.launch.provider == Provider::Antigravity
            && !chat::antigravity_names_permissions(&self.session.launch.recipe)
    }

    pub(in crate::app) fn submit_action(&self, mode: PromptMode, button: bool) -> Action {
        if self.is_draft() && self.session.launch.provider == Provider::Antigravity {
            return Action::SubmitDraftWithPermission(
                self.target,
                mode,
                self.chosen_permission_mode()
                    .unwrap_or(ANTIGRAVITY_ASK)
                    .to_owned(),
                button,
            );
        }
        if self.inherits_remembered_draft_permission() {
            return Action::SubmitDraftWithPermission(
                self.target,
                mode,
                self.chosen_permission_mode().unwrap_or_default().to_owned(),
                button,
            );
        }
        if button {
            Action::SubmitControl(self.target, mode)
        } else {
            Action::Submit(self.target, mode)
        }
    }

    pub(in crate::app) fn inherits_remembered_draft_permission(&self) -> bool {
        self.is_draft()
            && matches!(
                self.session.launch.provider,
                Provider::Claude | Provider::Codex
            )
            && self
                .session
                .launch
                .recipe
                .environment
                .contains_key(REMEMBERED_DRAFT_PERMISSION)
    }

    pub(in crate::app) fn composer_submit_available(&self) -> bool {
        self.start_blocked.is_none()
            && self.queued.is_none()
            && (self.is_draft()
                || (!self.disconnected
                    && (!self.provider_stopped() || self.can_send_after_idle_resume())
                    && self.snapshot.read_only_reason.is_none()
                    && !self.provider_coming_up()))
    }

    pub(in crate::app) fn holds_composer_prompt(
        &self,
        mode: PromptMode,
        held_for_update: bool,
    ) -> bool {
        ((held_for_update || !self.followups.is_empty()) && mode != PromptMode::Steer
            || mode == PromptMode::Queue
                && !self.snapshot.capabilities.queue
                && self.turn_under_way())
            && !self.disconnected
            && !self.snapshot.exited
    }

    pub(in crate::app) fn cancel_deferred_send(&mut self) {
        self.attachment_inserts.admission.cancel_send();
        self.cancel_deferred_dictation_send();
    }
    /// Reads pull request links as `labels` say from now on, and parses again
    /// only the messages whose links now read otherwise; the rest keep their
    /// parsed text and their place.
    pub(in crate::app) fn set_pull_request_labels(
        &mut self,
        labels: Arc<pull_request_links::Labels>,
    ) {
        // Equal labels hold the same facts for the cards too.
        if *self.pull_request_labels == *labels {
            return;
        }
        // Cards read the newest labels even where no link reads otherwise.
        self.pull_request_live.publish(&labels);
        let previous = std::mem::replace(&mut self.pull_request_labels, labels.clone());
        self.preparation.set_labels(labels.clone());
        let reads_alike = |cached: &CachedItem| {
            cached
                .pull_request_links
                .iter()
                .all(|key| previous.reads_alike(&labels, key))
        };
        for child in &mut self.kept_children {
            child.cache.retain(|_, cached| reads_alike(cached));
        }
        self.kept_children.retain(|child| !child.cache.is_empty());
        let mut changed = false;
        // Each prepared message knows what it links to, so this reads no
        // text. One still being prepared is checked when it arrives.
        for (id, cached) in self
            .cache
            .edit()
            .iter_mut()
            .chain(self.child_cache.iter_mut())
        {
            if reads_alike(cached) {
                continue;
            }
            if cached.relabel() {
                self.preparation.forget(id);
                changed = true;
            }
        }
        if changed && self.visible.load(Ordering::Relaxed) {
            let snapshot = self.snapshot.clone();
            self.prepare_transcript_cache(&snapshot);
        }
        if changed {
            // A search reads links as their labels, which have just changed.
            self.refresh_find_work();
        }
    }

    /// Highlights the transcript's code blocks and the shown patches in
    /// `theme` from now on, recolouring the patches only when it changed.
    pub(in crate::app) fn change_syntax_theme(
        &mut self,
        theme: crate::settings::SyntaxTheme,
    ) -> Task<Message> {
        if self.syntax_theme == theme {
            return Task::none();
        }
        self.set_syntax_theme(theme);
        self.recolour_changes()
    }

    /// Highlights the transcript's code blocks in `theme` from now on.
    pub(in crate::app) fn set_syntax_theme(&mut self, theme: crate::settings::SyntaxTheme) {
        if self.syntax_theme == theme {
            return;
        }
        self.syntax_theme = theme;
        self.kept_children.clear();
        self.preparation.clear();
        for plan in self.plans.values_mut() {
            plan.fences.sync(theme, [&plan.items]);
        }
        for cached in self
            .cache
            .edit()
            .values_mut()
            .chain(self.child_cache.values_mut())
        {
            if cached.item.as_ref().is_some_and(|item| {
                CachedItem::prose(&item.content).is_some()
                    || chat::coordination::may_recognize(item, self.session.launch.provider)
            }) {
                // Keep logical text/selection while the new palette is
                // prepared, without highlighting all historical fences here.
                preparation::retire_styles(std::mem::take(&mut cached.fences));
                cached.preparing = true;
                cached.revision = CachedItem::next_revision();
            } else {
                cached.rehighlight(theme);
            }
        }
        if self.visible.load(Ordering::Relaxed) {
            let snapshot = self.snapshot.clone();
            self.prepare_transcript_cache(&snapshot);
        }
    }
    pub(in crate::app) fn automatic_account_enabled(&self) -> bool {
        self.session
            .launch
            .recipe
            .environment
            .get(account::routing::AUTOMATIC_MARKER)
            .is_some_and(|enabled| enabled == "1")
    }

    pub(in crate::app) fn reported_account_limit(&self) -> bool {
        let now = self.source_now_ms().unwrap_or_default();
        self.usage_limit.as_ref().is_some_and(|limit| {
            crate::chat::failure::account_wide_limit(&limit.summary)
                && !limit.has_reset(now)
                && (limit.resets_at.is_some()
                    || self.snapshot.finished_at.is_some_and(|at| {
                        now.saturating_sub(at) <= account::schedule::DISPLAY_STALE_AFTER
                    }))
        })
    }

    pub(in crate::app) fn set_source_clock(
        &mut self,
        source_clock: Option<chat::client::SourceClock>,
    ) {
        self.source_clock = source_clock;
        self.shared_source_clock.set(source_clock);
    }

    pub(super) fn shared_source_clock(&self) -> disclosure::SharedSourceClock {
        self.shared_source_clock.clone()
    }

    pub(in crate::app) fn source_now_ms(&self) -> Option<u64> {
        self.source_clock
            .map(chat::client::SourceClock::now)
            .or_else(chat::now_ms)
    }

    pub(in crate::app) fn parent_scroll(&self) -> view::Scroll {
        self.observed_scroll
            .borrow()
            .get(&None)
            .copied()
            .unwrap_or(self.scroll)
    }

    pub(in crate::app) fn settled_history_scroll(&self) -> Option<view::Scroll> {
        let scroll = self.parent_scroll();
        (scroll.history_layout() == Some(self.history_layout())).then_some(scroll)
    }

    pub(in crate::app) fn awaits_history_viewport(&self) -> bool {
        self.deferred_hold
            || self
                .deferred_page
                .is_some_and(|page| page.needs_viewport(self.scroll_memory.edge(None)))
            // A newly settled layout can put a held reader back at the end.
            || (self.window_held && self.sought.is_none())
    }

    pub(in crate::app) fn defer_history_hold(&mut self) {
        // When the live window already holds Latest, a wheel away from its
        // end replaces the deferred snap to the bottom.
        if self.deferred_page == Some(HistoryNavigation::Latest) && !self.needs_latest_history() {
            self.deferred_page = None;
        }
        self.deferred_hold = true;
    }

    pub(in crate::app) fn live_window_end(&self) -> Option<u64> {
        (self.window_items().count() as u64)
            .checked_sub(1)
            .map(|offset| self.snapshot.history.before + offset)
    }

    pub(in crate::app) fn needs_latest_history(&self) -> bool {
        self.snapshot.has_later
            || self.window_held
            || self.snapshot.history_loading
            || self
                .page_request
                .is_some_and(|(page, _)| page == view::Page::Earlier)
    }

    pub(in crate::app) fn item_expanded(&self, id: &str) -> bool {
        match &self.selected_subagent {
            Some(child) => self
                .child_expanded
                .get(child)
                .is_some_and(|set| set.contains(id)),
            None => self.expanded.contains(id),
        }
    }
    pub(in crate::app) fn row_expanded(&self, item: &chat::Item) -> bool {
        if self
            .find_expanded_rows
            .iter()
            .any(|row| self.owns_row(row, item))
        {
            return true;
        }
        self.row_expansions
            .iter()
            .find_map(|(row, open)| self.owns_row(row, item).then_some(*open))
            .unwrap_or_else(|| {
                !requires_row_identity(&self.colliding_row_ids, &item.id)
                    && self.item_expanded(&item.id)
            })
    }

    pub(in crate::app) fn fold_key(&self, item: &chat::Item, part: &str) -> String {
        format!("{}#{part}", self.cache_key(item))
    }

    pub(in crate::app) fn part_unfolded(&self, key: &str) -> bool {
        match &self.selected_subagent {
            Some(child) => self
                .child_unfolded
                .get(child)
                .is_some_and(|set| set.contains(key)),
            None => self.unfolded.contains(key),
        }
    }

    pub(in crate::app) fn row_part_unfolded(&self, item: &chat::Item, part: &str) -> bool {
        self.row_unfolded_parts(item).any(|open| open == part)
            || (!requires_row_identity(&self.colliding_row_ids, &item.id)
                && self.part_unfolded(&self.fold_key(item, part)))
    }

    pub(in crate::app) fn row_unfolded_parts<'a>(
        &'a self,
        item: &'a chat::Item,
    ) -> impl Iterator<Item = &'a str> {
        self.row_unfolded
            .iter()
            .chain(&self.find_unfolded_rows)
            .filter_map(|(row, part)| self.owns_row(row, item).then_some(part.as_str()))
    }
    pub(super) fn prepared_prompt(&self, item: &chat::Item) -> Option<&prompt::Prepared> {
        self.presentation_cache()
            .get(self.cache_key(item))
            .filter(|cached| {
                !cached.placeholder
                    && cached
                        .item
                        .as_deref()
                        .is_some_and(|shown| std::ptr::eq(shown, item))
            })?
            .prompt
            .as_deref()
    }
    pub(in crate::app) fn cache_key<'a>(&'a self, item: &'a chat::Item) -> &'a str {
        let keys = if self.selected_subagent.is_some() {
            &self.child_cache_keys
        } else {
            &self.parent_cache_keys
        };
        row_cache_key(keys, item)
    }

    pub(super) fn presentation_cache(&self) -> &HashMap<String, CachedItem> {
        if self.selected_subagent.is_some() {
            &self.child_cache
        } else {
            &self.cache
        }
    }
    pub(super) fn presentation_cache_mut(&mut self) -> &mut HashMap<String, CachedItem> {
        if self.selected_subagent.is_some() {
            &mut self.child_cache
        } else {
            self.cache.edit()
        }
    }

    pub(in crate::app) fn current_disclosure_stamp(
        &self,
    ) -> (
        revised::Stamp,
        revised::Stamp,
        revised::Stamp,
        revised::Stamp,
        revised::Stamp,
        revised::Stamp,
        revised::Stamp,
        revised::Stamp,
    ) {
        (
            self.expanded.stamp(),
            self.opened.stamp(),
            self.edits_unfolded.stamp(),
            self.unfolded.stamp(),
            self.row_expansions.stamp(),
            self.row_unfolded.stamp(),
            self.find_expanded_rows.stamp(),
            self.find_unfolded_rows.stamp(),
        )
    }

    pub(in crate::app) fn ensure_cache_synced(&self) {
        if self.cache_synced_stamp.get() != Some(self.cache.stamp()) {
            self.dirty_transcript_items.borrow_mut().mark_all();
        }
    }

    pub(in crate::app) fn mark_cache_synced(&self) {
        self.cache_synced_stamp.set(Some(self.cache.stamp()));
    }

    pub(in crate::app) fn ensure_disclosure_synced(&self) {
        if self.disclosure_synced_stamp.get() != Some(self.current_disclosure_stamp()) {
            self.dirty_transcript_items.borrow_mut().mark_all();
        }
    }

    pub(in crate::app) fn mark_disclosure_synced(&self) {
        self.disclosure_synced_stamp
            .set(Some(self.current_disclosure_stamp()));
    }

    pub(in crate::app) fn ensure_snapshot_synced(&self) {
        if self.snapshot_synced.borrow().as_ptr() != Arc::as_ptr(&self.snapshot) {
            self.dirty_transcript_items.borrow_mut().mark_all();
        }
    }

    pub(in crate::app) fn mark_snapshot_synced(&self) {
        *self.snapshot_synced.borrow_mut() = Arc::downgrade(&self.snapshot);
    }

    pub(in crate::app) fn note_disclosure_turn(&mut self, key: String) {
        self.dirty_transcript_items.borrow_mut().mark_turn(key);
        self.mark_disclosure_synced();
    }

    pub(in crate::app) fn note_disclosure_item(&mut self, item: &chat::Item) {
        if self.selected_subagent.is_none() {
            let mut dirty = self.dirty_transcript_items.borrow_mut();
            if let Some(index) = self
                .snapshot
                .items
                .iter()
                .position(|candidate| std::ptr::eq(candidate.as_ref(), item))
            {
                dirty.mark_item(index);
            } else {
                let mut matched = false;
                for (index, candidate) in self.snapshot.items.iter().enumerate() {
                    if candidate.id == item.id {
                        dirty.mark_item(index);
                        matched = true;
                    }
                }
                if !matched {
                    dirty.mark_all();
                }
            }
            drop(dirty);
            self.mark_disclosure_synced();
        }
    }
    pub(in crate::app) fn active_items(&self) -> Option<&[Arc<chat::Item>]> {
        match self.selected_subagent.as_deref() {
            Some(id) => self
                .snapshot
                .subagents
                .iter()
                .find(|agent| agent.id == id)
                .map(|agent| agent.items.as_slice()),
            None => Some(&self.snapshot.items),
        }
    }

    pub(in crate::app) fn active_item(&self, id: &str) -> Option<&Arc<chat::Item>> {
        self.active_items()?.iter().find(|item| item.id == id)
    }

    pub(in crate::app) fn row_target(&self, item: &chat::Item) -> RowTarget {
        let owner = self.row_owners.anchor(item).cloned().or_else(|| {
            self.presentation_cache()
                .get(self.cache_key(item))
                .and_then(|cached| cached.item.as_ref())
                .filter(|cached| std::ptr::eq(cached.as_ref(), item))
                .or_else(|| {
                    self.active_items()?
                        .iter()
                        .find(|row| std::ptr::eq(row.as_ref(), item))
                })
                .map(Arc::downgrade)
        });
        RowTarget {
            id: item.id.clone(),
            item: owner.unwrap_or_default(),
            child: self.selected_subagent.clone(),
            #[cfg(test)]
            test_by_id: false,
        }
    }

    pub(in crate::app) fn owns_row(&self, row: &RowTarget, item: &chat::Item) -> bool {
        row.is(
            self.row_owners.identity(item),
            self.selected_subagent.as_deref(),
        )
    }

    pub(in crate::app) fn action_item(&self, row: &RowTarget) -> Option<&Arc<chat::Item>> {
        #[cfg(test)]
        if row.test_by_id {
            return self.active_item(&row.id);
        }
        self.active_items()?
            .iter()
            .find(|item| item.id == row.id && self.owns_row(row, item))
    }

    pub(in crate::app) fn preview_requested(&self, item: &chat::Item) -> bool {
        self.preview_request
            .as_ref()
            .is_some_and(|row| self.owns_row(row, item))
    }

    pub(super) fn coordination_for(&self, item: &chat::Item) -> Option<&coordination::Coordinated> {
        let cached = self.presentation_cache().get(self.cache_key(item))?;
        cached
            .item
            .as_deref()
            .filter(|owner| std::ptr::eq(*owner, item))?;
        cached.coordination.as_deref()
    }

    pub(in crate::app) fn inline_copy_text(
        &self,
        row: &RowTarget,
        part: CopyPart,
    ) -> Option<String> {
        let item = self.action_item(row)?;
        let card = self.coordination_for(item).filter(|card| card.is_card());
        let copy = match part {
            CopyPart::Text => card.and_then(coordination::Coordinated::copy_text),
            CopyPart::Step(place) => card.and_then(|card| card.copy_step_text(place)),
            _ => None,
        };
        if let Some(copy) = copy {
            return Some(copy);
        }
        self.item_copy_text(part, &item.content)
    }

    /// Show `selected`'s transcript, or the conversation's own with `None`,
    /// in place of the one shown: what choosing a subagent's row changes in
    /// the chat itself, apart from resuming history navigation.
    pub(in crate::app) fn select_subagent(&mut self, selected: Option<String>) {
        self.find_navigation.cancel_all();
        if selected != self.selected_subagent {
            self.page_previews.clear_sight();
            self.scroll_memory.cancel_history_wheel();
            self.dismiss_image_viewer();
            self.deferred_hold = false;
            self.restore_find_disclosures();
            self.find_matches.edit().clear();
            self.find_index = 0;
            self.switch_child_cache(selected.as_deref());
            self.selected_subagent = selected;
            self.row_owners.clear();
            self.dirty_transcript_items.borrow_mut().mark_all();
        }
        // Paging toward a reader waiting in the main transcript's
        // history waits while they read a subagent, and resumes
        // once they are back there; paging at an edge they
        // scrolled to does not.
        if !matches!(
            self.deferred_page,
            Some(HistoryNavigation::Seek | HistoryNavigation::ContinueSeek)
        ) {
            self.deferred_page = None;
        }
        self.selection_document.get_mut().clear();
        let snapshot = self.snapshot.clone();
        self.prepare_transcript_cache(&snapshot);
        self.refresh_find();
        images::sync(self);
    }

    pub(in crate::app) fn switch_child_cache(&mut self, selected: Option<&str>) {
        let returning = self
            .kept_children
            .iter()
            .position(|child| Some(child.id.as_str()) == selected)
            .and_then(|index| self.kept_children.remove(index));
        let mut left = std::mem::replace(
            &mut self.child_cache,
            returning.map(|child| child.cache).unwrap_or_default(),
        );
        let Some(id) = self.child_cache_context.take() else {
            return;
        };
        self.child_cache_keys.clear();
        left.retain(|key, cached| {
            // A growing answer's last accepted presentation can outlive its
            // idle parser. Pending work and image reads restart on demand.
            if cached.placeholder
                || cached.image_item.is_some()
                || (cached.preparing && !self.preparation.is_idle(key))
            {
                return false;
            }
            cached.preparing = false;
            true
        });
        if left.is_empty() {
            return;
        }
        // A prepared row can still own its source after a new publication
        // replaces it in the snapshot. Include that backing in the budget.
        let bytes = left
            .values()
            .map(|cached| {
                cached.estimated_heap_bytes()
                    + cached
                        .item
                        .as_ref()
                        .map_or(0, |item| item.content.byte_len())
            })
            .sum::<usize>();
        if bytes > warm::CHAT_BYTES {
            return;
        }
        let mut kept_bytes = self
            .kept_children
            .iter()
            .map(|child| child.bytes)
            .sum::<usize>();
        while self.kept_children.len() >= crate::context_tree::KEPT
            || kept_bytes + bytes > warm::CHAT_BYTES
        {
            kept_bytes -= self.kept_children.pop_front().unwrap().bytes;
        }
        self.kept_children.push_back(KeptChild {
            id,
            cache: left,
            bytes,
        });
    }

    #[cfg(test)]
    pub(in crate::app) fn prepare_child_cache(&mut self, snapshot: &Snapshot) {
        self.prepare_transcript_cache(snapshot);
    }
    pub(in crate::app) fn active_scroll(&self) -> view::Scroll {
        self.observed_scroll
            .borrow()
            .get(&self.selected_subagent)
            .copied()
            .unwrap_or_else(|| match self.selected_subagent.as_ref() {
                Some(id) => self.subagent_scroll.get(id).copied().unwrap_or_default(),
                None => self.scroll,
            })
    }

    /// Reads every shown time again once the soonest of them reads
    /// differently, as "5 min ago" becoming "6 min ago". Until one is due
    /// this is a comparison; the full times in tooltips never change.
    pub(in crate::app) fn relabel_times(&mut self, calendar: &crate::ui_controls::Calendar) {
        if self.stamps_change_at.is_none_or(|due| calendar.at() < due) {
            return;
        }
        let mut changes = None;
        for cached in self
            .cache
            .edit()
            .values_mut()
            .chain(self.child_cache.values_mut())
            .chain(
                self.kept_children
                    .iter_mut()
                    .flat_map(|child| child.cache.values_mut()),
            )
        {
            let Some((at, label, _)) = cached.stamp.as_mut() else {
                continue;
            };
            if let Some(time) = crate::ui_controls::timestamp_ms(*at) {
                let recent = calendar.recent(time);
                *label = recent.text;
                changes = sooner(changes, recent.changes);
            }
        }
        if let Some(stamp) = self.finished_stamp.as_mut()
            && let Some(time) = crate::ui_controls::timestamp_ms(stamp.at)
        {
            let recent = calendar.recent(time);
            stamp.when = recent.in_sentence();
            changes = sooner(changes, recent.changes);
        }
        self.stamps_change_at = changes;
    }

    pub(super) fn prepare_transcript_cache(
        &mut self,
        snapshot: &Snapshot,
    ) -> preparation::MetadataRetirement {
        self.preparation.take_deferred();
        self.prepare_transcript_cache_from(snapshot, None)
    }

    pub(in crate::app) fn prepare_local_prompt(&mut self) {
        if !self.visible.load(Ordering::Relaxed) {
            self.preparation.clear_local();
            return;
        }
        match self.local_prompt() {
            Some(prompt) => {
                if prompt.presentation.prepared.is_none() {
                    let source = prompt.source.clone();
                    self.preparation
                        .stage_local(self.target, &source, self.syntax_theme);
                }
            }
            None => self.preparation.clear_local(),
        }
    }

    pub(in crate::app) fn resume_preparation(&mut self) {
        self.prepare_local_prompt();
        if !self.visible.load(Ordering::Relaxed) {
            return;
        }
        if let Some(cursor) = self.preparation.take_deferred() {
            let snapshot = self.snapshot.clone();
            self.prepare_transcript_cache_from(&snapshot, Some(cursor));
        }
    }

    pub(super) fn prepare_transcript_cache_from(
        &mut self,
        snapshot: &Snapshot,
        resume: Option<usize>,
    ) -> preparation::MetadataRetirement {
        let mut retired_metadata = preparation::MetadataRetirement::default();
        let _stage = chat_stage::scope(Stage::PrepareChild);
        let mut presentation_changed = false;
        let context = self.selected_subagent.clone();
        let theme = self.syntax_theme;
        let provider = self.session.launch.provider;
        let handle = self.handle().cloned();
        let reader_proofs = self.scroll_memory.reader_proofs(context.as_deref());
        self.preparation.set_reader_proofs(reader_proofs.clone());
        self.preparation.set_provider(provider);
        let expanded = context
            .as_ref()
            .and_then(|id| self.child_expanded.get(id))
            .unwrap_or(&self.expanded);
        let is_parent = context.is_none();
        let mut dirty_parent_all =
            is_parent && self.cache_synced_stamp.get() != Some(self.cache.stamp());
        let mut dirty_parent_items: Vec<usize> = Vec::new();
        let cache = if context.is_some() {
            &mut self.child_cache
        } else {
            self.cache.edit()
        };
        // Each transcript has its own streaming lifecycle: a child can keep
        // running after the parent finishes. Only its newest item can grow;
        // older items release their parser and highlighter continuation.
        let selected = self
            .selected_subagent
            .as_ref()
            .and_then(|id| snapshot.subagents.iter().find(|agent| &agent.id == id));
        let (items, busy) = selected.map_or((snapshot.items.as_slice(), snapshot.busy), |agent| {
            (agent.items.as_slice(), agent.is_running())
        });
        let aliases = if context.is_some() {
            &mut self.child_cache_keys
        } else {
            &mut self.parent_cache_keys
        };
        let had_aliases = !aliases.is_empty();
        if resume.is_none() {
            self.colliding_row_ids.clear();
            let mut primary = HashMap::new();
            for item in items {
                let current = primary.entry(item.id.as_str()).or_insert(item);
                if !Arc::ptr_eq(current, item) {
                    self.colliding_row_ids.insert(item.id.clone());
                    // Prefer the opaque provider item over a prose part where
                    // possible so ID-only provider operations retain its key.
                    if !matches!(item.content, ItemContent::Text { .. })
                        || matches!(current.content, ItemContent::Text { .. })
                    {
                        *current = item;
                    }
                }
            }
            aliases.clear();
            if !self.colliding_row_ids.is_empty() {
                for item in items {
                    if Arc::ptr_eq(primary[item.id.as_str()], item) {
                        continue;
                    }
                    let address = Arc::as_ptr(item) as usize;
                    let mut alias = format!("\0chat-row:{address}");
                    while primary.contains_key(alias.as_str()) {
                        alias.push('0');
                    }
                    aliases.insert(address, alias);
                }
            }
            let live = |row: &RowTarget| self.row_owners.is_live(&row.item);
            if self.row_expansions.iter().any(|(row, _)| !live(row)) {
                self.row_expansions.edit().retain(|(row, _)| live(row));
            }
            if self.row_unfolded.iter().any(|(row, _)| !live(row)) {
                self.row_unfolded.edit().retain(|(row, _)| live(row));
            }
            if self.find_expanded_rows.iter().any(|row| !live(row)) {
                self.find_expanded_rows.edit().retain(live);
            }
            if self.find_unfolded_rows.iter().any(|(row, _)| !live(row)) {
                self.find_unfolded_rows.edit().retain(|(row, _)| live(row));
            }
        }
        let row_expanded = |item: &chat::Item| {
            let identity = self.row_owners.identity(item);
            if self
                .find_expanded_rows
                .iter()
                .any(|row| row.is(identity, context.as_deref()))
            {
                return true;
            }
            self.row_expansions
                .iter()
                .find_map(|(row, open)| row.is(identity, context.as_deref()).then_some(*open))
                .unwrap_or_else(|| {
                    !requires_row_identity(&self.colliding_row_ids, &item.id)
                        && expanded.contains(&item.id)
                })
        };
        // A report folded into its agent's launch is shown, and so prepared,
        // while the launch's row is open.
        let folded_open: HashSet<usize> = if context.is_none() {
            self.reports
                .values()
                .filter(|&&(launch, _)| {
                    items.get(launch).is_some_and(|launch| row_expanded(launch))
                })
                .map(|&(_, report)| report)
                .collect()
        } else {
            HashSet::new()
        };
        let context_changed = resume.is_none()
            && self.preparation.sync_context(
                self.target,
                snapshot.session_id.as_deref(),
                context.as_deref(),
                items
                    .iter()
                    .map(|item| row_cache_key(aliases, item))
                    .collect(),
            );
        let aliases_changed = resume.is_none() && (had_aliases || !aliases.is_empty());
        if (context_changed || aliases_changed) && !cache.is_empty() {
            if is_parent {
                dirty_parent_all = true;
            }
            // Reused rows must belong to the exact source in this context, at
            // their current key. A duplicate ID's alias may have disappeared.
            let current: HashSet<_> = items.iter().map(Arc::as_ptr).collect();
            cache.retain(|key, cached| {
                let Some(item) = cached.item.as_ref() else {
                    return false;
                };
                let listed = current.contains(&Arc::as_ptr(item));
                if context_changed && (cached.reader_context != context || !listed) {
                    return false;
                }
                key == row_cache_key(aliases, item) && (key == &item.id || listed)
            });
        }
        presentation_changed |= context_changed;
        let newest = items.len().wrapping_sub(1);
        let start = resume.unwrap_or(0).min(items.len());
        let end = resume.map_or(items.len(), |_| start.saturating_add(128).min(items.len()));
        let mut stopped = false;
        // Admit the rows a returning reader's saved window showed first, then
        // from the newest item back: the streaming answer and the rows a
        // reader at the latest edge sees come next, and admission that runs
        // out leaves the oldest history waiting. The cursor stores the
        // newest-back position; the saved window's rows lead every pass, and
        // are cheap to pass over once staged.
        let reading = self.scroll_memory.reading_rows(context.as_deref());
        let returning: Vec<usize> = (0..items.len())
            .rev()
            .filter(|&index| reading.contains(&items[index].id))
            .map(|index| newest - index)
            .collect();
        let walk = returning.iter().copied().chain(
            (start..end).filter(|&position| !reading.contains(&items[newest - position].id)),
        );
        for position in walk {
            let index = newest - position;
            let item = &items[index];
            let key = row_cache_key(aliases, item);
            let prefix = context
                .is_none()
                .then(|| self.prose_layout.missing_prefix.get(&index).copied())
                .flatten();
            if prefix == Some(logical_prose::MissingPrefix::Reading) && handle.is_some() {
                if !cache.get(key).is_some_and(|cached| {
                    cached.placeholder
                        && cached
                            .item
                            .as_ref()
                            .is_some_and(|old| Arc::ptr_eq(old, item))
                }) {
                    self.preparation.forget(key);
                    let mut cached = CachedItem::preparing(item, theme);
                    cached.reader_memory = self.scroll_memory.clone();
                    cached.figures = self.figures.shared(false);
                    cache.insert(key.to_owned(), cached);
                    presentation_changed = true;
                    if is_parent {
                        dirty_parent_items.push(index);
                    }
                }
                continue;
            }
            let report = matches!(
                &item.content,
                ItemContent::Delivery {
                    kind: chat::DeliveryKind::Report,
                    ..
                }
            );
            // A Report is an immutable delivery publication, even while its
            // parent or selected child is working. Its Ready must retire the
            // worker owner instead of retaining a streaming canonical copy.
            let growing = busy && index == newest && !report;
            if cache.get(key).is_some_and(|cached| {
                cached.diagnostic
                    && cached
                        .item
                        .as_ref()
                        .is_some_and(|previous| Arc::ptr_eq(previous, item))
            }) {
                continue;
            }
            if failure::diagnostic_item(provider, item) {
                let unchanged = cache
                    .get(key)
                    .and_then(|cached| cached.item.as_ref())
                    .is_some_and(|previous| Arc::ptr_eq(previous, item));
                if !unchanged {
                    let placeholder = ItemContent::Text {
                        text: String::new(),
                        thinking: false,
                        phase: chat::Phase::Commentary,
                    };
                    let mut cached =
                        CachedItem::updated(&placeholder, theme, None, false, false, None);
                    cached.token = ChangeToken::of(&item.content);
                    cached.diagnostic = true;
                    cached.item = Some(item.clone());
                    cached.reader_memory = self.scroll_memory.clone();
                    cached.figures = self.figures.shared(context.is_some());
                    cached.reader_context.clone_from(&context);
                    cache.insert(key.to_owned(), cached);
                    presentation_changed = true;
                    if is_parent {
                        dirty_parent_items.push(index);
                    }
                }
                continue;
            }
            if report && !row_expanded(item) && !folded_open.contains(&index) {
                let unchanged = cache.get(key).is_some_and(|cached| {
                    cached.report_expanded == Some(false)
                        && cached
                            .item
                            .as_ref()
                            .is_some_and(|old| Arc::ptr_eq(old, item))
                });
                if !unchanged {
                    let previous = cache.remove(key);
                    let mut cached =
                        CachedItem::updated(&item.content, theme, previous, false, false, None);
                    cached.item = Some(item.clone());
                    cached.reader_memory = self.scroll_memory.clone();
                    cached.figures = self.figures.shared(context.is_some());
                    cached.reader_context.clone_from(&context);
                    cache.insert(key.to_owned(), cached);
                    presentation_changed = true;
                    if is_parent {
                        dirty_parent_items.push(index);
                    }
                }
                continue;
            }
            let report_reveal = report
                && cache
                    .get(key)
                    .is_none_or(|cached| cached.report_expanded != Some(true));
            let coordinated = chat::coordination::may_recognize(item, provider);
            let reader_only = !reader_proofs.is_empty()
                && preparation::has_tool_reader_proofs(item, &reader_proofs);
            if CachedItem::prose(&item.content).is_some()
                || literal_content::Prepared::required(&item.content)
                || reader_only
                || coordinated
            {
                use logical_prose::ProseStart;
                let prose_start = if prefix.is_some() {
                    ProseStart::Literal
                } else if context.is_none()
                    && let Some(&fence) = self.prose_layout.fences.get(&index)
                {
                    ProseStart::Fence(fence)
                } else {
                    ProseStart::Markdown
                };
                let references = context
                    .is_none()
                    .then(|| self.prose_layout.references.get(&index))
                    .flatten();
                let matching_context = |cached: &CachedItem| {
                    cached.prose_start == prose_start
                        && logical_prose::ReferenceRows::matches(
                            cached.reference_rows.as_ref(),
                            references,
                        )
                };
                // Only validated append lineage with equal endpoint lengths
                // proves unchanged text without scanning a large body on UI.
                // Shape/role/context changes and unknown full replacements
                // retain ordinary admitted worker preparation.
                let previous = cache
                    .get(key)
                    .filter(|cached| {
                        !cached.placeholder
                            && cached.coordination.is_none()
                            && cached.reader_context == context
                            && matching_context(cached)
                    })
                    .and_then(|cached| cached.item.as_ref())
                    .cloned();
                let metadata_proven = previous.as_ref().is_some_and(|previous| {
                    !Arc::ptr_eq(previous, item)
                        && previous.role == item.role
                        && matches!((&previous.content, &item.content),
                            (ItemContent::Text { text: old, thinking: a, phase: x },
                             ItemContent::Text { text: next, thinking: b, phase: y })
                            if old.len() == next.len() && a == b && x == y)
                        && known_append(handle.as_ref(), &self.logical_prose, previous, item)
                });
                let metadata_reused = metadata_proven
                    && self.preparation.retarget_metadata(
                        previous.as_ref().unwrap(),
                        item,
                        growing,
                        theme,
                        cache[key].preparing || cache[key].prepared_while_growing,
                        cache[key].source.provisional(),
                        &mut retired_metadata,
                    );
                if metadata_reused {
                    let old = cache
                        .get_mut(key)
                        .unwrap()
                        .item
                        .replace(item.clone())
                        .unwrap();
                    retired_metadata.push(old);
                }
                let current = cache.get(key);
                let exact = current
                    .filter(|cached| !cached.placeholder && matching_context(cached))
                    .and_then(|cached| cached.item.as_ref())
                    .is_some_and(|previous| Arc::ptr_eq(previous, item));
                // A presentation of a growing answer keeps no unfinished
                // lines, so an answer it read provisionally can only be
                // finished by parsing it whole: that is the worker's to do.
                let owes_parser = !growing
                    && current.is_some_and(|cached| {
                        cached.prepared_while_growing || cached.source.provisional()
                    });
                let pending = current.is_some_and(|cached| cached.preparing)
                    || owes_parser
                    || self.preparation.contains(key);
                let proven_from_cache = current
                    .and_then(|cached| cached.item.as_ref())
                    .is_some_and(|previous| {
                        previous.role == item.role
                            && ChangeToken::of(&previous.content).shape
                                == ChangeToken::of(&item.content).shape
                            && known_append(handle.as_ref(), &self.logical_prose, previous, item)
                    });
                // Bytes alone do not bound rich-block parsing or thousands
                // of tiny fences. Every changed prose publication goes to the
                // worker; the last proven prefix remains visible meanwhile.
                if !metadata_reused && (pending || !exact || report_reveal) {
                    let replaced = self.preparation.stage_reusing(
                        (key, item, prose_start, references.cloned()),
                        growing && (!reader_only || coordinated),
                        theme,
                        |old, new| known_append(handle.as_ref(), &self.logical_prose, old, new),
                        || {
                            current.map_or_else(syntax_fences::WorkerFences::default, |cached| {
                                cached.fences.reusable()
                            })
                        },
                    );
                    // The answer being written, then the rows the reader
                    // returns to, then everything else from the newest back.
                    self.preparation.rank(
                        key,
                        if growing {
                            0
                        } else if reading.contains(&item.id) {
                            1
                        } else {
                            2 + position as u64
                        },
                    );
                    // A presentation that reaches further into the same
                    // revision of a long message is not an append when its
                    // window starts elsewhere, but what is shown stays true
                    // of it until the worker finishes.
                    let superseded = current
                        .filter(|cached| !cached.placeholder)
                        .and_then(|cached| cached.item.as_ref())
                        .is_some_and(|previous| self.logical_prose.supersedes(previous, item));
                    if replaced && !exact && !proven_from_cache && !superseded {
                        let replacement = CachedItem::preparing_replacement(
                            item,
                            theme,
                            cache
                                .get(key)
                                .filter(|cached| cached.reader_context == context),
                        );
                        cache.insert(key.to_owned(), replacement);
                        presentation_changed = true;
                        if is_parent {
                            dirty_parent_items.push(index);
                        }
                    }
                    if !cache.contains_key(key) {
                        presentation_changed = true;
                        if is_parent {
                            dirty_parent_items.push(index);
                        }
                    }
                    let cached = cache
                        .entry(key.to_owned())
                        .or_insert_with(|| CachedItem::preparing(item, theme));
                    cached.preparing = true;
                    if report {
                        cached.report_expanded = Some(true);
                        // A newly opened report has no authorized parsed body
                        // until the admitted worker returns its exact DTO.
                        cached.placeholder |= report_reveal;
                    }
                    cached.reader_memory = self.scroll_memory.clone();
                    cached.figures = self.figures.shared(context.is_some());
                    cached.reader_context.clone_from(&context);
                    if self.preparation.was_deferred() {
                        // A saved row that waits is met again at the head of
                        // the next pass; the newest-back walk resumes where
                        // this pass's own range starts.
                        self.preparation.defer(if reading.contains(&item.id) {
                            start
                        } else {
                            position
                        });
                        if resume.is_some() {
                            stopped = true;
                            break;
                        }
                    }
                    continue;
                }
            }
            let token = ChangeToken::of(&item.content);
            let mut image_changed = false;
            let append_proven = cache
                .get(key)
                .and_then(|cached| cached.item.as_ref())
                .filter(|previous| !Arc::ptr_eq(previous, item))
                .is_some_and(|previous| {
                    known_append(handle.as_ref(), &self.logical_prose, previous, item)
                });
            if let Some(cached) = cache.get_mut(key) {
                cached.reader_memory = self.scroll_memory.clone();
                cached.figures = self.figures.shared(context.is_some());
                cached.reader_context.clone_from(&context);
                if is_picture(&item.content) {
                    // Snapshot items are immutable. A retained Arc makes the
                    // common unchanged-item check constant-time; compare image
                    // content only when a replacement Arc arrives. Tail tokens
                    // alone can collide for different same-length image paths.
                    image_changed = cached.image_item.as_ref().is_none_or(|previous| {
                        !Arc::ptr_eq(previous, item) && previous.content != item.content
                    });
                    if !image_changed {
                        cached.image_item = Some(item.clone());
                    }
                }
                let unchanged = cached.item.as_ref().is_some_and(|previous| {
                    Arc::ptr_eq(previous, item) || previous.content == item.content
                });
                if unchanged {
                    cached.item = Some(item.clone());
                    if !growing {
                        // Prose whose source is provisional went to the worker above;
                        // other items never have a provisional source.
                        debug_assert!(!cached.source.provisional());
                        cached.suspend_continuations();
                    }
                    continue;
                }
                if let Some(previous) = cached.item.as_ref()
                    && let ItemContent::Text { text, .. } = &previous.content
                    && let Some(body) =
                        cached
                            .token
                            .appended_known(text, &item.content, append_proven)
                {
                    cached.extend(body, growing, theme);
                    presentation_changed = true;
                    if is_parent {
                        dirty_parent_items.push(index);
                    }
                    cached.token = token;
                    cached.item = Some(item.clone());
                    continue;
                }
            }
            let previous = cache.remove(key).filter(|_| !image_changed);
            let mut cached = CachedItem::updated(
                &item.content,
                theme,
                previous,
                row_expanded(item),
                growing,
                None,
            );
            if is_picture(&item.content) {
                cached.image_source = Some(item.clone());
                cached.image_item = Some(item.clone());
            }
            cached.item = Some(item.clone());
            cached.reader_memory = self.scroll_memory.clone();
            cached.figures = self.figures.shared(context.is_some());
            cached.reader_context.clone_from(&context);
            cache.insert(key.to_owned(), cached);
            presentation_changed = true;
            if is_parent {
                dirty_parent_items.push(index);
            }
        }
        let calendar = crate::ui_controls::Calendar::now();
        let mut changes = self.stamps_change_at;
        for position in returning.iter().copied().chain(start..end) {
            let index = newest - position;
            let item = &items[index];
            let key = row_cache_key(aliases, item);
            if let Some(cached) = cache.get_mut(key)
                && cached.stamp.as_ref().map(|stamp| stamp.0) != item.at
            {
                let stamp = item.at.and_then(|at| recorded_message_stamp(at, &calendar));
                changes = sooner(changes, stamp.as_ref().and_then(|(_, changes)| *changes));
                cached.stamp = stamp.map(|(stamp, _)| stamp);
                if is_parent {
                    dirty_parent_items.push(index);
                }
            }
        }
        self.stamps_change_at = changes;
        if resume.is_some() && !stopped && end < items.len() {
            self.preparation.defer(end);
            self.preparation.reschedule();
        }
        self.child_cache_context.clone_from(&context);
        if is_parent {
            let mut dirty = self.dirty_transcript_items.borrow_mut();
            if dirty_parent_all {
                dirty.mark_all();
            } else {
                for index in dirty_parent_items {
                    dirty.mark_item(index);
                }
            }
            drop(dirty);
            self.mark_cache_synced();
        }
        if presentation_changed {
            self.presentation_revision = self.presentation_revision.wrapping_add(1);
            self.find_navigation.changed_document();
        }
        retired_metadata
    }

    /// Install what a publication brought in the update that staged it, so
    /// each streamed chunk costs one frame rather than two. Waiting for the
    /// parse, rather than drawing the old text meanwhile, costs the UI
    /// thread less than that frame would.
    pub(in crate::app) fn settle_streaming_answer(&mut self) -> Task<Message> {
        /// Streamed publications parse in under a millisecond at the 95th
        /// percentile, and a frame of the transcript costs about 3 ms.
        const BUDGET: Duration = Duration::from_millis(2);
        // Only a chat on screen parses, as only it has subscriptions.
        if !self.presents() || !self.visible.load(Ordering::Relaxed) {
            return Task::none();
        }
        let settled = self.preparation.settle_staged(self.target, BUDGET);
        Task::batch(settled.into_iter().map(|settled| match settled {
            preparation::Settled::Ready(id, run, ready) => {
                self.markdown_prepared(self.target, &id, run, ready);
                Task::none()
            }
            preparation::Settled::Pending(task) => task,
        }))
    }

    pub(in crate::app) fn markdown_prepared(
        &mut self,
        target: Target,
        id: &str,
        run: u64,
        ready: preparation::Ready,
    ) {
        if !self.presents() {
            self.preparation.unclaim(id, run);
            return;
        }
        // Observe any replacement already published by the client before
        // validating the worker lineage; provider and UI events may interleave.
        self.refresh();
        let Some(prepared) = self.preparation.accept(target, id, run, ready) else {
            return;
        };
        let managed = self.preparation.contains(id);
        let expanded =
            self.row_expanded(prepared.item()) || self.shows_folded_report(prepared.item());
        if self
            .presentation_cache()
            .get(id)
            .is_some_and(|cached| cached.diagnostic)
            || (!expanded
                && matches!(
                    &prepared.item().content,
                    ItemContent::Delivery {
                        kind: chat::DeliveryKind::Report,
                        ..
                    }
                ))
        {
            // Disclosure/source may change while a worker is running. Retire
            // its owned output through the existing queue, never resurrect a
            // closed report or overwrite an exact diagnostic placeholder.
            prepared.discard();
            if self.selected_subagent.is_none() {
                let mut dirty = self.dirty_transcript_items.borrow_mut();
                let mut matched = false;
                for (index, item) in self.snapshot.items.iter().enumerate() {
                    if row_cache_key(&self.parent_cache_keys, item) == id {
                        dirty.mark_item(index);
                        matched = true;
                    }
                }
                if !matched {
                    dirty.mark_all();
                }
            }
            self.resume_preparation();
            return;
        }
        let labels = self.pull_request_labels.clone();
        if self.selected_subagent.is_none() {
            self.ensure_cache_synced();
        }
        let Some(cached) = self.presentation_cache_mut().get_mut(id) else {
            prepared.discard();
            if self.selected_subagent.is_none() {
                self.mark_cache_synced();
            }
            return;
        };
        let regroup = cached.coordination.is_some() || prepared.is_coordination();
        let parsed_with = prepared.labels().clone();
        prepared.install(cached, managed, expanded);
        // The labels changed while it was being prepared.
        let stale = !Arc::ptr_eq(&parsed_with, &labels)
            && cached
                .pull_request_links
                .iter()
                .any(|key| !parsed_with.reads_alike(&labels, key));
        if stale && cached.relabel() {
            self.preparation.forget(id);
            if self.visible.load(Ordering::Relaxed) {
                if self.selected_subagent.is_none() {
                    self.mark_cache_synced();
                }
                let snapshot = self.snapshot.clone();
                self.prepare_transcript_cache(&snapshot);
            }
        }
        if self.selected_subagent.is_none() {
            let mut dirty = self.dirty_transcript_items.borrow_mut();
            let mut matched = false;
            for (index, item) in self.snapshot.items.iter().enumerate() {
                if row_cache_key(&self.parent_cache_keys, item) == id {
                    dirty.mark_item(index);
                    matched = true;
                }
            }
            if !matched {
                dirty.mark_all();
            }
            drop(dirty);
            self.mark_cache_synced();
        }
        self.resume_preparation();
        if regroup && self.selected_subagent.is_none() {
            self.regroup();
        }
        self.presentation_revision = self.presentation_revision.wrapping_add(1);
        self.find_navigation.changed_document();
        self.refresh_find();
    }

    pub(in crate::app) fn refresh(&mut self) {
        self.prepare_local_prompt();
        self.refresh_session();
        self.refresh_snapshot();
        self.settle_draft_echo();
    }

    pub(in crate::app) fn refresh_snapshot(&mut self) {
        if self.retains_source_body() {
            // Warmth only owns disposable rendering. The retired source can
            // no longer hydrate this window, so neither eviction nor later
            // metadata from its connected client may replace it or its clock.
            if self.visible.load(Ordering::Relaxed) && self.presentation_evicted {
                self.install_presented_snapshot(self.snapshot.clone(), self.source_clock);
            }
            return;
        }
        if self.warm.is_some()
            && self
                .handle()
                .is_some_and(|handle| handle.resident_snapshot_with_clock().is_none())
        {
            // The client gave up the body it was keeping (a resync, or the
            // connection ended), so this presentation can no longer follow it.
            self.cool();
        }
        if self.warm.is_some()
            && !self.visible.load(Ordering::Relaxed)
            && self.handle().is_some_and(|handle| {
                handle
                    .resident_snapshot_with_clock()
                    .is_some_and(|(snapshot, _)| snapshot.generation != self.snapshot.generation)
            })
        {
            // A warm chat with queued work reads while hidden. Rather than
            // prepare what it reads where nobody sees it, it goes cold and
            // follows its hidden metadata as any other hidden chat does.
            self.cool();
        }
        if !self.presents() {
            if let Some((snapshot, clock)) = self
                .handle()
                .and_then(|handle| handle.hidden_snapshot_with_clock())
            {
                self.install_snapshot(snapshot, clock);
            }
            return;
        }
        let Some(handle) = self.handle() else {
            return;
        };
        if let Some((snapshot, source_clock)) = handle.resident_snapshot_with_clock() {
            self.install_snapshot(snapshot, source_clock);
        } else if !handle.is_connected() && self.presentation_evicted {
            // A failed hide can leave the client with metadata while this
            // runtime still owns its last already-presented publication.
            self.install_presented_snapshot(self.snapshot.clone(), self.source_clock);
        }
    }

    /// Install an authoritative hydrated publication without replacing reader
    /// interaction state. Archived conversations use the same presentation path.
    pub(in crate::app) fn install_snapshot(
        &mut self,
        mut snapshot: Arc<Snapshot>,
        source_clock: Option<chat::client::SourceClock>,
    ) {
        // Hidden publications number new children too, so a child keeps the
        // number it first appeared with for as long as it stays listed.
        self.child_ordinals.observe(&snapshot.subagents);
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
            self.observe_plan(&snapshot);
            self.release_transcript_presentation();
            self.settle_commands(&snapshot, false);
            Arc::make_mut(&mut snapshot).evict_transcript();
            // Evicted, its agents have no transcripts to scan.
            self.agent_work.observe(&snapshot.subagents);
            self.snapshot = snapshot;
            self.set_source_clock(source_clock);
            self.follow_agents_hold();
            return;
        }
        let snapshot = self.logical_prose.project(snapshot);
        self.prose_layout = self.logical_prose.layout();
        // A publication installed again projects to the one already shown,
        // whose work is already named.
        if !Arc::ptr_eq(&self.snapshot, &snapshot) {
            self.agent_work.observe(&snapshot.subagents);
            self.pull_request_tooled
                .observe(self.session.id, &self.snapshot, &snapshot);
        }
        self.install_presented_snapshot(snapshot, source_clock);
        // A subagent that appeared under a resting pointer keeps the row it
        // appeared in until the pointer leaves.
        self.follow_agents_hold();
    }

    /// Note the turn in which `snapshot`'s plan changed, returning whether the
    /// installed snapshot's plan was pinned. A plan first seen, restored with
    /// the conversation or published while this window was away, counts as
    /// the current turn's.
    pub(in crate::app) fn observe_plan(&mut self, snapshot: &Snapshot) -> bool {
        let pinned = view::pinned_plan(&self.snapshot, self.plan_turn).is_some();
        if snapshot.plan != self.snapshot.plan {
            self.plan_turn = snapshot.turn_generation;
        }
        pinned
    }

    /// Rebuild disposable presentation from a publication that is already
    /// projected. In particular a frozen Resume source has no raw-part owner
    /// or cache-only read subscription left to recreate.
    pub(in crate::app) fn install_presented_snapshot(
        &mut self,
        mut snapshot: Arc<Snapshot>,
        source_clock: Option<chat::client::SourceClock>,
    ) {
        let plan_was_pinned = self.observe_plan(&snapshot);
        let page_requested = self.page_request.is_some();
        if snapshot.history.unfetched != self.snapshot.history.unfetched {
            self.earlier_page_failed = false;
        }
        self.scroll_memory.latest_source(
            self.page_request
                .filter(|(page, _)| *page == view::Page::Latest)
                .map(|(_, generation)| generation),
            snapshot.generation,
            snapshot.has_later,
            snapshot.history_loading,
        );
        if self.page_request.is_some_and(|(_, generation)| {
            snapshot.generation > generation && !snapshot.history_loading
        }) && self.commands.iter().all(|pending| pending.page.is_none())
        {
            self.page_request = None;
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
            return;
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
            && view::later_history(&snapshot) > view::later_history(&self.snapshot);
        if !self.parent_scroll().at_bottom()
            && (held_activity
                || !snapshot.has_later
                    && self.page_request.is_none()
                    && !snapshot.history_loading
                    && snapshot.items.last().is_some_and(|item| {
                        let token = ChangeToken::of(&item.content);
                        self.cache
                            .get(row_cache_key(&self.parent_cache_keys, item))
                            .map_or_else(
                                || {
                                    self.last_presented_tail.as_ref().is_none_or(
                                        |(id, previous)| id != &item.id || *previous != token,
                                    )
                                },
                                |cached| cached.token != token,
                            )
                    }))
        {
            self.unseen_activity = true;
        }
        self.history
            .refresh(self.session.launch.provider, &snapshot.items);
        if self
            .selected_subagent
            .as_ref()
            .is_some_and(|id| !snapshot.subagents.iter().any(|agent| &agent.id == id))
        {
            self.restore_find_disclosures();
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
        let same_ids = |old: &[Arc<chat::Item>], new: &[Arc<chat::Item>]| {
            old.len() == new.len() && old.iter().zip(new).all(|(old, new)| old.id == new.id)
        };
        let same_parent = same_ids(&self.snapshot.items, &snapshot.items);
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
                let handle = self.handle().cloned();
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
            .chain(self.child_unfolded.values().map(HashSet::len))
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
                    unfolded.retain(|key| {
                        key.rsplit_once('#')
                            .is_some_and(|(id, _)| live.contains(id))
                    });
                }
            }
            self.child_expanded.retain(|_, choices| !choices.is_empty());
            self.child_unfolded.retain(|_, choices| !choices.is_empty());
            let empty = HashSet::new();
            let no_turns = HashMap::new();
            for (child, disclosure) in &mut self.child_find_disclosure {
                disclosure.retain(
                    self.child_expanded.get(child).map_or(&empty, |set| &**set),
                    self.child_unfolded.get(child).unwrap_or(&empty),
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
        self.answers
            .retain(|(id, _), _| snapshot.requests.iter().any(|request| &request.id == id));
        for request in &snapshot.requests {
            for field in &request.fields {
                self.answers
                    .entry((request.id.clone(), field.id.clone()))
                    .or_insert_with(|| {
                        // A preset a choices-only field would refuse is not
                        // shown as an answer the reader could not have given.
                        let refused = field.choices_only
                            && !field
                                .choices
                                .iter()
                                .any(|choice| choice.id == field.initial);
                        if field.initial.is_empty() || refused {
                            Vec::new()
                        } else {
                            vec![field.initial.clone()]
                        }
                    });
            }
        }
        self.plans.retain(|id, _| {
            snapshot
                .requests
                .iter()
                .any(|request| &request.id == id && request.kind == chat::RequestKind::Plan)
        });
        for request in &snapshot.requests {
            if request.kind != chat::RequestKind::Plan {
                continue;
            }
            let plan = self
                .plans
                .entry(request.id.clone())
                .or_insert_with(|| PendingPlan {
                    text: String::new(),
                    items: Arc::default(),
                    fences: crate::code_fence::Fences::default(),
                    feedback: text_editor::Content::new(),
                });
            if plan.text != request.description {
                plan.text = request.description.clone();
                plan.items = crate::code_fence::parse(&request.description);
                plan.fences.sync(self.syntax_theme, [&plan.items]);
            }
        }
        if snapshot.composer != self.snapshot.composer
            && self.composer.text().trim().is_empty()
            && let Some(text) = &snapshot.composer
        {
            self.replace_draft(text_editor::Content::with_text(text));
        }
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
        let turns = (grouping_dirty
            || plan_was_pinned != view::pinned_plan(&snapshot, self.plan_turn).is_some()
            || working_on_newest(&self.snapshot) != working_on_newest(&snapshot)
            || !turn::same_structure(&self.snapshot.items, &snapshot.items)
            || !same_agents(&self.snapshot.subagents, &snapshot.subagents))
        .then(|| self.transcript_turns(&snapshot));
        if let Some(turns) = &turns {
            carry_step_disclosures(
                &mut self.opened,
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
                &self.turns,
                turns,
                &snapshot.items,
            );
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
        if snapshot.error != self.snapshot.error
            && let Some(error) = &snapshot.error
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
        self.snapshot = snapshot;
        self.mark_snapshot_synced();
        self.unfold_emptied_queue();
        drop(retired_metadata);
        self.presentation_evicted = false;
        tracing::trace!(target: "cagents::memory", process_id = std::process::id(), owner = "chat_runtime", chat_id = %self.session.id, resident_bytes = self.snapshot.transcript_bytes(), cache_entries = self.cache.len(), exposed_presentation_bytes = self.cache.values().map(CachedItem::retained_bytes).sum::<usize>());
        self.refresh_failure_ui();
        images::sync(self);
        self.refresh_find();
    }

    /// How many running subagents cancelling the turn would also stop.
    pub(in crate::app) fn interrupt_casualties(&self) -> usize {
        self.snapshot
            .subagents
            .iter()
            .filter(|agent| agent.stopped_by_interrupt(&self.snapshot.capabilities))
            .count()
    }

    pub(in crate::app) fn restore_find_disclosures(&mut self) {
        self.restore_failure_find();
        let mut collapsed = self.find_disclosure.restore(
            &mut self.expanded,
            self.unfolded.edit(),
            &mut self.opened,
        );
        // Restoring reads a child's disclosures before it writes them; an
        // absent child has nothing to restore, so give it no entry.
        let mut no_items = Revised::default();
        let mut child_collapsed = Vec::new();
        for (child, mut disclosure) in self.child_find_disclosure.drain() {
            let restored = disclosure.restore(
                self.child_expanded.get_mut(&child).unwrap_or(&mut no_items),
                self.child_unfolded.entry(child.clone()).or_default(),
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

    pub(in crate::app) fn reveal_child_find_match(&mut self, key: &str) {
        self.reveal_failure_for_find(key);
        self.apply_find_plan(key);
    }

    pub(in crate::app) fn refresh_find(&mut self) {
        self.refresh_failure_previews();
        self.refresh_find_work();
    }
    pub(in crate::app) fn is_visible(&self) -> bool {
        self.visible.load(Ordering::Relaxed)
    }

    pub(in crate::app) fn set_disconnected(&mut self, disconnected: bool) {
        self.disconnected = disconnected;
        if disconnected {
            self.deferred_hold = false;
        }
    }

    pub(in crate::app) fn set_visible(&mut self, visible: bool) -> Result<(), String> {
        if !visible {
            self.file_suggestions.hide();
            // Rows that are no longer drawn hear no pointer leave them, so
            // the hold the pointer took on them ends here instead.
            self.agents_hold = None;
            self.find_navigation.cancel_all();
            self.preparation.clear_local();
            self.forget_local_presentations();
        }
        let changed = self.visible.swap(visible, Ordering::Relaxed) != visible;
        let rewarmed = visible && self.warm.take().is_some();
        if !visible && changed && self.warm.is_none() && self.keeps_warm() {
            self.warm = Some(warm::stamp());
        }
        images::sync(self);
        let result = self.present();
        if visible {
            if changed {
                // Times read while it was hidden may have moved on.
                self.relabel_times(&crate::ui_controls::Calendar::now());
                self.refresh();
                if self.presentation_evicted
                    && (self.snapshot.error.is_some() || self.error.is_some())
                {
                    // A disconnected cold chat may retain only current error
                    // metadata and will never send a hydration wake.
                    self.refresh_failure_ui();
                }
                self.observe_visible_limit();
            }
            if rewarmed {
                // Work that waited while hidden: items still loading when the
                // chat hid, and a syntax theme changed meanwhile. Everything
                // else is already prepared, so this only revisits the window.
                let snapshot = self.snapshot.clone();
                drop(self.prepare_transcript_cache(&snapshot));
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

    /// Whether this chat's presentation stays in place while it is hidden.
    pub(in crate::app) fn presents(&self) -> bool {
        self.visible.load(Ordering::Relaxed) || self.warm.is_some()
    }

    /// Whether hiding this chat may keep its disposable presentation. A
    /// frozen source owns its one projected window; other chats also need
    /// their client to retain the body they can refresh.
    pub(in crate::app) fn keeps_warm(&self) -> bool {
        !self.presentation_evicted
            && (self.retains_source_body()
                || self.handle().is_some_and(|handle| {
                    handle.is_connected() && handle.resident_snapshot_with_clock().is_some()
                }))
            && self.warm_bytes() <= warm::CHAT_BYTES
    }

    /// The heap this chat holds while warm: its transcript, and what was
    /// prepared from it, with parsed documents estimated from their size
    /// (see [`warm::NODE_BYTES`]). Constant work per item.
    pub(in crate::app) fn warm_bytes(&self) -> usize {
        self.snapshot.transcript_bytes()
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

    /// Release a warm hidden chat's disposable presentation. A frozen source
    /// keeps its one projected window after cooling; its actor cannot reload it.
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
            self.history.release_if_idle();
            tracing::trace!(target: "cagents::memory", process_id = std::process::id(), owner = "chat_runtime", chat_id = %self.session.id,
                resident_bytes = self.snapshot.transcript_bytes(), cache_entries = 0usize,
                exposed_presentation_bytes = 0usize);
            return;
        }
        if told
            && self.handle().is_some_and(|handle| {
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
        } else if self.handle().is_some()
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
        Arc::make_mut(&mut self.snapshot).evict_transcript();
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
        // The frozen snapshot is already the visible logical projection.
        // Raw parts, complete-read budgets and their subscriptions no longer
        // belong to an actor Resume can retire before its reply arrives.
        self.logical_prose.release();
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
            if self.visible.load(Ordering::Relaxed) {
                let snapshot = self.snapshot.clone();
                self.prepare_transcript_cache(&snapshot);
            }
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
    /// A warm hidden chat keeps its body without reading further: what it
    /// missed arrives as one change, or nothing, when it is shown again.
    pub(in crate::app) fn present(&self) -> Result<(), String> {
        let frozen = self.retains_source_body();
        let retain_body = !frozen && self.presents();
        let interested = !frozen
            && (self.visible.load(Ordering::Relaxed)
                || self.queued.is_some()
                || !self.followups.is_empty());
        match self.handle() {
            Some(handle) if frozen || handle.is_connected() => {
                let result = if frozen {
                    handle.hand_off_source_body()
                } else {
                    // The daemon's courier waits while the person has
                    // follow-ups lined up here, so they go before its messages.
                    handle
                        .set_holds_followups(!self.followups.is_empty())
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
    pub(in crate::app) fn show(&mut self, visible: bool) {
        if let Err(error) = self.set_visible(visible) {
            self.error = Some(error);
        }
        if visible {
            self.refresh();
        }
    }

    /// The named control that should receive the keyboard for this card.
    pub(in crate::app) fn focus_control(&self) -> &'static str {
        if self.model_picker.is_some() {
            SearchPicker::Model.search_control()
        } else if self.account_picker && self.account_query.is_some() {
            SearchPicker::Account.search_control()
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
            || self.composer_actions
            || self.branch_picker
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
        } else {
            return None;
        };
        Some(
            self.picker_opener
                .clone()
                .unwrap_or_else(|| card_control_id(self.target.card, control)),
        )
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
    /// provider ended before loading the requested conversation. Its recipe
    /// must independently support a fresh start; retirement is checked later.
    pub(in crate::app) fn offers_fresh_conversation(&self) -> bool {
        let source = self.return_session();
        source.launch.session_id.is_some()
            && self.start_blocked.map_or(
                self.snapshot.exited && self.snapshot.session_id != source.launch.session_id,
                blocked_recovery::Reopen::offers_fresh,
            )
            && source.fresh_start().is_some()
    }
    /// Whether this card can ask its daemon to resume the stopped actor.
    /// Retained Claude communicates exit through its attachment. A failed
    /// account or terminal handoff confirms the stop in its refusal.
    pub(in crate::app) fn resumes_in_place(&self) -> bool {
        self.session.proof.is_some()
            && !self.has_connected_saved_history(&self.snapshot)
            && (self.terminal_handoff_stopped
                || self.resume_failed
                || (self.connected()
                    && self.snapshot.exited
                    && (self.snapshot.provider_parked
                        || matches!(
                            self.session.native_continuity,
                            chat::NativeContinuity::RetainedClaudeActor { .. }
                        ))))
    }
    /// Whether this runtime still has a daemon connection to its own actor.
    pub(in crate::app) fn connected(&self) -> bool {
        self.handle().is_some() && !self.disconnected
    }
    /// Whether a message of this window's has yet to reach the provider, so
    /// that ending the conversation now would lose it.
    pub(in crate::app) fn message_on_its_way(&self) -> bool {
        self.queued.is_some()
            || !self.followups.is_empty()
            || self.commands.unsent().next().is_some()
            || self.followups_sending()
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
    /// image receipts are stashed alongside it. An image with a malformed
    /// receipt and half-entered request answers still need this runtime.
    pub(in crate::app) fn transition_blocker(&self) -> Option<&'static str> {
        if self.choosing_attachments() {
            Some("Finish or cancel the file chooser before leaving the chat.")
        } else if self.attachment_inserts.count() != 0 {
            Some("Wait for the image attachment to finish before leaving the chat.")
        } else if !self.commands.is_idle() {
            Some("Wait for the pending chat command to finish before leaving the chat.")
        } else if self.queued.is_some() {
            Some(QUEUED_BLOCKER)
        } else if !self.followups.is_empty() {
            Some("Send or take back the queued follow-up before leaving the chat.")
        } else if self
            .attachments
            .iter()
            .chain(self.unsent_attachments())
            .any(|attachment| {
                attachment
                    .reference
                    .as_ref()
                    .is_some_and(|reference| reference.validate().is_err())
            })
        {
            Some("Send or remove the attached images before leaving the chat.")
        } else if self
            .answers
            .values()
            .any(|answers| answers.iter().any(|answer| !answer.is_empty()))
        {
            Some("Submit or clear the answer you started before leaving the chat.")
        } else {
            None
        }
    }
    /// Why this chat cannot give its conversation back to its terminal right
    /// now.
    ///
    /// A Codex thread keeps running across the handoff, with whatever command
    /// it was answering, so only a first message still waiting for its
    /// conversation holds it back; the terminal would never send it.
    pub(in crate::app) fn handoff_blocker(&self) -> Option<&'static str> {
        if self.session.launch.provider == Provider::Codex {
            if self.queued.is_some() {
                Some(QUEUED_BLOCKER)
            } else if !self.followups.is_empty() {
                Some("Send or take back the queued follow-up before leaving the chat.")
            } else {
                None
            }
        } else {
            self.transition_blocker()
        }
    }
    /// Why this chat cannot survive the process restarting.
    ///
    /// Composer text, attached files and managed image receipts are included
    /// in the workspace snapshot flushed before an update. An image whose
    /// receipt is malformed, answers and in-flight work still need a live UI.
    pub(in crate::app) fn restart_blocker(&self) -> Option<&'static str> {
        self.transition_blocker()
    }
}
