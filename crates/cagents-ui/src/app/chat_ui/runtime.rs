use super::*;

thread_local! {
    static CHAT_LABEL_REVISION: std::cell::Cell<u64> = const { std::cell::Cell::new(0) };
    static SETTLE_BURST: std::cell::Cell<Option<(Instant, Duration)>> =
        const { std::cell::Cell::new(None) };
}

mod lifecycle;
mod snapshot_install;
pub(super) use snapshot_install::GoingBack;

/// Whether taking in a publication passed over the transcript's prepared
/// messages ([`Runtime::prepare_transcript_cache`]).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(in crate::app) enum TranscriptPass {
    Made,
    /// It showed nothing new, or the chat is hidden and prepares nothing.
    Skipped,
}

/// The pictures shown of the messages in the queue docked on the composer, in
/// the order [`Runtime::queue_view`] lists them.
fn queue_pictures<'a>(
    snapshot: &'a Snapshot,
    commands: &'a commands::Commands,
    followups: &'a [Followup],
) -> impl Iterator<Item = &'a Attachment> {
    let outgoing = commands
        .unconfirmed()
        .iter()
        .map(|unconfirmed| &unconfirmed.outgoing)
        .chain(commands.accepted())
        .chain(commands.unsent())
        .filter(|outgoing| !outgoing.in_transcript())
        .map(|outgoing| &outgoing.prompt.attachments);
    snapshot
        .queued_messages
        .iter()
        .map(|queued| &queued.attachments)
        .chain(outgoing)
        .chain(followups.iter().map(|followup| &followup.attachments))
        .flat_map(|attachments| view::queue_row_pictures(attachments))
}

impl Runtime {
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
            self.page_completions(&token.query)
                .filter(|_| token.sigil == completion::COMMAND_SIGIL)
                .chain(completion::candidates(&self.snapshot, &token))
                .collect()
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
    /// history browsing.
    pub(in crate::app) fn apply_completion(&mut self, token: &completion::Token, insertion: &str) {
        let insertion = self.words_of(insertion);
        let before = self.composer.selection_span();
        let inline = self.inline_references();
        if let Some(change) = completion::apply(&mut self.composer, token, insertion) {
            self.mutate_attachment_draft(draft_input::Mutation::Text(&change));
            self.dictation_edited(&change);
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

    /// Settles the draft after a name was put in it: ends the completion and
    /// history walk it came from, and leaves the tray marking the image the
    /// caret is now on.
    pub(in crate::app) fn named_in_draft(&mut self) {
        self.completion = completion::State::default();
        self.revision = self.revision.wrapping_add(1);
        self.adopt_recalled_prompt();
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
                .any(|old| old.is_same_file(&attachment))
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
                self.adopt_recalled_prompt();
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
        self.aim_empty_draft();
        // Scrolling leaves the caret where it was.
        if !scrolled {
            self.follow_caret_reference();
        }
    }

    /// The numbers of the draft's images, which the caret and selection keep
    /// whole; `None` while it holds none.
    pub(in crate::app) fn live_references(&self) -> Option<HashSet<u64>> {
        if self.pictures_above {
            return None;
        }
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
        self.reference_counts = (!self.pictures_above
            && draft_images::tracked(&self.attachments, &self.detached_attachments))
        .then(|| draft_images::ReferenceCounts::read(&self.composer));
    }

    /// Stands the draft's images above its text, or back where the text
    /// names them.
    pub(in crate::app) fn show_pictures_above(&mut self, above: bool) {
        self.pictures_above = above;
        self.refresh_reference_counts();
        self.thumbnails.show_pictures(above);
        self.sync_thumbnails();
    }

    /// Names the images standing above the text in it, as every agent is
    /// sent them: on a line before the words, or after a command, which has
    /// to come first.
    pub(in crate::app) fn name_pictures(&mut self) {
        if !self.pictures_above {
            return;
        }
        let text = self.composer.words();
        let tokens: Vec<_> = self
            .attachments
            .iter()
            .filter_map(|image| image.reference.as_ref())
            .map(chat::ImageReference::token)
            .collect();
        let missing: Vec<_> = tokens
            .iter()
            .filter(|token| !text.contains(*token))
            .map(String::as_str)
            .collect();
        if missing.is_empty() {
            return;
        }
        let names = missing.join(" ");
        // How far the names the text starts with go: one that came later
        // follows them.
        let mut words = &text[..];
        while let Some(rest) = tokens
            .iter()
            .find_map(|token| words.trim_start_matches(' ').strip_prefix(token.as_str()))
        {
            words = rest;
        }
        let named = text.len() - words.len();
        let started = self.composer.selection_span();
        self.composer.perform(text_editor::Action::Move(
            text_editor::Motion::DocumentStart,
        ));
        let names = if text.trim_start().starts_with(completion::COMMAND_SIGIL) {
            self.composer
                .perform(text_editor::Action::Move(text_editor::Motion::DocumentEnd));
            format!(" {names}")
        } else if named != 0 {
            attachment_draft::move_to(
                &mut self.composer,
                text_editor::Cursor {
                    position: text_editor::Position {
                        line: 0,
                        column: named,
                    },
                    selection: None,
                },
            );
            format!(" {names}")
        } else if text.trim().is_empty() {
            names
        } else {
            format!("{names}\n")
        };
        let Some(change) = attachment_draft::edit(
            &mut self.composer,
            text_editor::Edit::Paste(Arc::new(names)),
        ) else {
            return;
        };
        self.mutate_attachment_draft(draft_input::Mutation::Text(&change));
        if let Some(mapped) = attachment_draft::mapped(started, &change) {
            attachment_draft::move_to(&mut self.composer, mapped);
        }
        self.composer_undo.record(
            change,
            crate::editor_history::EditKind::Other,
            started,
            self.composer.cursor(),
            std::time::Instant::now(),
        );
        self.revision = self.revision.wrapping_add(1);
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
        let (words, quotes) = self.composer.editing();
        let mut draft = draft_images::Draft {
            text: draft_images::Buffer(words),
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
            quotes,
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
        self.withdraw_dictated_send();
        if !edited {
            self.mutate_attachment_draft(draft_input::Mutation::Attachments);
        }
        self.attachment_inserts.keep_moved(&cleanup.cancelled);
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
        self.adopt_recalled_prompt();
        self.settle_restored_notice();
        self.aim_empty_draft();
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
            && self.composer.quotes().is_empty()
            && (0..self.composer.line_count()).all(|index| {
                self.composer
                    .with_line(index, |line| line.text.trim().is_empty())
                    == Some(true)
            })
        {
            self.restored_waiting = self
                .restored_waiting
                .take()
                .and_then(RestoredWaiting::without_draft);
        }
    }

    /// Takes every `[Image N]` of `token` out of the text as one undo step,
    /// which detaches its image. Answers whether the text held one.
    pub(in crate::app) fn remove_image_token(&mut self, token: &str) -> bool {
        let text = self.composer.words();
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
        self.adopt_recalled_prompt();
        true
    }

    /// Whether the draft is a command that carries no message, so that sending
    /// it would leave its quoted lines behind.
    pub(super) fn command_leaves_quotes(&self, mode: PromptMode) -> bool {
        if self.composer.quotes().is_empty() {
            return false;
        }
        let words = self.composer.words();
        match slash_invocation(&words, &self.snapshot) {
            Some(SlashInvocation::Permissions | SlashInvocation::PermissionsArguments) => true,
            Some(SlashInvocation::Compact) => mode == PromptMode::Send,
            Some(SlashInvocation::Command(_)) => false,
            None => resume_invocation(&words).is_some(),
        }
    }

    /// Adds or takes off quoted lines, as `change` does, as one undoable
    /// step. Answers whether it did, or they already were as it would have them.
    pub(super) fn change_quotes(
        &mut self,
        change: impl FnOnce(&mut quotes::Composer) -> bool,
    ) -> bool {
        let held = self.composer.quotes().len();
        let before = self.composer.quotes().into();
        if !change(&mut self.composer) {
            return false;
        }
        if self.composer.quotes().len() == held {
            return true;
        }
        self.composer_undo.record_effect(
            draft_images::Beside::Quotes {
                before,
                after: self.composer.quotes().into(),
            },
            self.composer.selection_span(),
            std::time::Instant::now(),
        );
        // Like any edit, it makes the message shown the draft.
        self.adopt_recalled_prompt();
        self.dismiss_suggestion();
        self.mutate_attachment_draft(draft_input::Mutation::Attachments);
        self.completion.restart(true);
        self.revision = self.revision.wrapping_add(1);
        self.settle_restored_notice();
        self.aim_empty_draft();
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
            .filter(|_| !self.pictures_above)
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
            self.adopt_recalled_prompt();
            self.forget_unused_reference_counts();
        }
        self.mutate_attachment_draft(draft_input::Mutation::Attachments);
        self.sync_thumbnails();
        self.revision = self.revision.wrapping_add(1);
        self.settle_restored_notice();
        self.aim_empty_draft();
        self.follow_caret_reference();
        true
    }

    /// The draft's attachments leave with the draft, when it is sent or held,
    /// and so does what the restored-messages notice said about it. What the
    /// notice says stayed out of the draft hasn't gone anywhere, so that stays.
    /// Their previews stay: the message they leave with shows them until
    /// the conversation has it, and the next sync lets them go.
    pub(in crate::app) fn take_attachments(&mut self) -> Vec<Attachment> {
        self.clear_composer_notes();
        self.restored_waiting = self
            .restored_waiting
            .take()
            .and_then(RestoredWaiting::without_draft);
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

    /// Previews the queue's pictures as messages join it, from this window
    /// or another. One that left goes with the next [`Self::sync_thumbnails`].
    pub(super) fn preview_queue(&mut self) {
        if queue_pictures(&self.snapshot, &self.commands, &self.followups)
            .any(|picture| !self.thumbnails.keeps(picture))
        {
            self.sync_thumbnails();
        }
    }

    /// Previews for the draft's images and for those of the reader's
    /// messages shown ahead of the conversation or waiting in the queue, the
    /// draft's first.
    pub(in crate::app) fn sync_thumbnails(&mut self) {
        if self
            .opening_attachment
            .as_ref()
            .is_some_and(|opening| !self.attachments.contains(&opening.attachment))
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
        // The last of these are kept where there are too many, so the queue
        // is listed with the message that goes next at its end.
        let mut attachments: Vec<&Attachment> =
            queue_pictures(&self.snapshot, &self.commands, &self.followups).collect();
        attachments.reverse();
        attachments.extend(shown.chain(&self.attachments));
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
                "At the start of the composer, press Up to recall the message that wasn't sent."
                    .into(),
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
        let returns = !text.is_empty() || !attachments.is_empty();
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
        pending_admission::move_caret_to(&mut composer, text.len());
        if keep_selection && !draft_empty {
            let unsent = self.unsent_composer();
            let flat = unsent.flat();
            pending_admission::keep_selection_after_insert(
                flat.as_ref().unwrap_or(unsent),
                &mut composer,
                0,
            );
        }
        let mut composer = quotes::Composer::from(composer);
        composer.gather();
        self.insert_in_draft(composer, 0, attachment_draft::Side::After);
        // The draft a walk through sent messages set aside is in `combined`,
        // and its attachments rather than the recalled message's follow it.
        let shown = self.replace_attachments(attachments);
        let later = self.history.take_draft_attachments().unwrap_or(shown);
        self.merge_attachments(later);
        if returns {
            self.draft_plan = None;
        }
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
            && self
                .followups
                .iter()
                .all(|followup| self.shown_as_sent(followup))
            && self.waiting_work.rows().is_empty()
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
    pub(super) fn restore_exited_queue(&mut self, returned: &mut ReturnedQueueMessages) -> bool {
        let snapshot = self.latest_snapshot();
        if self.complete_exit_queue
            || !snapshot.exited
            || snapshot.queued_messages.is_empty()
            || self.session.closes_without_hosted_actor()
        {
            return false;
        }

        let mut session = self.session.clone();
        if session.launch.session_id.is_none() {
            session.launch.session_id = snapshot.session_id.clone();
        }
        self.restore_confirmed_queue(
            &snapshot,
            &[QueueForDraft::of(&session, &snapshot.queued_messages)],
            RecoveredDelivery::for_provider_exit(self.session.launch.provider),
            returned,
        )
    }

    /// Reconcile the exact exit queue against the draft and transcript, then
    /// keep its IDs with the draft so replay after restart is idempotent.
    pub(super) fn restore_confirmed_queue(
        &mut self,
        snapshot: &Snapshot,
        queues: &[QueueForDraft<'_>],
        delivery: RecoveredDelivery,
        returned: &mut ReturnedQueueMessages,
    ) -> bool {
        if queues.iter().all(|queue| queue.messages.is_empty()) {
            return false;
        }
        let source = self.session.id;
        let mut receipt_changed = false;
        if self
            .restored_queue
            .as_ref()
            .is_some_and(|receipt| receipt.source != source)
        {
            self.restored_queue = None;
        }
        let restored = RestoredWaiting::collect_queues(
            queues,
            delivery,
            Some((self.target.card, returned)),
            |message| {
                // The conversation also shows a message that may not have gone,
                // which it can't keep: the draft can.
                let doubted = chat::may_not_have_gone_id(&message.id);
                let wanted = !self.queue_taken_back(&message.id)
                    && (!queue_message_in_history(snapshot, message)
                        || snapshot.items.iter().any(|item| item.id == doubted));
                if message.editable {
                    let receipt = self.restored_queue.get_or_insert_with(|| RestoredQueue {
                        source,
                        ids: Vec::new(),
                    });
                    receipt_changed |= receipt.remember(&message.id);
                }
                wanted
            },
        );
        if let Some((text, attachments, notice)) = restored {
            self.insert_recovered_queue(&text, attachments);
            self.restored_waiting = Some(notice.including(self.restored_waiting.take()));
            true
        } else {
            receipt_changed
        }
    }

    /// Puts away what the composer says of a stopped chat's queue. A message
    /// saved only in part is in no receipt until then, so that it is told of.
    pub(super) fn dismiss_restored_waiting(&mut self) {
        let Some(notice) = self.restored_waiting.take() else {
            return;
        };
        let source = self.session.id;
        for message in &notice.cut {
            let receipt = self.restored_queue.get_or_insert_with(|| RestoredQueue {
                source,
                ids: Vec::new(),
            });
            if receipt.source == source {
                receipt.remember(&message.id);
            }
        }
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
            let (offset, file_offset, side) = match self.queue_draft_position {
                QueueDraftPosition::AfterRecovered {
                    revision,
                    bytes,
                    files,
                } if revision == self.revision
                    && draft.is_char_boundary(bytes)
                    && files <= existing.len() =>
                {
                    (bytes, files, attachment_draft::Side::After)
                }
                // An edit can replace the old prefix. Preserve the complete
                // draft and put the new receipt after whatever remains.
                _ => (draft.len(), existing.len(), attachment_draft::Side::Before),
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
            let mut composer = text_editor::Content::with_text(&draft);
            pending_admission::move_caret_to(&mut composer, end);
            let unsent = self.unsent_composer();
            let flat = unsent.flat();
            pending_admission::keep_selection_after_insert(
                flat.as_ref().unwrap_or(unsent),
                &mut composer,
                offset,
            );
            let mut composer = quotes::Composer::from(composer);
            if composer.gather() {
                // What comes next goes after all of it.
                end = composer.text().len();
            }
            self.insert_in_draft(composer, offset, side);
            self.end_history_walk();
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
    pub(super) fn restore_waiting(
        &mut self,
        messages: Vec<chat::QueuedMessage>,
        returned: &mut ReturnedQueueMessages,
    ) {
        let mut source = self.session.clone();
        if source.launch.session_id.is_none() {
            source.launch.session_id = self.snapshot.session_id.clone();
        }
        if let Some((text, attachments, notice)) = RestoredWaiting::collect_queues(
            &[QueueForDraft::of(&source, &messages)],
            RecoveredDelivery::Uncertain,
            Some((self.target.card, returned)),
            |_| true,
        ) {
            if !text.is_empty() || !attachments.is_empty() {
                self.prepend_to_draft_with_selection(&text, attachments, true);
            }
            self.restored_waiting = Some(notice.including(self.restored_waiting.take()));
        }
    }

    /// Notes a turn that ended with `snapshot` because it was stopped
    /// somewhere else: another window, a phone or the command line. What
    /// this window was holding for the next turn then waits for the reader.
    /// A Stop made here has already brought that back to the composer, so
    /// whatever is held after it was written since, and goes.
    ///
    /// An update stops turns of its own accord, and what waits for it goes
    /// once it is done.
    pub(super) fn observe_stopped_followups(&mut self, snapshot: &Snapshot) {
        let waited = self.followups_stopped;
        if self.followups.is_empty() {
            self.followups_stopped = false;
        } else if !snapshot.busy
            && (snapshot.unknown_turn_stopped_by_reader
                || chat::turn_outcome::TurnOutcome::of(snapshot)
                    == chat::turn_outcome::TurnOutcome::Stopped)
            && !self.followups_go_after(snapshot)
            && !self.update_holds
        {
            if let Some(next) = &mut self.next_account
                && next.yield_hold_to_stop(snapshot.turn_generation)
            {
                self.drop_waiting_message_note();
            }
            self.followups_stopped = true;
        }
        if self.followups_stopped != waited {
            // The daemon waits only for what goes by itself.
            let _ = self.present();
        }
    }

    /// Whether what this window holds goes once `snapshot`'s turn has ended,
    /// even if it was stopped: it was written since the stop, or it takes up
    /// work that was cut short.
    pub(super) fn followups_go_after(&self, snapshot: &Snapshot) -> bool {
        self.followups_go == Some(snapshot.turn_generation)
            || self
                .followups
                .iter()
                .any(|followup| followup.held_for_update || followup.resumes_work)
    }

    /// Moves what is written in the composer to the end of what this window
    /// holds, to go after the running turn or, `until_connected`, once the
    /// chat's agent has connected.
    pub(super) fn queue_written(&mut self, until_connected: bool) {
        let id = self.next_written;
        self.next_written += 1;
        let text = self.composer.text().trim_end().to_owned();
        let attachments = self.take_attachments();
        self.finish_history_walk_after_send(&attachments);
        let anchor = self.held_prompt_anchor();
        let mut followup = Followup::new(id, text, attachments, anchor);
        followup.until_connected = until_connected;
        followup.sent = until_connected
            .then(|| prompt::LocalPrompt::new(followup.text.clone(), followup.attachments.clone()));
        // A fresh send on the way to another client's replacement must
        // not carry messages held for the previous provider. Keep them in
        // the box once the newly sent text leaves it. Doubtful deliveries
        // already wait separately for the reader.
        if until_connected && self.lost_attachment() && self.followups_stopped {
            let earlier: Vec<_> = self
                .followups
                .extract_if(.., |held| {
                    held.restored != Some(update_held::Restored::Doubtful)
                })
                .collect();
            if !earlier.is_empty() {
                let (text, attachments) = combine_followups(earlier.iter());
                self.take_back(&text, attachments, PromptMode::Queue);
            }
        }
        self.followups.push(followup);
        // Written since any stop, it goes, and what waited for the reader
        // goes with it.
        if self.snapshot.busy && !self.snapshot.stopping() {
            self.followups_stopped = false;
        } else {
            self.release_followups(self.snapshot.turn_generation);
        }
        self.error = None;
        self.note_written();
        self.prepare_local_prompt();
        let _ = self.present();
    }

    /// Whether what is written goes as words of the reader's whenever the
    /// agent is there. Only the agent knows its commands, and it reads one
    /// only where a message begins, so that goes from the box, to be read as
    /// one then. So does one for the turn the chat was lost in, if that still
    /// runs.
    pub(super) fn sends_words(&self, mode: PromptMode) -> bool {
        !draft_start::may_be_command(&self.composer.text())
            && !(mode == PromptMode::Steer && self.turn_under_way())
    }

    /// Whether the transcript shows `followup` as sent, rather than the queue
    /// as waiting: only the agent's start stands between it and the agent.
    pub(super) fn shown_as_sent(&self, followup: &Followup) -> bool {
        followup.sent.is_some()
            && followup.restored.is_none()
            && !self.snapshot.busy
            && !self.followups_stopped
            && !self.update_holds
            && !self.resume_failed
            && !self.goes_on_after_limit()
            && self.followups_wait_for_access(&self.snapshot).is_none()
    }

    /// What the transcript shows of [`Self::shown_as_sent`], in order.
    pub(super) fn sent_ahead(&self) -> impl Iterator<Item = (u64, &prompt::LocalPrompt)> {
        self.followups
            .iter()
            .filter(|followup| self.shown_as_sent(followup))
            .filter_map(|followup| Some((followup.id, followup.sent.as_ref()?)))
    }

    /// Lets what this window holds go once `turn` has ended, however it does.
    pub(super) fn release_followups(&mut self, turn: u64) {
        self.followups_stopped = false;
        self.followups_go = Some(turn);
    }

    /// Whether anything this window holds waits for the reader, no turn
    /// running that could carry it.
    pub(super) fn followups_wait_for_reader(&self) -> bool {
        !self.snapshot.busy
            && self.followups.iter().any(|followup| {
                self.followups_stopped || followup.restored == Some(update_held::Restored::Doubtful)
            })
    }

    /// The reader sends all this window holds, also what the conversation
    /// may already have.
    pub(super) fn send_followups(&mut self) {
        for followup in &mut self.followups {
            if followup.restored == Some(update_held::Restored::Doubtful) {
                followup.restored = Some(update_held::Restored::Checked);
            }
        }
        self.release_followups(self.snapshot.turn_generation);
        let _ = self.present();
    }

    /// What this window holds that goes without the reader sending it: all
    /// but what the conversation may already have.
    pub(super) fn going_followups(&self) -> impl Iterator<Item = &Followup> {
        self.followups
            .iter()
            .filter(|followup| followup.restored != Some(update_held::Restored::Doubtful))
    }

    /// Those of [`Self::going_followups`] that go next, as one prompt: a
    /// command by itself, or else all before the next command.
    pub(super) fn next_followups(&self, snapshot: &Snapshot) -> Vec<&Followup> {
        let mut going = self.going_followups();
        let Some(first) = going.next() else {
            return Vec::new();
        };
        let mut next = vec![first];
        if !is_command(&first.text, snapshot) {
            next.extend(going.take_while(|followup| !is_command(&followup.text, snapshot)));
        }
        next
    }

    /// Whether a command is among several messages held here, which the
    /// composer would make one message of.
    pub(super) fn holds_command_among_others(&self) -> bool {
        self.followups.len() > 1
            && self
                .followups
                .iter()
                .any(|followup| is_command(&followup.text, &self.snapshot))
    }

    /// Whether what this window holds waits for its account to have usage
    /// again, or for the conversation to move to one that has. The turn these
    /// messages follow would only fail them there.
    ///
    /// The turn's own report counts until the daemon has judged it, which
    /// takes a moment: the conversation goes idle first.
    pub(super) fn followups_wait_for_usage(&self, snapshot: &Snapshot) -> bool {
        /// How long the daemon is given to judge a turn that just ended.
        const JUDGING_MS: u64 = 5_000;
        if snapshot.busy || self.going_followups().next().is_none() {
            return false;
        }
        if self.usage_limit.is_some() {
            return self.reported_account_limit();
        }
        let now = self.source_now_ms().unwrap_or_default();
        snapshot
            .finished_at
            .is_some_and(|at| now.saturating_sub(at) < JUDGING_MS)
            && snapshot
                .error
                .as_deref()
                .and_then(|error| {
                    crate::chat::failure::Failure::parse(self.session.launch.provider, error)
                })
                .is_some_and(|failure| {
                    failure.kind == crate::chat::failure::FailureKind::AccountLimit
                        && crate::chat::failure::account_wide_limit(&failure.summary)
                })
    }

    /// Whether `error` refuses this conversation for lack of sign-in or usage
    /// allowance, so follow-ups held here wait until access returns or the
    /// reader sends them.
    pub(in crate::app::chat_ui) fn access_failure_kind(
        provider: Provider,
        error: &str,
    ) -> Option<chat::failure::FailureKind> {
        if chat::requires_sign_in(provider, error) {
            return Some(chat::failure::FailureKind::Authentication);
        }
        match chat::failure::Failure::parse(provider, error).map(|failure| failure.kind) {
            Some(
                kind @ (chat::failure::FailureKind::Authentication
                | chat::failure::FailureKind::NoAllowance),
            ) => Some(kind),
            _ => None,
        }
    }

    /// Clears any earlier follow-up release when `snapshot` brings a fresh
    /// sign-in or no-allowance error, so it cannot auto-fire into the refusal.
    pub(in crate::app::chat_ui) fn observe_access_failure(&mut self, snapshot: &Snapshot) {
        if snapshot.error != self.snapshot.error
            && snapshot.error.as_deref().is_some_and(|error| {
                Self::access_failure_kind(self.session.launch.provider, error).is_some()
            })
        {
            self.followups_go = None;
        }
    }

    /// Whether what this window holds waits because the conversation's login
    /// needs sign-in or has no usage allowance. The turn these messages follow
    /// would only fail them again until sign-in returns or the reader chooses
    /// Send now.
    pub(in crate::app::chat_ui) fn followups_wait_for_access(
        &self,
        snapshot: &Snapshot,
    ) -> Option<chat::failure::FailureKind> {
        if snapshot.busy
            || self.going_followups().next().is_none()
            || self.followups_go == Some(snapshot.turn_generation)
        {
            return None;
        }
        let provider = self.session.launch.provider;
        snapshot
            .error
            .as_deref()
            .into_iter()
            .chain(self.error.as_deref())
            .find_map(|error| Self::access_failure_kind(provider, error))
    }

    /// Whether this conversation's provider can recover `kind` on its own
    /// (live sign-in recovery or usage / account-switch resume), so the queue
    /// can promise automatic resumption rather than waiting for the reader.
    pub(in crate::app::chat_ui) fn access_wait_recovers_automatically(
        &self,
        kind: chat::failure::FailureKind,
    ) -> bool {
        match kind {
            chat::failure::FailureKind::Authentication => matches!(
                self.session.launch.provider,
                Provider::Claude | Provider::Codex | Provider::Antigravity
            ),
            chat::failure::FailureKind::NoAllowance => matches!(
                self.session.launch.provider,
                Provider::Claude | Provider::Codex
            ),
            _ => false,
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

    /// Whether messages here wait for the chat's agent to connect.
    pub(super) fn holds_until_connected(&self) -> bool {
        self.followups
            .iter()
            .any(|followup| followup.until_connected)
    }

    /// The agent has connected: what waited for that goes now, or after the
    /// turn it is already in, whatever became of the turns before.
    pub(super) fn followups_connected(&mut self) {
        let mut waited = false;
        for followup in &mut self.followups {
            waited |= std::mem::take(&mut followup.until_connected);
        }
        if waited {
            self.release_followups(self.latest_snapshot().turn_generation);
            let _ = self.present();
        }
    }

    /// The agent didn't connect: what waited for that is the reader's again,
    /// in the composer. Whether there was any.
    pub(super) fn return_unconnected_followups(&mut self) -> bool {
        let (back, stay): (Vec<_>, Vec<_>) = std::mem::take(&mut self.followups)
            .into_iter()
            .partition(|followup| followup.until_connected);
        self.followups = stay;
        if back.is_empty() {
            return false;
        }
        let (text, attachments) = combine_followups(back.iter());
        self.take_back(&text, attachments, PromptMode::Send);
        let _ = self.present();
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
    /// One already with the agent cannot be withdrawn, and one another agent
    /// or cagents sent is not the person's to send.
    pub(in crate::app) fn provider_take_back(&self, message: &chat::QueuedMessage) -> bool {
        message.delivery != chat::QueueDelivery::WithAgent
            && !self.provider_stopped()
            && self.snapshot.capabilities.queue_remove
            && message.editable
            && !self.taken_back.contains(&message.id)
            && !self.is_recalling(&message.id)
            && !message.sent_by_others()
    }

    /// The messages asked back or removed whose answer is still to come.
    pub(super) fn awaited_recalls(&self) -> impl Iterator<Item = &Recall> {
        self.recalling.iter().filter(|recall| !recall.doubtful)
    }

    pub(super) fn awaits_recall(&self) -> bool {
        self.awaited_recalls().next().is_some()
    }

    /// Whether the text of a message asked back may still be about to return,
    /// which only this window can take.
    pub(super) fn text_returning(&self) -> bool {
        self.recalling
            .iter()
            .any(|recall| recall.returns && recall.asked.elapsed() < RECALL_WAIT)
    }

    pub(in crate::app) fn is_recalling(&self, id: &str) -> bool {
        self.awaited_recalls().any(|recall| recall.message.id == id)
    }

    /// Answers a request to let go of the queued message `id` that failed
    /// with `error`. What the provider has said of the message by now goes
    /// first, as this answer can overtake it. A refusal leaves the message
    /// waiting. A lost answer or connection says nothing of it, nor does a
    /// refusal after one: the provider may have let go of it all the same,
    /// and its text exists nowhere else then.
    pub(super) fn recall_failed(&mut self, id: &str, error: &str) {
        self.settle_recalls(&self.latest_snapshot());
        let Some(index) = self
            .recalling
            .iter()
            .position(|recall| recall.message.id == id)
        else {
            return;
        };
        let label = self.session.launch.provider.label();
        let connected = self.handle().is_some_and(|handle| handle.is_connected());
        let recall = &mut self.recalling[index];
        let note = if !connected || recall.again || chat::failure::unacknowledged(error) {
            recall.doubtful = true;
            recall.unanswered(label)
        } else {
            // One no longer listed was settled above.
            self.recalling
                .remove(index)
                .refused(label, true, Some(error))
        };
        self.note_waiting_message(note);
        self.end_answered_batch();
        let _ = self.present();
    }

    /// The connection that was to answer for these is gone. One to the same
    /// daemon can still say what became of them. `asks_again` says whether
    /// those still among the commands are asked for over it.
    pub(super) fn doubt_recalls(&mut self, asks_again: bool) {
        for recall in &mut self.recalling {
            let asked = Some(recall.message.id.as_str());
            recall.doubtful |= !(asks_again
                && self
                    .commands
                    .iter()
                    .any(|pending| pending.recall.as_deref() == asked));
        }
    }

    /// The messages asked back whose text has not returned, in the order they
    /// waited. What the provider last said comes first: an answer, or that it
    /// ended with its queue, returns the text to the draft here.
    pub(super) fn unanswered_take_backs(
        &mut self,
        returned: &mut ReturnedQueueMessages,
    ) -> Vec<chat::QueuedMessage> {
        let last = self.latest_snapshot();
        self.settle_recalls(&last);
        self.restore_exited_queue(returned);
        let mut unanswered: Vec<_> = self
            .recalling
            .iter()
            .filter(|recall| recall.returns && !self.queue_taken_back(&recall.message.id))
            .map(|recall| recall.message.clone())
            .collect();
        unanswered.sort_by_key(|message| {
            last.queued_messages
                .iter()
                .position(|queued| queued.id == message.id)
        });
        unanswered
    }

    /// Nothing more will be said of these: the queue they wait in ended, and
    /// `last` is all its provider said of them.
    pub(super) fn end_recalls(&mut self, last: &Snapshot) {
        self.settle_recalls(last);
        if !self.recalling.is_empty() {
            self.recalling.clear();
            self.recall_batch = None;
            self.drop_waiting_message_note();
        }
    }

    /// Settles each message asked back or removed against what the provider
    /// now says. One the provider keeps is said at the composer, where it
    /// was asked for: the conversation itself did nothing wrong.
    pub(in crate::app) fn settle_recalls(&mut self, snapshot: &Snapshot) {
        if self.recalling.is_empty() {
            return;
        }
        let label = self.session.launch.provider.label();
        let mut kept = None;
        for recall in std::mem::take(&mut self.recalling) {
            let id = &recall.message.id;
            // Asked for again after a lost answer, a message can be answered
            // twice: let go of, and then no longer there to let go of.
            let answer = snapshot
                .queue_removals
                .iter()
                .filter(|removal| &removal.id == id)
                .skip(recall.answered)
                .max_by_key(|removal| removal.removed);
            let listed = snapshot
                .queued_messages
                .iter()
                .any(|queued| &queued.id == id);
            // What was said of not knowing gives way to knowing.
            if recall.doubtful && (answer.is_some() || !listed) {
                self.drop_waiting_message_note();
            }
            match answer {
                Some(removal) if removal.removed && !recall.returns => {}
                Some(removal) if removal.removed && recall.moves.is_some() => {
                    self.queue_from_provider(recall);
                }
                Some(removal) if removal.removed => {
                    let queued = match recall.message.delivery {
                        chat::QueueDelivery::NextStep | chat::QueueDelivery::WithAgent => {
                            PromptMode::Steer
                        }
                        chat::QueueDelivery::NextTurn => PromptMode::Queue,
                    };
                    // Without the lines a message of theirs sent from a shell
                    // is framed in.
                    let text = recall
                        .message
                        .persons_text()
                        .map_or_else(|| recall.message.text.clone(), Cow::into_owned);
                    match recall.batch {
                        Some(member) => {
                            self.return_to_batch(member, &text, recall.message.attachments, queued)
                        }
                        None => self.take_back(&text, recall.message.attachments, queued),
                    }
                    self.taken_back.push(recall.message.id);
                }
                // The same answer withdrew the offer to remove any.
                Some(_) if listed && !snapshot.capabilities.queue_remove => {
                    kept = Some(recall.unsupported(label));
                }
                Some(_) => kept = Some(recall.refused(label, listed, None)),
                None if listed => self.recalling.push(recall),
                // Gone without an answer: the agent started on it, unless
                // it was only being removed, which is then done.
                None if !recall.returns => {}
                None => kept = Some(recall.refused(label, false, None)),
            }
        }
        if let Some(kept) = kept {
            self.note_waiting_message(kept);
        }
        self.end_answered_batch();
        // Out of sight, the chat was followed for these.
        if !self.awaits_recall() {
            let _ = self.present();
        }
    }

    /// Once every message of a batch has been answered, where the rest would
    /// go no longer matters.
    pub(super) fn end_answered_batch(&mut self) {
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
        self.awaits_recall()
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
        if self.awaited_recalls().any(|recall| recall.returns) {
            "Those messages are already on their way back to the composer.".into()
        } else if self.awaits_recall() {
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
        } else if !waiting.is_empty() && waiting.iter().all(|message| message.sent_by_others()) {
            "Those messages are marked as sent by another agent or cagents, so they can't be taken back; you can still remove them."
                .into()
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
        let mut composer = text_editor::Content::with_text(&draft);
        pending_admission::move_caret_to(&mut composer, caret);
        self.insert_in_draft(composer, bytes, attachment_draft::Side::After);
        self.end_history_walk();
        self.replace_attachments(files);
        // The text and images both changed: what `[Image N]` names is read
        // again from both, so deleting one's reference lets the image go.
        self.refresh_reference_counts();
        self.resend = batch.resend.map(|(_, mode)| mode);
        self.draft_plan = None;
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

    /// What the reader had said last, where the draft a window saves now holds
    /// a message its conversation may have: a first message on its way, or
    /// one already put back here as such. [`Self::pending_draft_delivery`]
    /// tells of one that repeats an earlier message.
    pub(super) fn draft_in_doubt(&self) -> Option<SentAfter> {
        let latest = if self.queued.is_some() && self.commands.first_prompt_going() {
            matches!(
                self.commands.sending_draft(true),
                Some((_, SentAfter::Different))
            )
        } else if self.draft_may_have_arrived() {
            self.history.set_aside().is_empty()
                && matches!(&self.draft_echo, Some((_, DraftEcho::Latest)))
                && self.begins_with_maybe_sent()
        } else if self.set_aside_may_have_arrived() {
            false
        } else {
            return None;
        };
        Some(if latest {
            SentAfter::Different
        } else {
            SentAfter::Unseen
        })
    }

    pub(in crate::app) fn pending_draft_delivery(
        &self,
        text: &str,
        attachments: &[Attachment],
    ) -> Option<&ChatDraftDelivery> {
        let (revision, DraftEcho::Repeat(delivery)) = self.draft_echo.as_ref()? else {
            return None;
        };
        ((*revision == self.revision || self.draft_may_have_arrived())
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
    /// and stays. An edit ends the check, except while the draft still holds
    /// a message that may have arrived.
    pub(in crate::app) fn settle_draft_echo(&mut self) {
        let Some((revision, mut echo)) = self.draft_echo.take() else {
            return;
        };
        let in_doubt = !matches!(echo, DraftEcho::First) && self.draft_may_have_arrived();
        if revision != self.revision && !in_doubt {
            // The original composer has changed.
            return;
        }
        if self.history.draft().is_some()
            || !self.attachments.is_empty()
            || self.attachment_inserts.has_jobs()
        {
            // Not that message as the composer stands, though it may be again.
            self.draft_echo = in_doubt.then_some((revision, echo));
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
                self.draft_echo = in_doubt.then_some((revision, echo));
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
            self.end_may_have_arrived();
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
    /// their way the provider has not taken yet, the held follow-ups and the
    /// drafts set aside, each part on its own line, every attachment once.
    pub(super) fn unsent_with_held(&self, queued: Option<&Queued>) -> (String, Vec<Attachment>) {
        self.unsent_with(queued, commands::Leaving::Chat, |_| true)
    }

    /// [`Self::unsent_with_held`] as `leaving` saves it, with only the held
    /// follow-ups `kept`.
    pub(super) fn unsent_with(
        &self,
        queued: Option<&Queued>,
        leaving: commands::Leaving,
        kept: impl Fn(&Followup) -> bool,
    ) -> (String, Vec<Attachment>) {
        let kept = |followup: &Followup| {
            kept(followup)
                && !self
                    .commands
                    .followup_left_unconfirmed(followup.id, leaving)
        };
        let followups =
            self.followups.iter().any(kept).then(|| {
                combine_followups(self.followups.iter().filter(|followup| kept(followup)))
            });
        let held = queued
            .map(|queued| &queued.prompt)
            .into_iter()
            .chain(
                self.commands
                    .unsent_to_save(leaving)
                    .map(|outgoing| &outgoing.prompt),
            )
            .map(|prompt| (prompt.text(), prompt.attachments.as_slice()))
            .chain(
                followups
                    .iter()
                    .map(|(text, attachments)| (text.as_str(), attachments.as_slice())),
            )
            .chain(self.history.set_aside().iter().map(|draft| {
                (
                    draft.prompt.text.as_str(),
                    draft.prompt.attachments.as_slice(),
                )
            }));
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
        // A side question given back is saved as the draft where there is no
        // other. OMP's refused prompts are saved apart.
        if text.trim().is_empty()
            && attachments.is_empty()
            && self.session.launch.provider != Provider::Omp
            && let Some(question) = self.history.last_recoverable()
        {
            text.clone_from(&question.text);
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
        // What is still loading into the empty draft follows it.
        self.insert_in_draft(
            text_editor::Content::with_text(&expected.text),
            0,
            attachment_draft::Side::After,
        );
        self.end_history_walk();
        true
    }

    /// Callback targets are lifetime fences. Moving a retained runtime must
    /// retire old insert ownership before those callbacks become unreachable.
    pub(in crate::app) fn retarget(&mut self, target: Target) {
        if self.target != target {
            self.lose_edit();
            self.opening_attachment = None;
            self.reopening_queue_source = None;
            self.deferred_hold = false;
            self.own_message = None;
            // The steps toward it are addressed to the old target.
            self.drop_kept_place();
            // A look back scheduled for restored prompts is addressed to
            // the old target, and would not find this runtime.
            self.restored_wait = None;
            self.commands.retarget();
            self.find_navigation.retarget();
            self.end_colour_waits();
            self.selection_document.get_mut().retarget();
            self.file_suggestions.clear();
            self.keep_reopened_attachments();
            // The draft stays as it is, and so does a Send waiting for the
            // last dictated words, unless something it was to carry goes.
            self.follow_draft_change(draft_input::Mutation::Replace(target.into()));
            if self.draft_permission.pending.is_some() {
                // A failed first send can restore this recipe under the new
                // target. The old target's worker cannot answer it.
                self.draft_permission = DraftPermissionPreview::default();
            }
            // The same goes for the model its settings name.
            self.configured_model.retarget();
            self.limit_wait.retarget();
            self.target = target;
        }
    }

    /// Puts a whole new draft in the composer. Whatever the completion list
    /// was doing belonged to the old one.
    pub(in crate::app) fn replace_draft(&mut self, composer: impl Into<quotes::Composer>) {
        self.mutate_attachment_draft(draft_input::Mutation::Replace(self.target.into()));
        self.set_draft(composer.into());
    }

    /// Puts `composer` in place: the unsent draft with text from elsewhere,
    /// such as a message that waited, put in at byte `at`. What is still
    /// loading into the draft keeps its place there, on that `side` of the
    /// text where it was at `at` itself.
    pub(super) fn insert_in_draft(
        &mut self,
        composer: impl Into<quotes::Composer>,
        at: usize,
        side: attachment_draft::Side,
    ) {
        let composer = composer.into();
        if self.history.is_browsing() {
            // The composer shows a sent prompt, not the draft.
            self.replace_draft(composer);
            return;
        }
        let change = self.composer.inserted_change(&composer, at);
        // Quoted lines or files alone leave the words as they were, but a
        // Send that waits was not for them either.
        self.mutate_attachment_draft(match &change {
            Some(change) => draft_input::Mutation::Inserted(change, side),
            None => draft_input::Mutation::Attachments,
        });
        self.set_draft(composer);
    }

    /// Adds `text` after what the composer shows, with `apart` between them.
    /// What is still loading keeps its place.
    pub(super) fn append_to_draft(&mut self, text: &str, apart: &str) {
        // A recalled message is the draft from here on, so what loads into
        // it stays too.
        self.adopt_recalled_prompt();
        let written = self.composer.text();
        let apart = if written.trim().is_empty() { "" } else { apart };
        self.insert_in_draft(
            text_editor::Content::with_text(&format!("{written}{apart}{text}")),
            written.len(),
            attachment_draft::Side::Before,
        );
    }

    fn set_draft(&mut self, composer: quotes::Composer) {
        self.opening_attachment = None;
        self.composer = composer;
        // Its history and the images it set aside describe the old text.
        self.composer_undo.clear();
        self.detached_attachments.clear();
        self.refresh_reference_counts();
        self.caret_reference = None;
        self.completion = completion::State::default();
        self.revision = self.revision.wrapping_add(1);
        self.resend = None;
        // Nobody wrote it here about the plan that waits, if one does.
        self.draft_plan = None;
        self.aim_empty_draft();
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
        Self::bump_global_label_revision();
        let mut runtime = Self {
            preparation: preparation::State::default(),
            draft_permission: DraftPermissionPreview::default(),
            configured_model: ConfiguredModel::default(),
            project_trust: None,
            draft_plan: None,
            draft_model_chosen: false,
            draft_mode_chosen: false,
            unlisted_preference: None,
            moved_with_model: None,
            next_account: None,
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
            last_active: None,
            stamps_change_at: None,
            connection,
            reopening: None,
            reopening_queue_source: None,
            closed_elsewhere: false,
            files_elsewhere: None,
            usage_limit: None,
            limit_wait: Default::default(),
            waiting_work: Default::default(),
            limit_ways: Default::default(),
            model_catalogs: Default::default(),
            continuing: Default::default(),
            read_only_is_default: Default::default(),
            has_keyboard: Default::default(),
            under_toggle: Default::default(),
            cut_off: Default::default(),
            ending: Default::default(),
            unalerted: Default::default(),
            called: Default::default(),
            starter: Default::default(),
            start_passed: Default::default(),
            limit_refresh_pending: false,
            visible_limit_episode: None,
            sign_in_check: None,
            signed_in_turn: None,
            signed_in_at: None,
            agent_addresses: Default::default(),
            agents_beside: std::cell::Cell::new(false),
            worktree: std::cell::RefCell::new(None),
            quotable: std::cell::Cell::new(false),
            helper_rows: std::cell::RefCell::new(None),
            queued: None,
            followups: Vec::new(),
            send_refused: false,
            send_waits: false,
            usage_rechecking: false,
            update_holds: false,
            followups_stopped: false,
            woken_for_followups: false,
            followups_go: None,
            restarted_after_stop: false,
            after_stop: Default::default(),
            stop_named: None,
            routed_chat: None,
            restored_wait: None,
            resume_guards: Vec::new(),
            next_written: 0,
            recalling: Vec::new(),
            recall_batch: None,
            recall_batches: 0,
            queue_collapsed: false,
            taken_back: Vec::new(),
            restored_queue: None,
            typed_as: None,
            complete_exit_queue: false,
            resend: None,
            restored_waiting: None,
            queue_draft_position: QueueDraftPosition::Beginning,
            parked_queue: Vec::new(),
            composer_actions: false,
            composer_actions_query: String::new(),
            composer_marked: None,
            composer_search_focused: false,
            mode_before_plan: None,
            mode_to_remember: None,
            held_choices: held_choice::HeldChoices::default(),
            unsent_by_start: None,
            branch_picker: false,
            sending_now: None,
            schedule_stops: Vec::new(),
            task_stops: view::TaskStops::default(),
            stopped_turn: None,
            schedule_shown: None,
            changes: changes::State::default(),
            logical_prose: logical_prose::State::default(),
            prose_layout: Arc::default(),
            fork_requested: false,
            fork_seen: None,
            going_back: None,
            revealed_draft: None,
            copy_asked: None,
            edited_into: None,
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
            plan_finished_shown: false,
            drop_hover: false,
            cache: Revised::default(),
            child_cache: HashMap::new(),
            child_cache_context: None,
            kept_children: VecDeque::new(),
            presentation_revision: 0,
            presentation_evicted: false,
            read_pictures: false,
            evictions: 0,
            last_presented_tail: None,
            last_presented_start: None,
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
            settled_folds: HashSet::new(),
            settled_generation: 0,
            turn_began: None,
            kept_previews: Revised::default(),
            edits_unfolded: Revised::default(),
            tool_groups_expanded: false,
            composer: quotes::Composer::new(),
            open_local_quote: None,
            revision: 0,
            attachments: Vec::new(),
            detached_attachments: Vec::new(),
            pictures_above: false,
            page_commands: &[],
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
            saved_answers: Vec::new(),
            doubtful_answers: HashSet::new(),
            denial_notes: HashSet::new(),
            request_cards: request_card::Cards::default(),
            keyboard_card: None,
            composer_rests: std::cell::Cell::new(None),
            queue_key_rests: std::cell::Cell::new(None),
            send_now_unanswered: false,
            commands: commands::Commands::default(),
            next_command: 0,
            disconnected: false,
            saved_view: None,
            saved_shown: None,
            connect: saved_view::Connect::default(),
            page_wait: None,
            rejoin: reattach::Rejoin::Left,
            listed_models: 0,
            visible: AtomicBool::new(visible),
            warm: None,
            error: None,
            composer_notes: composer_note::Notes::default(),
            placed_offer: None,
            declined_started: false,
            side_question: None,
            dictation: None,
            dictation_progress: None,
            capacity_refusal: None,
            missing_cli_failure: None,
            identity_refusal: None,
            view_refused: None,
            close_refusal: None,
            resume_failed: false,
            idle_resume: None,
            stop_on_return: None,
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
            scope_picker: None,
            placing: None,
            picker_focus: 0,
            picker_keyboard: false,
            picker_opener: None,
            history: Default::default(),
            selection_bookmarks: Default::default(),
            selection_menu_link: Default::default(),
            selection_document: Default::default(),
            denial_inputs: Default::default(),
            scroll: view::Scroll::default(),
            history_estimate: Default::default(),
            sought: None,
            kept_place: None,
            prepared_kept_rows: false,
            own_message: None,
            own_message_said: Default::default(),
            window_held: false,
            deferred_hold: false,
            held_since: None,
            followed: ActivityState::Unknown,
            subagent_scroll: HashMap::new(),
            page_request: None,
            page_asked_over: Default::default(),
            page_refusal: None,
            deferred_page: None,
            history_space: Default::default(),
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
        self.last_presented_start = None;
        self.turns = Revised::default();
        self.plan_turn = 0;
        self.plan_finished_shown = false;
        self.settled_folds.clear();
        self.reports.clear();
        self.selected_subagent = None;
        self.dismiss_image_viewer();
        self.subagent_scroll.clear();
        self.page_request = None;
        self.page_asked_over = Default::default();
        self.page_refusal = None;
        self.deferred_page = None;
        self.history_space = Default::default();
        self.scroll = view::Scroll::default();
        self.history_estimate.take();
        self.sought = None;
        self.kept_place = None;
        self.saved_shown = None;
        self.own_message = None;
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
        self.kept_previews = Revised::default();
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
        self.denial_notes.clear();
        self.failures.clear();
        self.unplaced_failures.clear();
        self.failure_ui = failure::State::default();
        self.visible_limit_episode = None;
        self.limit_refresh_pending = false;
        self.sign_in_check = None;
        self.signed_in_turn = None;
        self.signed_in_at = None;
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
                settled_folds: &self.settled_folds,
                plan_pinned: snapshot.pinned_plan(self.plan_turn).is_some(),
                asked_steps: asked_steps::AskedSteps::read(snapshot, self.session.launch.provider),
                directory: &self.session.launch.recipe.working_directory,
            },
        )
    }
    /// Groups the installed snapshot's items again, for a change to what
    /// grouping reads beside them, carrying the reader's disclosures over.
    pub(in crate::app) fn regroup(&mut self) {
        let mut turns = self.transcript_turns(&self.snapshot);
        self.keep_folds_in_view(&mut turns, &self.snapshot.items);
        carry_step_disclosures(
            &mut self.opened,
            &mut self.kept_previews,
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
            &self.unfolded,
            &self.turns,
            &turns,
            &self.snapshot.items,
        );
        self.keep_read_preview(&turns);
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
        reconcile_disclosure(&mut self.kept_previews, &self.turns);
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

    /// Records what the menu of the diffs about to be drawn offers: patches
    /// for `worktree`, which holds the conversation's folder, and asking
    /// about lines where the message box is `quotable`.
    pub(in crate::app) fn show_patches_of(&self, worktree: Option<PathBuf>, quotable: bool) {
        self.worktree.replace(worktree);
        self.quotable.set(quotable);
    }

    /// Whether a diff that [`Self::show_patches_of`] concerns can be on show.
    pub(in crate::app) fn may_show_patches(&self) -> bool {
        self.changes.open || !self.snapshot.requests.is_empty()
    }

    /// Where what is copied from a diff names its file from.
    pub(super) fn patch_place(&self) -> patch_view::Place {
        patch_view::Place {
            folder: self.working_directory().to_owned(),
            worktree: self.worktree.borrow().clone(),
        }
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
        let mut composer = quotes::Composer::from(text_editor::Content::with_text(&text));
        composer.gather();
        self.insert_in_draft(composer, 0, attachment_draft::Side::After);
        let written = self.replace_attachments(std::mem::take(&mut queued.prompt.attachments));
        self.merge_attachments(written);
        if let Some(recipe) = queued.device_draft_recipe.take() {
            queued.draft.launch.recipe = recipe;
        } else if let Some(arguments) = queued.unnamed_arguments.take() {
            queued.draft.launch.recipe.arguments = arguments;
            if self.session.id == queued.draft.id {
                self.session.launch.recipe = queued.draft.launch.recipe.clone();
            }
        }
        // The effort the start put in the launch is the draft's to change.
        if queued.draft.launch.provider == Provider::Claude
            && self.draft_model_chosen
            && queued.chosen.0.is_none()
        {
            super::draft_start::set_launch_effort(&mut queued.draft.launch.recipe, None);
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

    /// Whether the pending requests' cards moved a moment ago, so that a
    /// press on one may have been meant for what stood there before.
    pub(in crate::app) fn requests_settling(&self) -> bool {
        self.request_cards.settling()
    }

    /// Provenance captured when drawing request answer controls so submission
    /// can revalidate host, conversation, runtime, exact request, and action.
    pub(in crate::app) fn answer_context(&self) -> AnswerContext {
        AnswerContext {
            host: self.startup_host_proof(),
            session: self.session.id,
        }
    }

    pub(in crate::app) fn is_connected_live(&self) -> bool {
        !self.disconnected && self.handle().is_some_and(|handle| handle.is_connected())
    }

    /// Whether what the chat says of itself may be out of date: it was out of
    /// sight, and its connection hasn't told yet what was missed meanwhile, or
    /// ended before it could.
    pub(in crate::app) fn is_behind(&self) -> bool {
        self.handle().is_some_and(|handle| handle.is_behind())
    }

    /// What the chat says of itself, where its connection keeps that current,
    /// which it does only for a chat on screen.
    pub(in crate::app) fn live_snapshot(&self) -> Option<Arc<Snapshot>> {
        if !self.is_connected_live() || !self.is_visible() || self.is_behind() {
            return None;
        }
        self.handle()
            .and_then(|handle| handle.resident_snapshot_with_clock())
            .map(|(snapshot, _)| snapshot)
    }

    /// Whether what the chat says of itself is current; see
    /// [`Self::live_snapshot`].
    pub(in crate::app) fn is_hydrated_live(&self) -> bool {
        self.live_snapshot().is_some()
    }

    /// The requests on screen that an answer can still reach.
    pub(in crate::app) fn snapshot_requests(&self) -> &[crate::chat::Request] {
        self.snapshot.open_requests()
    }

    pub(in crate::app) fn is_read_only_or_stopped(&self) -> bool {
        self.provider_stopped() || self.snapshot.read_only_reason.is_some()
    }

    /// What the reader has written or chosen for each of `request`'s fields,
    /// as `action` sends it: a note goes only with the refusal it explains, and
    /// only while the reader sees it.
    pub(super) fn answers_with(&self, request: &chat::Request, action: &str) -> Vec<chat::Answer> {
        request
            .fields
            .iter()
            .map(|field| chat::Answer {
                field: field.id.clone(),
                values: self
                    .answers
                    .get(&(request.id.clone(), field.id.clone()))
                    .filter(|_| {
                        field.id != chat::DENIAL_NOTE
                            || (action == chat::DENY && self.denial_notes.contains(&request.id))
                    })
                    .map(|value| value.sent(field))
                    .unwrap_or_default(),
            })
            .collect()
    }

    #[cfg(test)]
    pub(in crate::app) fn replace_live_connection_for_test(&mut self, handle: Arc<ClientHandle>) {
        self.connection = Connection::Live(handle);
    }

    #[cfg(test)]
    pub(in crate::app) fn set_disconnected_for_test(&mut self, disconnected: bool) {
        self.set_disconnected(disconnected);
    }

    #[cfg(test)]
    pub(in crate::app) fn show_for_test(&mut self, visible: bool) {
        self.show(visible);
    }

    #[cfg(test)]
    pub(in crate::app) fn snapshot_for_test(&self) -> &Arc<crate::chat::Snapshot> {
        &self.snapshot
    }

    #[cfg(test)]
    pub(in crate::app) fn snapshot_mut_for_test(&mut self) -> &mut Arc<crate::chat::Snapshot> {
        &mut self.snapshot
    }

    #[cfg(test)]
    pub(in crate::app) fn next_command_for_test(&self) -> u64 {
        self.next_command
    }

    #[cfg(test)]
    pub(in crate::app) fn live_for_test(
        target: Target,
        session: chat::Session,
        handle: Arc<ClientHandle>,
    ) -> Self {
        Self::new(
            target,
            session,
            Connection::Live(handle),
            true,
            crate::settings::SyntaxTheme::default(),
        )
    }

    /// Readiness for the updater's saved-pane gate; no provider is launched here.
    pub(in crate::app) fn restored_pane_ready(&self) -> Result<bool, String> {
        if self.is_draft() {
            return Err("The chat came back as an unsent draft".into());
        }
        if self.disconnected {
            return Err(self
                .error
                .clone()
                .unwrap_or_else(|| "Chat is disconnected".into()));
        }
        let handle = self.handle().ok_or("Chat has no native attachment")?;
        if !handle.is_connected() {
            return Err("Chat connection closed during recovery".into());
        }
        let snapshot = handle.snapshot();
        if self.is_saved_history_snapshot(&snapshot) {
            return Ok(!snapshot.history_loading);
        }
        if snapshot.exited || snapshot.read_only_reason.is_some() {
            return Err("Chat cannot accept a message after recovery".into());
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
    /// Nor does a chat that isn't connected know what its provider takes, and
    /// its draft is kept however its connecting ends.
    pub(in crate::app) fn accepts_draft_attachments(&self) -> bool {
        self.snapshot.capabilities.attachments
            || self.has_connected_saved_history(&self.snapshot)
            || (self.disconnected && !self.is_draft())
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
        self.snapshot.provider_parked && !self.resume_failed && self.resumes_on_send()
    }

    /// Whether nothing but its provider being started again stands between
    /// this conversation and a message.
    pub(super) fn resumes_on_send(&self) -> bool {
        self.resumes_in_place()
            && !self.disconnected
            && !self.closed_elsewhere
            && !self.capacity_refused()
            && !self.missing_cli_failed()
            && self.auth_error().is_none()
            && !self.terminal_handoff_stopped
            && !self.has_connected_saved_history(&self.snapshot)
            && (self.agent_may_still_run()
                || (self.start_blocked.is_none() && !self.offers_fresh_conversation()))
            && self.snapshot.read_only_reason.is_none()
    }

    /// Whether sending starts the provider again, whatever ended it, and then
    /// delivers the message, after those that wait here already. One whose
    /// way to the provider is still open holds that up until it is known what
    /// became of it, so that nothing goes twice.
    pub(in crate::app) fn can_send_after_idle_resume(&self) -> bool {
        self.silently_parked()
            || (self.resumes_on_send()
                && self.queued.is_none()
                && self.commands.unsent().next().is_none())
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

    /// Whether this chat, on screen, waits for its provider's first start,
    /// also with a message queued for it. Read from what the window presents
    /// and not from the client, whose newer publication only shows once its
    /// wake is handled: what the rows say has to change with that wake. A
    /// hidden chat isn't told when its provider is up.
    pub(in crate::app) fn first_start_unfinished(&self) -> bool {
        self.is_visible()
            && !self.presentation_evicted
            && !self.is_draft()
            && self.connected()
            && !self.provider_stopped()
            && !self.snapshot.ready
            && !self.snapshot.provider_parked
            && self.snapshot.turn_generation == 0
            && self.snapshot.items.is_empty()
            && self.snapshot.error.is_none()
            && self.snapshot.read_only_reason.is_none()
    }

    /// Whether the composer takes a message now. A first or queued message
    /// still waiting goes before anything else is sent. A command on its way
    /// never closes it: what is given meanwhile waits behind that command.
    pub(in crate::app) fn composer_available(&self, transitioning: bool) -> bool {
        !transitioning
            && !self.closed_elsewhere
            && (!(self.disconnected || self.provider_stopped()) || self.goes_by_returning())
            && self.queued.is_none()
    }

    /// Whether the turn can be stopped now: whenever the composer is live,
    /// and while the pane reconnects quietly after a brief disconnect.
    pub(in crate::app::chat_ui) fn stop_available(&self, transitioning: bool) -> bool {
        !transitioning
            && !self.closed_elsewhere
            && (!self.disconnected || self.reconnects_quietly())
            && !self.provider_stopped()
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
    /// behind, and the projects a new chat goes in are loaded. Fork and its
    /// fork points are offered on these terms, so a press is never dropped for
    /// a reason they don't show.
    pub(in crate::app) fn can_fork(
        &self,
        transitioning: bool,
        waiting_for_workspace: bool,
    ) -> bool {
        self.snapshot.capabilities.branch && self.is_settled(transitioning, waiting_for_workspace)
    }

    /// Whether another conversation can be started from this one now, however
    /// that is done; see [`Self::can_fork`].
    pub(super) fn is_settled(&self, transitioning: bool, waiting_for_workspace: bool) -> bool {
        let snapshot = &self.snapshot;
        let parked = self.goes_by_returning();
        !waiting_for_workspace
            && self.composer_available(transitioning)
            && (snapshot.ready || parked)
            && (!snapshot.exited || parked)
            && snapshot.read_only_reason.is_none()
            && self.commands.is_idle()
            && !self.turn_under_way()
    }

    /// The `+` menu's rows in the order it lists them, each with whether it
    /// can be pressed now. Attaching stays listed while a draft cannot take
    /// one, as the paperclip it replaced stayed visible but disabled.
    pub(in crate::app) fn composer_action_rows(
        &self,
        transitioning: bool,
        waiting_for_workspace: bool,
    ) -> Vec<(ComposerRow, bool)> {
        let snapshot = &self.snapshot;
        let parked = self.goes_by_returning();
        let quietly_parked = self.reconnects_quietly()
            && snapshot.provider_parked
            && snapshot.read_only_reason.is_none()
            && !self.terminal_handoff_stopped
            && !self.resume_failed;
        let available = self.composer_available(transitioning);
        let commands = available
            && (snapshot.ready || parked)
            && !snapshot.busy
            && snapshot.read_only_reason.is_none();
        let attach = !transitioning
            && (!self.provider_stopped()
                || parked
                || quietly_parked
                || self.has_connected_saved_history(snapshot))
            && !self.closed_elsewhere
            && (!self.disconnected || self.reconnects_quietly() || self.sends_by_reconnecting())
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
                self.can_fork(transitioning, waiting_for_workspace),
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
                let mode = self.plan_toggle().unwrap_or(PLAN_MODE).to_owned();
                Action::PermissionMode(target, mode, false)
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
        let named = completion::candidates(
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
        );
        self.page_completions(query)
            .chain(named.into_iter().filter(|row| {
                !(row.kind == completion::Kind::Command && row.name == COMPACT_COMMAND)
            }))
            .collect()
    }

    /// The commands of the page that `query` finds. They write words in the
    /// message, so they are offered wherever the caret is.
    fn page_completions<'a>(
        &'a self,
        query: &str,
    ) -> impl Iterator<Item = completion::Candidate<'a>> + use<'a> {
        page_box::completions(self.page_commands, query)
    }

    /// What choosing `insertion` puts in this draft.
    fn words_of<'a>(&self, insertion: &'a str) -> &'a str {
        page_box::written(self.page_commands, insertion)
    }

    /// The `+` menu in the order it lists its entries, narrowed by its
    /// search, each with whether it can be pressed now.
    pub(super) fn composer_menu(
        &self,
        transitioning: bool,
        waiting_for_workspace: bool,
    ) -> Vec<(MenuEntry<'_>, bool)> {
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
        let names = !transitioning
            && !self.closed_elsewhere
            && (!self.disconnected || self.goes_by_returning());
        self.composer_action_rows(transitioning, waiting_for_workspace)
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

    /// The controls of the `+` menu's `entries`, each the same node in every
    /// snapshot: its search names the marked one as its active descendant. A
    /// provider that lists a name twice gets a node for each row.
    pub(super) fn composer_menu_controls(
        &self,
        entries: &[(MenuEntry<'_>, bool)],
    ) -> Vec<widget::Id> {
        let mut seen = HashMap::<&str, usize>::new();
        entries
            .iter()
            .map(|(entry, _)| {
                let control = match entry {
                    MenuEntry::Row(row) => Cow::Borrowed(row.id()),
                    MenuEntry::Named(name) => {
                        let nth = seen.entry(&*name.insertion).or_insert(0);
                        *nth += 1;
                        Cow::Owned(format!("chat-actions-name-{nth}-{}", name.insertion))
                    }
                };
                card_option_id(self.target.card, &control)
            })
            .collect()
    }

    /// Which of the `+` menu's `entries` its search marks, for Enter to take:
    /// the one the arrows left it on, or else the first that can be pressed.
    pub(super) fn composer_menu_choice(
        &self,
        entries: &[(MenuEntry<'_>, bool)],
        controls: &[widget::Id],
    ) -> Option<usize> {
        self.composer_marked
            .as_ref()
            .and_then(|marked| controls.iter().position(|control| control == marked))
            .filter(|index| entries[*index].1)
            .or_else(|| entries.iter().position(|(_, enabled)| *enabled))
    }

    /// The row of the `+` menu its search marks, as it is listed now.
    pub(super) fn composer_menu_marked(
        &self,
        transitioning: bool,
        waiting_for_workspace: bool,
    ) -> Option<usize> {
        let entries = self.composer_menu(transitioning, waiting_for_workspace);
        let controls = self.composer_menu_controls(&entries);
        self.composer_menu_choice(&entries, &controls)
    }

    /// Marks the next of the `+` menu's rows that can be pressed, or the
    /// previous one, wrapping around, and says which row it is.
    pub(super) fn step_composer_menu(
        &mut self,
        transitioning: bool,
        waiting_for_workspace: bool,
        backwards: bool,
    ) -> Option<usize> {
        let (row, control) = {
            let entries = self.composer_menu(transitioning, waiting_for_workspace);
            let controls = self.composer_menu_controls(&entries);
            let marked = self.composer_menu_choice(&entries, &controls)?;
            let count = entries.len();
            let row = (1..=count)
                .map(|step| {
                    if backwards {
                        (marked + count - step) % count
                    } else {
                        (marked + step) % count
                    }
                })
                .find(|row| entries[*row].1)?;
            (row, controls[row].clone())
        };
        self.composer_marked = Some(control);
        Some(row)
    }

    /// Names `insertion` in the draft as a word of its own, through the same
    /// edit completion makes: at the caret, or at the head of the message for
    /// a skill the provider would not load from the caret, as Claude Code
    /// loads only a skill the message opens with. The caret stays with the
    /// words it was among.
    pub(in crate::app) fn name_in_draft(&mut self, insertion: &str, kind: completion::Kind) {
        let insertion = self.words_of(insertion);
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
            let mut message = self.composer.words();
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
            self.mutate_attachment_draft(draft_input::Mutation::Text(&change));
            self.dictation_lost_place();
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

    pub(in crate::app) fn bump_global_label_revision() {
        CHAT_LABEL_REVISION.with(|rev| rev.set(rev.get().wrapping_add(1)));
    }

    pub(in crate::app) fn global_label_revision() -> u64 {
        CHAT_LABEL_REVISION.with(std::cell::Cell::get)
    }

    pub(in crate::app) fn set_session(&mut self, session: chat::Session) {
        self.replace_session(session);
    }

    /// Sets the session, returning the one it takes the place of. A move that
    /// ends with it is no longer ahead.
    pub(in crate::app) fn replace_session(&mut self, session: chat::Session) -> chat::Session {
        if self.session.id != session.id {
            Self::bump_global_label_revision();
        }
        let previous = std::mem::replace(&mut self.session, session);
        self.next_account
            .take_if(|next| !next.is_ahead_of(&self.session));
        previous
    }

    /// Has the chat's pull request links labeled again after this update.
    pub(in crate::app) fn relabel_pull_requests(&mut self) {
        self.pull_request_labels_built_from = None;
        Self::bump_global_label_revision();
    }

    /// Whether the daemon's refusal of a new chat is still what this pane
    /// shows; any later error replaces it.
    pub(in crate::app) fn capacity_refused(&self) -> bool {
        self.capacity_refusal.is_some() && self.capacity_refusal == self.error
    }

    /// The provider whose CLI wasn't found on the failed start this pane
    /// still shows; any later error or switching the draft to another
    /// provider replaces it.
    pub(in crate::app) fn missing_cli_provider(&self) -> Option<Provider> {
        if self.start_blocked.is_some()
            || self.closed_elsewhere
            || self.view_refused.is_some()
            || self.capacity_refused()
            || self.identity_refused()
        {
            return None;
        }
        let (provider, message) = self.missing_cli_failure.as_ref()?;
        (self.error.as_deref() == Some(message.as_str())
            && *provider == self.session.launch.provider)
            .then_some(*provider)
    }

    /// Whether this pane currently reports a missing-CLI start failure.
    pub(in crate::app) fn missing_cli_failed(&self) -> bool {
        self.missing_cli_provider().is_some()
    }

    /// Whether storage's refusal of this pane's identity is still what it
    /// shows, so its draft can only be sent from another chat.
    pub(super) fn identity_refused(&self) -> bool {
        self.identity_refusal.is_some() && self.identity_refusal == self.error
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
            self.withdraw_declined_send();
        }
    }
    pub(in crate::app) fn account_picker_is_open(&self) -> bool {
        self.account_picker
    }

    /// Close the account picker and forget its search, so nothing reads a
    /// query the popup no longer shows.
    pub(in crate::app) fn close_account_picker(&mut self) {
        self.account_picker = false;
        self.account_query = None;
    }

    /// Closes the lists of where and how a chat starts, which are not drawn
    /// once it has: one left open would go on taking the composer's keys.
    pub(in crate::app) fn close_start_pickers(&mut self) {
        self.model_picker = None;
        self.close_account_picker();
        self.close_scope_picker();
        // The permissions stay open, with the keyboard if they have it.
        self.picker_keyboard &= self.permission_picker;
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

    /// Whether the composer offers to let this Codex chat edit files in one
    /// press: it is known to be read-only, nobody made that the default, and
    /// the press changes nothing else, such as when Codex asks.
    pub(super) fn offers_edits(&self) -> bool {
        self.session.launch.provider == Provider::Codex
            && !self.read_only_is_default.get()
            && self.snapshot.read_only_reason.is_none()
            && self.draft_permission.pending.is_none()
            && self.draft_permission.checking_start.is_none()
            && self.chosen_permission_mode().is_some_and(|mode| {
                chat::permission_mode::codex_only_adds_edits(mode, EDITING_MODE)
            })
            && self
                .snapshot
                .capabilities
                .permission_modes
                .iter()
                .any(|mode| mode == EDITING_MODE)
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
            && self
                .session
                .launch
                .recipe
                .environment
                .contains_key(REMEMBERED_DRAFT_PERMISSION)
    }

    pub(in crate::app) fn composer_submit_available(&self) -> bool {
        (self.start_blocked.is_none() || (!self.is_draft() && !self.start_refused()))
            && self.queued.is_none()
            && (self.is_draft()
                || self.sends_by_reconnecting()
                || self.sends_by_resuming_saved()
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
        ((held_for_update
            || self.going_followups().next().is_some()
            // What the provider holds goes first, on the account it runs on.
            || self.next_account.is_some() && !self.snapshot.queued_messages.is_empty())
            && mode != PromptMode::Steer
            || mode == PromptMode::Queue
                // The provider's own queue goes with its process, on the
                // account it runs on.
                && (!self.snapshot.capabilities.queue || self.next_account.is_some())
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
        if changed {
            self.prepare_again();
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
        Task::batch([
            self.recolour_changes(),
            dispatch::colour_pending_details(self),
        ])
    }

    /// Highlights the transcript's code blocks in `theme` from now on.
    pub(in crate::app) fn set_syntax_theme(&mut self, theme: crate::settings::SyntaxTheme) {
        if self.syntax_theme == theme {
            return;
        }
        self.syntax_theme = theme;
        self.kept_children.clear();
        self.preparation.clear();
        self.request_cards.set_theme(theme);
        if let Some(thread) = &mut self.side_question {
            thread.sync_syntax_theme(theme);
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
        self.prepare_again();
    }

    /// Whether a turn runs in the snapshot shown, which only a chat on screen
    /// keeps up to date: see [`Cagents::turn_runs`].
    pub(in crate::app) fn turn_runs(&self) -> bool {
        self.snapshot.busy
    }

    /// What to say of the agent while its account has no usage left.
    pub(in crate::app) fn out_of_usage(&self) -> Option<String> {
        crate::usage_limit::out_of_usage(
            self.usage_limit.as_ref()?,
            self.session.launch.provider,
            self.source_now_ms().unwrap_or_default(),
        )
    }

    /// The same for the row that speaks for its chat.
    pub(in crate::app) fn limit_fact(&self) -> Option<crate::chat::unfinished::Fact> {
        crate::usage_limit::limit_fact(
            self.usage_limit.as_ref()?,
            self.session.launch.provider,
            self.source_now_ms().unwrap_or_default(),
        )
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
            || self.awaits_own_place()
            || self
                .deferred_page
                .is_some_and(|page| page.needs_viewport(self.scroll_memory.edge(None)))
            // A newly settled layout can put a held reader back at the end.
            || (self.window_held && self.sought.is_none())
            // A hidden short pane whose requested page hasn't arrived still
            // needs its deadline watch started once it becomes visible again.
            || self.needs_history_space_watch()
    }

    pub(in crate::app) fn defer_history_hold(&mut self) {
        // When the live window already holds Latest, a wheel away from its
        // end replaces the deferred snap to the bottom.
        if matches!(
            self.deferred_page,
            Some(HistoryNavigation::Latest | HistoryNavigation::CatchUp)
        ) && !self.needs_latest_history()
        {
            self.deferred_page = None;
        }
        self.deferred_hold = true;
    }

    pub(in crate::app) fn live_window_end(&self) -> Option<u64> {
        (self.window_items().count() as u64)
            .checked_sub(1)
            .map(|offset| self.snapshot.history.before + offset)
    }

    /// Forgets what the last connection was asked to load, as another takes
    /// its place. The generations of those requests were its own: a restarted
    /// daemon can begin again at generation 1. A seek it took may never have
    /// reached the daemon, so the same one is sent again rather than awaited.
    pub(super) fn forget_history_requests(&mut self) {
        self.page_request = None;
        self.page_asked_over = Default::default();
        self.page_refusal = None;
        self.history_space.connection_ended();
        self.earlier_asked = None;
        self.later_asked = None;
        self.sought = None;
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
    /// Whether any individual step of a multi-step card `item` is currently
    /// unfolded (`"{place}/open"`), derived directly from the unfolded part
    /// sets rather than a separate item-level expansion flag.
    pub(in crate::app) fn has_open_step_part(&self, item: &chat::Item) -> bool {
        if self
            .row_unfolded_parts(item)
            .any(coordination::is_step_open_part)
        {
            return true;
        }
        if requires_row_identity(&self.colliding_row_ids, &item.id) {
            return false;
        }
        let key = self.cache_key(item);
        let unfolded = match &self.selected_subagent {
            Some(child) => self.child_unfolded.get(child).map(|set| &**set),
            None => Some(&*self.unfolded),
        };
        unfolded.is_some_and(|set| {
            set.iter().any(|entry| {
                entry
                    .strip_prefix(key)
                    .and_then(|rest| rest.strip_prefix('#'))
                    .is_some_and(coordination::is_step_open_part)
            })
        })
    }

    /// Once the reader opens a row among the live group's newest rows, the
    /// preview keeps the rows it showed them: newer rows arrive beneath,
    /// none of those above leaves, and when the agent moves on the group
    /// keeps them too, beneath the line counting those it leaves out,
    /// rather than folding back to its line and taking the row with it.
    /// Rows leaving above, or every earlier step opening there, would move
    /// what the reader is reading up or down the page (#8723). Should the
    /// reader close every row they opened while the work goes on, the
    /// preview follows the newest rows again. A group the reader made a
    /// choice about keeps that choice, and where every group opens by the
    /// setting, there was no preview to keep.
    ///
    /// Rows join and the work ends only through a new grouping, so the
    /// window is taken here, as the reader last saw it. Reads the installed
    /// grouping and snapshot as `next`'s predecessors, so it runs before
    /// either is replaced.
    fn keep_read_preview(&mut self, next: &[turn::Turn]) {
        // The grouping is the main transcript's, whichever one is shown, so
        // its rows are read there.
        let child = self.selected_subagent.take();
        self.keep_read_preview_in_main(next);
        self.selected_subagent = child;
    }

    fn keep_read_preview_in_main(&mut self, next: &[turn::Turn]) {
        // Only the newest group is ever live.
        let Some(was) = self.turns.last().filter(|turn| turn.live && !turn.messages) else {
            return;
        };
        if self.tool_groups_expanded
            || !next.iter().rev().any(|turn| turn.key == was.key)
            || self
                .find_disclosure
                .reader_turn(&was.key, &self.opened)
                .is_some()
        {
            return;
        }
        // Rows find opened don't count, as find closes them itself when it
        // moves on.
        let read = |item: &chat::Item| {
            self.row_expanded(item)
                && !self.find_disclosure.opened_item(&item.id)
                && !self
                    .find_expanded_rows
                    .iter()
                    .any(|row| self.owns_row(row, item))
        };
        let rows = self.strip_rows(was);
        let items = self.step_items();
        let any_read = rows.iter().any(|row| {
            matches!(row, step::StripRow::Step(_))
                && Self::strip_row_item(was, *row)
                    .and_then(|index| items.get(index))
                    .is_some_and(|item| read(item))
        });
        let kept = self.kept_previews.contains_key(&was.key);
        if kept && !any_read {
            self.kept_previews.edit().remove(&was.key);
        } else if !kept && any_read {
            let earlier = self.preview_earlier(was, &rows, read);
            let first = rows
                .get(earlier)
                .and_then(|row| Self::strip_row_item(was, *row))
                .and_then(|index| items.get(index))
                .map(|item| item.id.clone());
            if let Some(first) = first {
                self.kept_previews.edit().insert(was.key.clone(), first);
            }
        }
    }

    /// Opens every group's steps, or leaves each as its reader chose, as
    /// the setting says. The previews kept for the reader go either way: a
    /// group they read in would otherwise be the one partly open among
    /// groups the setting closed.
    pub(in crate::app) fn set_tool_groups_expanded(&mut self, expanded: bool) {
        if self.tool_groups_expanded != expanded {
            self.tool_groups_expanded = expanded;
            if !self.kept_previews.is_empty() {
                self.kept_previews.edit().clear();
            }
        }
    }

    pub(in crate::app) fn row_expanded(&self, item: &chat::Item) -> bool {
        if self.has_open_step_part(item) {
            return true;
        }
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

    /// Which of the quotes in the reader's own message `item` shows its lines.
    pub(super) fn open_quote(&self, item: &chat::Item) -> Option<usize> {
        let quotes = self.prepared_prompt(item)?.quotes.len();
        // One a search opened covers the reader's own until the search ends.
        (0..quotes)
            .find(|index| self.find_opened_part(item, &prompt::quote_part(*index)))
            .or_else(|| {
                (0..quotes).find(|index| self.row_part_unfolded(item, &prompt::quote_part(*index)))
            })
    }

    /// Whether Find, not the reader, unfolded `part` of `item`'s row.
    fn find_opened_part(&self, item: &chat::Item, part: &str) -> bool {
        if requires_row_identity(&self.colliding_row_ids, &item.id) {
            return self
                .find_unfolded_rows
                .iter()
                .any(|(row, open)| open == part && self.owns_row(row, item));
        }
        let disclosure = match &self.selected_subagent {
            Some(child) => self.child_find_disclosure.get(child),
            None => Some(&self.find_disclosure),
        };
        disclosure.is_some_and(|found| found.opened_part(&self.fold_key(item, part)))
    }

    /// Shows the lines of the `index`th quote in the reader's own message
    /// `item`, or folds them again. A message shows one of its quotes at a
    /// time, so any other gives way, whether the reader or a search opened it.
    pub(super) fn toggle_quote(&mut self, item: &chat::Item, index: usize) {
        let Some(prompt) = self.prepared_prompt(item) else {
            return;
        };
        let parts: Vec<_> = (0..prompt.quotes.len()).map(prompt::quote_part).collect();
        let opens = (self.open_quote(item) != Some(index))
            .then(|| parts.get(index))
            .flatten();
        self.find_navigation.cancel();
        if self.selected_subagent.is_none() {
            self.ensure_disclosure_synced();
        }
        if requires_row_identity(&self.colliding_row_ids, &item.id) {
            let row = self.row_target(item);
            let quote = |(owner, part): &(RowTarget, String)| owner == &row && parts.contains(part);
            for unfolded in [&mut self.row_unfolded, &mut self.find_unfolded_rows] {
                if unfolded.iter().any(quote) {
                    unfolded.edit().retain(|choice| !quote(choice));
                }
            }
            if let Some(part) = opens {
                self.row_unfolded.edit().insert((row, part.clone()));
            }
        } else {
            let keys: Vec<_> = parts.iter().map(|part| self.fold_key(item, part)).collect();
            let opens = opens.map(|part| self.fold_key(item, part));
            let (unfolded, found) = match &self.selected_subagent {
                Some(child) => (
                    self.child_unfolded.entry(child.clone()).or_default(),
                    self.child_find_disclosure.get_mut(child),
                ),
                None => (&mut self.unfolded, Some(&mut self.find_disclosure)),
            };
            if let Some(found) = found {
                for key in &keys {
                    found.manual_part(key);
                }
            }
            let unfolded = unfolded.edit();
            for key in &keys {
                unfolded.remove(key);
            }
            unfolded.extend(opens);
        }
        self.note_disclosure_item(item);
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
        revised::Stamp,
    ) {
        (
            self.expanded.stamp(),
            self.opened.stamp(),
            self.kept_previews.stamp(),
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
            unique: !requires_row_identity(&self.colliding_row_ids, &item.id),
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
        self.find_navigation.reader_moved();
        self.find_navigation.cancel_all();
        if selected != self.selected_subagent {
            self.page_previews.clear_sight();
            self.scroll_memory.cancel_history_wheel();
            self.dismiss_image_viewer();
            self.deferred_hold = false;
            self.restore_find_disclosures();
            self.find_navigation.whole.clear();
            self.find_matches.edit().clear();
            self.find_index = 0;
            self.switch_child_cache(selected.as_deref());
            // A window held where they read is theirs to find unchanged.
            if self.selected_subagent.is_none() && !self.window_held {
                self.look_away();
            }
            self.selected_subagent = selected;
            self.look_back();
            self.row_owners.clear();
            self.dirty_transcript_items.borrow_mut().mark_all();
        }
        // Paging toward a reader waiting in the main transcript's
        // history, or left behind there, waits while they read a
        // subagent, and resumes once they are back there; paging at an
        // edge they scrolled to does not.
        if !matches!(
            self.deferred_page,
            Some(
                HistoryNavigation::Seek
                    | HistoryNavigation::ContinueSeek
                    | HistoryNavigation::CatchUp
            )
        ) {
            self.deferred_page = None;
        }
        self.selection_document.get_mut().clear();
        let snapshot = self.snapshot.clone();
        self.prepare_transcript_cache(&snapshot);
        self.settle_opening();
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
        if let Some(active) = self.last_active.as_mut()
            && let Some((when, _, change)) = FinishedStamp::read(active.at, calendar)
        {
            active.when = when;
            changes = sooner(changes, change);
        }
        self.stamps_change_at = changes;
    }

    pub(super) fn prepare_transcript_cache(
        &mut self,
        snapshot: &Snapshot,
    ) -> preparation::MetadataRetirement {
        #[cfg(test)]
        TRANSCRIPT_PASSES.with(|passes| passes.set(passes.get() + 1));
        self.preparation.take_deferred();
        self.prepare_transcript_cache_from(snapshot, None)
    }

    /// Prepares the shown transcript again after a change to what it was
    /// prepared with. A warm hidden chat puts that off until it is shown.
    pub(super) fn prepare_again(&mut self) {
        if self.visible.load(Ordering::Relaxed) {
            let snapshot = self.snapshot.clone();
            self.prepare_transcript_cache(&snapshot);
        } else if self.warm.is_some() {
            self.preparation.defer(0);
        }
    }

    /// Whether a warm chat shown again with nothing new still has messages to
    /// prepare: work put off or unfinished when it hid, or a row waiting for
    /// the text before it.
    pub(super) fn owes_return_pass(&self) -> bool {
        self.preparation.owes_pass(self.target)
            || self
                .prose_layout
                .missing_prefix
                .values()
                .any(|status| *status == logical_prose::MissingPrefix::Reading)
    }

    /// Whether an open launch shows a report that was never prepared open.
    /// Grouping finds what folds where only after an install's pass, and does
    /// not prepare it while the chat is hidden.
    pub(super) fn folded_report_unprepared(&self) -> bool {
        self.selected_subagent.is_none()
            && self.reports.values().any(|&(launch, _)| {
                self.snapshot.items.get(launch).is_some_and(|launch| {
                    self.folded_report(launch).is_some_and(|(_, cached)| {
                        !cached.diagnostic && cached.report_expanded != Some(true)
                    }) && self.row_expanded(launch)
                })
            })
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
        let handle = self.reader().cloned();
        let reader_proofs = self.scroll_memory.reader_proofs(context.as_deref());
        self.preparation.set_reader_proofs(reader_proofs.clone());
        self.preparation.set_provider(provider);
        let expanded = context
            .as_ref()
            .and_then(|id| self.child_expanded.get(id))
            .unwrap_or(&self.expanded);
        let unfolded = match context.as_ref() {
            Some(id) => self.child_unfolded.get(id).map(|set| &**set),
            None => Some(&*self.unfolded),
        };
        let is_parent = context.is_none();
        // What the reader sees first: the rows around the place they asked
        // for, or those their saved window showed.
        let reading = is_parent
            .then(|| self.landing_rows(snapshot))
            .flatten()
            .unwrap_or_else(|| self.scroll_memory.reading_rows(context.as_deref()));
        let mut dirty_parent_all =
            is_parent && self.cache_synced_stamp.get() != Some(self.cache.stamp());
        let mut dirty_parent_items: Vec<usize> = Vec::new();
        // Whether an entry changed that no dirty row accounts for. A pass that
        // changes nothing keeps the cache's stamp, and with it whatever was
        // derived from the cache.
        let mut entries_changed = false;
        let cache = if context.is_some() {
            &mut self.child_cache
        } else {
            self.cache.edit_unstamped()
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
            let has_open_step = self
                .row_unfolded
                .iter()
                .chain(self.find_unfolded_rows.iter())
                .any(|(row, part)| {
                    row.is(identity, context.as_deref()) && coordination::is_step_open_part(part)
                })
                || (!requires_row_identity(&self.colliding_row_ids, &item.id)
                    && unfolded.is_some_and(|set| {
                        let key = row_cache_key(aliases, item);
                        set.iter().any(|entry| {
                            entry
                                .strip_prefix(key)
                                .and_then(|rest| rest.strip_prefix('#'))
                                .is_some_and(coordination::is_step_open_part)
                        })
                    }));
            if has_open_step {
                return true;
            }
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
        let mut read_anew = context_changed;
        if is_parent && resume.is_none() {
            if self.kept_place.is_some() {
                self.prepared_kept_rows = true;
            } else if self.prepared_kept_rows {
                let current: HashSet<_> = items.iter().map(Arc::as_ptr).collect();
                let replaced = cache
                    .values()
                    .filter_map(|cached| cached.item.as_ref())
                    .any(|item| !current.contains(&Arc::as_ptr(item)));
                self.prepared_kept_rows = !replaced && !cache.is_empty();
                read_anew |= replaced;
            }
        }
        let mut carried = HashSet::new();
        if (read_anew || aliases_changed) && !cache.is_empty() {
            if is_parent {
                dirty_parent_all = true;
            }
            entries_changed = true;
            // Reused rows must belong to the exact source in this context, at
            // their current key. A duplicate ID's alias may have disappeared.
            // A new connection reads what was on screen again, and a message
            // that says the same goes on as it was prepared.
            let current: HashSet<_> = items.iter().map(Arc::as_ptr).collect();
            let read_again: HashMap<&str, &Arc<chat::Item>> = if read_anew {
                items
                    .iter()
                    .map(|item| (row_cache_key(aliases, item), item))
                    .collect()
            } else {
                HashMap::new()
            };
            cache.retain(|key, cached| {
                let listed = cached
                    .item
                    .as_ref()
                    .is_some_and(|item| current.contains(&Arc::as_ptr(item)));
                if !listed
                    && cached.reader_context == context
                    && let Some(&read) = read_again.get(key.as_str())
                    && !failure::diagnostic_item(provider, read)
                    && cached.take_up(read)
                {
                    carried.insert(key.clone());
                    return true;
                }
                if read_anew && (cached.reader_context != context || !listed) {
                    return false;
                }
                cached.item.as_ref().is_some_and(|item| {
                    key == row_cache_key(aliases, item) && (key == &item.id || listed)
                })
            });
        }
        presentation_changed |= read_anew;
        let newest = items.len().wrapping_sub(1);
        let start = resume.unwrap_or(0).min(items.len());
        let end = resume.map_or(items.len(), |_| start.saturating_add(128).min(items.len()));
        let mut stopped = false;
        // Admit the rows the reader sees first ahead of the rest, those then
        // from the newest item back: the streaming answer and the rows a
        // reader at the latest edge sees come next, and admission that runs
        // out leaves the oldest history waiting. The cursor stores the
        // newest-back position; the rows seen first lead every pass, and
        // are cheap to pass over once staged.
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
                    cached.figures = self.figures.shared(false).finished(key, item.at);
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
                    cached.figures = self
                        .figures
                        .shared(context.is_some())
                        .finished(key, item.at);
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
                    cached.figures = self
                        .figures
                        .shared(context.is_some())
                        .finished(key, item.at);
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
                    entries_changed = true;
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
                    // of it until the worker finishes. So it is where only
                    // the definitions of its links are read again.
                    let superseded = current
                        .filter(|cached| !cached.placeholder)
                        .and_then(|cached| cached.item.as_ref())
                        .is_some_and(|previous| self.logical_prose.supersedes(previous, item))
                        || current.is_some_and(|cached| {
                            carried.contains(key) && cached.prose_start == prose_start
                        });
                    if replaced && !exact && !proven_from_cache && !superseded {
                        // A step that printed more, or ended, shows what it
                        // had until the worker finishes, so its texts keep
                        // their colours and places.
                        let same_call = current.is_some_and(|cached| {
                            cached.reader_context == context
                                && matching_context(cached)
                                && cached.shows_call_of(item)
                        });
                        if same_call {
                            cache.get_mut(key).unwrap().revision = CachedItem::next_revision();
                        } else {
                            let replacement = CachedItem::preparing_replacement(
                                item,
                                theme,
                                cache
                                    .get(key)
                                    .filter(|cached| cached.reader_context == context),
                            );
                            cache.insert(key.to_owned(), replacement);
                        }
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
                    entries_changed |= !cached.preparing || report_reveal;
                    cached.preparing = true;
                    if report {
                        cached.report_expanded = Some(true);
                        // A newly opened report has no authorized parsed body
                        // until the admitted worker returns its exact DTO.
                        cached.placeholder |= report_reveal;
                    }
                    cached.reader_memory = self.scroll_memory.clone();
                    cached.figures = self
                        .figures
                        .shared(context.is_some())
                        .finished(key, item.at);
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
                cached.figures = self
                    .figures
                    .shared(context.is_some())
                    .finished(key, item.at);
                cached.reader_context.clone_from(&context);
                if is_picture(&item.content) {
                    // Snapshot items are immutable. A retained Arc makes the
                    // common unchanged-item check constant-time; compare image
                    // content only when a replacement Arc arrives. Tail tokens
                    // alone can collide for different same-length image paths.
                    image_changed = cached.image_item.as_ref().is_none_or(|previous| {
                        !Arc::ptr_eq(previous, item) && previous.content != item.content
                    });
                    if !image_changed
                        && cached
                            .image_item
                            .as_ref()
                            .is_none_or(|previous| !Arc::ptr_eq(previous, item))
                    {
                        cached.image_item = Some(item.clone());
                        entries_changed = true;
                    }
                }
                let unchanged = cached.item.as_ref().is_some_and(|previous| {
                    Arc::ptr_eq(previous, item) || previous.content == item.content
                });
                if unchanged {
                    if cached
                        .item
                        .as_ref()
                        .is_none_or(|previous| !Arc::ptr_eq(previous, item))
                    {
                        cached.item = Some(item.clone());
                        entries_changed = true;
                    }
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
            cached.figures = self
                .figures
                .shared(context.is_some())
                .finished(key, item.at);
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
            // Rows are marked dirty only for the state their stamp names.
            if entries_changed || !dirty_parent_items.is_empty() {
                self.cache.restamp();
            }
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
    pub(in crate::app) fn settle_streaming_answer(&mut self) {
        /// Streamed publications parse in under a millisecond at the 95th
        /// percentile, and a frame of the transcript costs about 3 ms.
        const BUDGET: Duration = Duration::from_millis(2);
        /// Shared synchronous settle cap across concurrent visible streaming
        /// chats within a single frame-sized burst so K visible chats do not
        /// stack `2ms * K` UI-thread stalls.
        const BURST_WINDOW: Duration = Duration::from_millis(16);
        const BURST_CAP: Duration = Duration::from_millis(3);
        // Only a chat on screen parses, as only it has subscriptions.
        if self.presents() && self.visible.load(Ordering::Relaxed) {
            let now = Instant::now();
            let (window_start, spent) = SETTLE_BURST.with(|cell| match cell.get() {
                Some((start, spent)) if now.saturating_duration_since(start) < BURST_WINDOW => {
                    (start, spent)
                }
                _ => (now, Duration::ZERO),
            });
            let budget = BUDGET.min(BURST_CAP.saturating_sub(spent));
            let finished = self.preparation.settle_staged(budget);
            let elapsed = now.elapsed();
            SETTLE_BURST.with(|cell| {
                cell.set(Some((window_start, spent.saturating_add(elapsed))));
            });
            self.install(finished);
        }
    }

    /// Install the messages the reader sees first in the update that brings
    /// a conversation into view, so that its first frame shows them. Without
    /// them it would show an empty pane, which costs the window more than most
    /// of these waits, and they would only come with a later frame. That holds
    /// for each of several panes that come into view together, so each has its
    /// own wait.
    pub(in crate::app) fn settle_opening(&mut self) {
        /// About a frame. A screen of messages takes two parsers a few
        /// milliseconds; what takes longer arrives as it would have.
        const BUDGET: Duration = Duration::from_millis(8);
        self.settle_opening_within(BUDGET);
    }

    pub(super) fn settle_opening_within(&mut self, budget: Duration) {
        let until = Instant::now() + budget;
        while self.first_rows_pending() {
            let left = until.saturating_duration_since(Instant::now());
            if left.is_zero() {
                return;
            }
            let finished = self.preparation.settle_opening(left);
            if finished.is_empty() {
                return;
            }
            self.install(finished);
        }
    }

    /// Draws an opened step in the colours a worker read, wherever the step is
    /// now: the reader may have gone to a subagent's conversation or left it.
    pub(super) fn detail_coloured(&mut self, key: &str, coloured: &[tool_text::Coloured]) {
        let mut waited = false;
        for cache in std::iter::once(&mut self.child_cache)
            .chain(self.kept_children.iter_mut().map(|child| &mut child.cache))
        {
            waited |= cache
                .get_mut(key)
                .is_some_and(|cached| cached.take_colours(coloured));
        }
        if self.cache.contains_key(key) {
            self.ensure_cache_synced();
            if self
                .cache
                .edit()
                .get_mut(key)
                .is_some_and(|cached| cached.take_colours(coloured))
            {
                waited = true;
                let mut dirty = self.dirty_transcript_items.borrow_mut();
                for (index, item) in self.snapshot.items.iter().enumerate() {
                    if row_cache_key(&self.parent_cache_keys, item) == key {
                        dirty.mark_item(index);
                    }
                }
            }
            self.mark_cache_synced();
        }
        if waited {
            self.presentation_revision = self.presentation_revision.wrapping_add(1);
        }
    }

    /// Steps still waiting for their colours read them as they are next
    /// drawn, because the worker's answer will not find this runtime.
    fn end_colour_waits(&mut self) {
        let waiting: HashSet<String> = std::iter::once(&*self.cache)
            .chain(std::iter::once(&self.child_cache))
            .chain(self.kept_children.iter().map(|child| &child.cache))
            .flatten()
            .filter(|(_, cached)| cached.awaits_colours())
            .map(|(key, _)| key.clone())
            .collect();
        for key in waiting {
            self.detail_coloured(&key, &[]);
        }
    }

    /// Installs the messages that finished parsing since the window last came
    /// for them, all in this update.
    pub(in crate::app) fn install_prepared(&mut self) {
        let finished = self.preparation.take_finished();
        self.install(finished);
    }

    pub(super) fn install(&mut self, finished: Vec<preparation::Output>) {
        if finished.is_empty() {
            return;
        }
        if !self.presents() {
            for output in finished {
                self.preparation.unclaim(&output.id, output.run);
            }
            return;
        }
        // Observe any replacement already published by the client before
        // validating the worker lineage; provider and UI events may interleave.
        self.refresh_if_published();
        let is_parent = self.selected_subagent.is_none();
        if is_parent {
            self.ensure_cache_synced();
        }
        let labels = self.pull_request_labels.clone();
        // The rows that are to be drawn anew.
        let mut changed = HashSet::new();
        let (mut installed, mut relabelled, mut regroup) = (false, false, false);
        for preparation::Output { id, run, ready, .. } in finished {
            let Some(prepared) = self.preparation.accept(self.target, &id, run, ready) else {
                continue;
            };
            let Some(cached) = self.presentation_cache().get(&id) else {
                prepared.discard();
                continue;
            };
            let managed = self.preparation.contains(&id);
            let expanded =
                self.row_expanded(prepared.item()) || self.shows_folded_report(prepared.item());
            if cached.diagnostic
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
                changed.insert(id);
                continue;
            }
            let cached = self
                .presentation_cache_mut()
                .get_mut(&id)
                .expect("the cached message");
            regroup |= cached.coordination.is_some() || prepared.is_coordination();
            let parsed_with = prepared.labels().clone();
            prepared.install(cached, managed, expanded);
            installed = true;
            // The labels changed while it was being prepared.
            let stale = !Arc::ptr_eq(&parsed_with, &labels)
                && cached
                    .pull_request_links
                    .iter()
                    .any(|key| !parsed_with.reads_alike(&labels, key));
            if stale && cached.relabel() {
                self.preparation.forget(&id);
                relabelled = true;
            }
            changed.insert(id);
        }
        if changed.is_empty() {
            return;
        }
        if is_parent {
            let mut dirty = self.dirty_transcript_items.borrow_mut();
            let mut found = HashSet::new();
            for (index, item) in self.snapshot.items.iter().enumerate() {
                let key = row_cache_key(&self.parent_cache_keys, item);
                if changed.contains(key) {
                    dirty.mark_item(index);
                    found.insert(key);
                }
            }
            if found.len() < changed.len() {
                dirty.mark_all();
            }
            drop(dirty);
            self.mark_cache_synced();
        }
        if relabelled {
            self.prepare_again();
        }
        self.resume_preparation();
        if !installed {
            return;
        }
        if regroup && is_parent {
            self.regroup();
        }
        self.presentation_revision = self.presentation_revision.wrapping_add(1);
        self.find_navigation.changed_document();
        self.refresh_find();
        images::sync_answer_viewer(self);
    }
}
