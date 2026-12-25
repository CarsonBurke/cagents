use super::*;
use crate::editor_history::Excerpt;

/// A file's text, apart from the byte order mark it may begin with.
pub(super) fn split_mark(mut text: String) -> (&'static str, String) {
    use crate::editor::BYTE_ORDER_MARK;
    if !text.starts_with(BYTE_ORDER_MARK) {
        return ("", text);
    }
    text.drain(..BYTE_ORDER_MARK.len());
    (BYTE_ORDER_MARK, text)
}

impl EditorDocument {
    /// Whether the buffer is written as prose, Markdown or plain text, which
    /// [`crate::settings::EditorWrap::prose`] wraps.
    pub(super) fn is_prose(&self) -> bool {
        self.markdown || matches!(self.syntax_token().as_str(), "txt" | "text")
    }

    pub(super) fn durability_warning(&self) -> Option<&str> {
        // Cleanup resolution does not qualify the earlier disk durability.
        // Keep the warning visible until Reload or a successful Save does.
        self.durability_warning.as_deref()
    }
    pub(super) fn new(
        path: PathBuf,
        source: PathBuf,
        text: String,
        disk_hash: blake3::Hash,
        markdown: bool,
    ) -> Self {
        let (mark, text) = split_mark(text);
        let content = text_editor::Content::with_text(&text);
        let saved_snapshot = content.text_snapshot();
        // The load inferred a nameless buffer's language from this same text,
        // so it is current until the first edit.
        let language = if language::markdown_by_name(&source).is_some() {
            LanguageSource::Name
        } else {
            LanguageSource::Content { stale: false }
        };
        // The load warmed the grammar for a buffer whose content decides
        // (see `FileRead::may_be_markdown`), and the shared cache keeps it for
        // a while after, so joining it here takes no load.
        let markdown_grammar =
            (language != LanguageSource::Name).then(crate::diff_view::syntax_lease);
        let file_basis = Basis::read(disk_hash);
        let mut history = History::default();
        history.set_basis(file_basis.clone());
        Self {
            path,
            source,
            content,
            mark,
            saved_snapshot,
            saved_text: text,
            saved_history_revision: 0,
            disk_hash,
            local_history_revision: None,
            device_revision: None,
            device_unconfirmed: Vec::new(),
            markdown,
            language,
            _markdown_grammar: markdown_grammar,
            #[cfg(any(test, feature = "test-support"))]
            inferences: 0,
            // Source editing does not consume the preview AST. Parse only
            // when preview is first mounted, alongside its text snapshot.
            markdown_items: Arc::default(),
            markdown_item_lines: Arc::default(),
            markdown_stale: true,
            fences: crate::code_fence::Fences::default(),
            preview_text: String::new(),
            preview_generation: preview_find::next_generation(),
            diagrams: HashMap::new(),
            diagram_pending: None,
            diagram_cancel: None,
            diagram_dark: cosmic::theme::is_dark(),
            diagram_tone_generation: 0,
            dirty: false,
            revision: 0,
            lsp_version: 1,
            active_save: None,
            conflict: false,
            disk_version: None,
            disk_problem: None,
            file_basis,
            unsaved_copy: Default::default(),
            left_link: false,
            write_protection: WriteProtection::default(),
            executable: 0,
            error: None,
            error_from_document_watch: false,
            durability_warning: None,
            cleanup_recovery: None,
            history,
            #[cfg(any(test, feature = "test-support"))]
            history_time: None,
            editorconfig: crate::editor_indent::EditorConfig::default(),
            detected_indentation: None,
            indentation_read: false,
            auto_close: false,
            closers: Default::default(),
            matched_brackets: Default::default(),
        }
    }

    /// `text`, which the buffer holds or held, as the file has it.
    pub(super) fn as_written(&self, text: &str) -> String {
        [self.mark, text].concat()
    }

    /// `text`, as [`Self::as_written`] gave it, as the buffer has it.
    pub(super) fn as_edited<'t>(&self, text: &'t str) -> &'t str {
        text.strip_prefix(self.mark).unwrap_or(text)
    }

    /// Takes `text`, just read from the file, as the saved text.
    fn take_saved_text(&mut self, text: String) {
        (self.mark, self.saved_text) = split_mark(text);
    }

    pub(super) fn note_document_watch_error(&mut self, error: String) {
        self.conflict = true;
        // Whatever was read before no longer describes the file.
        self.disk_version = None;
        self.disk_problem = None;
        // An observation must not replace a newer Save failure.
        if self.error.is_none() || self.error_from_document_watch {
            self.error = Some(error);
            self.error_from_document_watch = true;
        }
    }

    /// Records that the file cannot be read as this buffer's text any more,
    /// which keeps the buffer until it can or the reader saves it.
    pub(super) fn note_disk_problem(&mut self, problem: DiskProblem) {
        self.note_document_watch_error(problem.detail(self));
        self.disk_problem = Some(problem);
    }

    /// Whether the buffer's file may be gone, so that saving creates it.
    pub(super) fn deleted_on_disk(&self) -> bool {
        matches!(
            self.disk_problem,
            Some(DiskProblem::Deleted | DiskProblem::Relinked { opens: false })
        )
    }

    pub(super) fn clear_document_watch_error(&mut self) {
        self.disk_problem = None;
        if self.error_from_document_watch {
            self.conflict = false;
            self.error = None;
            self.error_from_document_watch = false;
        }
        // The file is back to the bytes the buffer was loaded from. An
        // undone reload left those bytes on disk on purpose, and its choice
        // stays open.
        if !self
            .disk_version
            .as_ref()
            .is_some_and(DiskVersion::is_baseline)
        {
            self.disk_version = None;
        }
        // The file being back settles nothing about edits of an older one.
        if let Some(origin) = self.older_than_file() {
            self.ask_about(origin);
        }
    }

    pub(super) fn disk_revision(&self) -> DiskRevision {
        DiskRevision {
            source: self.source.clone(),
            content_hash: self.disk_hash,
            file_revision: self.local_history_revision.or(self.device_revision),
        }
    }

    /// Undo addresses native lines. Equal saved bytes can split differently
    /// on reopening, for example adjacent LF and CR inserted in separate edits.
    pub(super) fn history_line_layout(&self) -> blake3::Hash {
        let mut hash = blake3::Hasher::new();
        let count = self.content.line_count();
        for index in 0..count {
            self.content.with_line(index, |text, ending| {
                hash.update(&text.len().to_le_bytes());
                hash.update(&[ending as u8]);
            });
        }
        hash.finalize()
    }

    /// A document that is its own file, which is every fixture that is not
    /// about links.
    #[cfg(any(test, feature = "test-support"))]
    pub(super) fn unlinked(
        path: PathBuf,
        text: String,
        disk_hash: blake3::Hash,
        markdown: bool,
    ) -> Self {
        Self::new(path.clone(), path, text, disk_hash, markdown)
    }

    /// Applies one editor action and brings the derived state with it,
    /// answering whether the text changed and how to tell the server.
    ///
    /// Deliberately does *not* serialize the buffer.
    /// [`text_editor::Content::text`] walks every line into a fresh `String`,
    /// and a file is allowed to be 8 MiB, so answering "is this dirty?" that
    /// way copies megabytes per keystroke on the COSMIC update thread.
    /// Dirtiness is decided from the byte length first and Markdown is
    /// re-parsed at a debounce boundary instead.
    pub(super) fn apply(&mut self, action: text_editor::Action) -> Applied {
        match action {
            text_editor::Action::Edit(edit) => {
                self.settle_closers();
                if let Some(applied) = self
                    .apply_paired(&edit)
                    .or_else(|| self.apply_indentation(&edit))
                {
                    return applied;
                }
                let edit = match edit {
                    text_editor::Edit::Paste(text) => {
                        let line = ordered(self.content.selected_cursor()).0.line;
                        text_editor::Edit::Paste(match self.with_buffer_endings(line, &text) {
                            Cow::Borrowed(_) => text,
                            Cow::Owned(text) => Arc::new(text),
                        })
                    }
                    edit => edit,
                };
                let kind = edit_kind(&edit, self.content.cursor());
                let trailing_cr = trailing_carriage_return(&self.content).is_some();
                let Some(recorded) = self.content.perform_edit(edit) else {
                    return Applied::Unchanged;
                };
                // A final bare `\r` is a byte the protocol does not count, and
                // `protocol_edit` measures against the edited buffer only; while
                // either side ends in one, the server gets the whole document.
                let protocol = if trailing_cr || trailing_carriage_return(&self.content).is_some() {
                    None
                } else {
                    protocol_edit(&self.content, &recorded.change)
                };
                let now = self.now();
                self.history.record(
                    recorded.change,
                    kind,
                    recorded.before,
                    self.content.cursor(),
                    now,
                );
                self.text_changed();
                Applied::Changed(protocol)
            }
            // Scrolling is only looking; everything else moves the caret or
            // the selection, and typing resumed from there is a new step.
            text_editor::Action::Scroll { .. } => {
                self.content.perform(action);
                Applied::Unchanged
            }
            action => {
                self.history.seal();
                self.content.perform(action);
                Applied::Unchanged
            }
        }
    }

    /// The time an edit is recorded at.
    pub(super) fn now(&self) -> Instant {
        let now = Instant::now();
        #[cfg(any(test, feature = "test-support"))]
        let now = self.history_time.unwrap_or(now);
        now
    }

    pub(super) fn set_editorconfig(&mut self, config: crate::editor_indent::EditorConfig) {
        self.editorconfig = config;
    }

    /// The indentation one level adds in this buffer.
    ///
    /// The lines are read, up to [`crate::editor_indent::DETECTION_LINES`]
    /// of them, only when the EditorConfig leaves the answer open, and only
    /// once: when they show none, later calls read just the lines around the
    /// caret, so a flat file costs a few dozen lines per Tab or Enter.
    ///
    /// Where the language needs tabs, only the EditorConfig says otherwise:
    /// a Makefile's lines may show just the spaces its lists are aligned with.
    pub(super) fn indentation(&mut self) -> crate::editor_indent::Indentation {
        use crate::editor_indent::{DETECTION_LINES, Detector, Indentation, Style};
        /// The lines either side of the caret read once the whole buffer
        /// showed no indentation.
        const NEARBY_LINES: usize = 32;
        let mut config = self.editorconfig;
        if config.style.is_none() && self.indent_syntax().needs_tabs {
            config.style = Some(Style::Tabs);
        }
        if !config.decides() && self.detected_indentation.is_none() {
            let count = self.content.line_count();
            let lines = if self.indentation_read {
                let caret = self.content.cursor().position.line;
                caret.saturating_sub(NEARBY_LINES)..(caret + NEARBY_LINES + 1).min(count)
            } else {
                0..count.min(DETECTION_LINES)
            };
            self.indentation_read = true;
            let mut detector = Detector::default();
            for index in lines {
                self.content.with_line(index, |line, _| detector.push(line));
            }
            self.detected_indentation = detector.finish();
        }
        Indentation::resolve(config, self.detected_indentation)
    }

    /// Lets the next edit read the lines for their indentation again, after
    /// the buffer was replaced.
    pub(super) fn forget_indentation(&mut self) {
        self.detected_indentation = None;
        self.indentation_read = false;
    }

    /// What brackets and colons mean in this buffer's language.
    pub(super) fn indent_syntax(&self) -> crate::editor_indent::Syntax {
        crate::editor_indent::Syntax::for_token(&self.syntax_token())
    }

    /// Performs the edits that follow the buffer's indentation: Tab,
    /// Shift+Tab, Enter, and a closing bracket typed into a line's
    /// indentation. `None` leaves `edit` to the native editor.
    pub(super) fn apply_indentation(&mut self, edit: &text_editor::Edit) -> Option<Applied> {
        match edit {
            text_editor::Edit::Indent => Some(self.shift_lines(false)),
            text_editor::Edit::Unindent => Some(self.shift_lines(true)),
            text_editor::Edit::Enter => self.break_line(),
            text_editor::Edit::Insert(character) if crate::editor_indent::is_closer(*character) => {
                self.close_bracket(*character)
            }
            _ => None,
        }
    }

    /// `text`, about to be put in at `line`, with its line breaks written the
    /// way the lines around `line` end: a file written with CRLF stays one,
    /// whatever wrote the text. Where no line around ends in LF or CRLF,
    /// `text` is taken as it is.
    pub(super) fn with_buffer_endings<'t>(&self, line: usize, text: &'t str) -> Cow<'t, str> {
        use text_editor::LineEnding;
        if !text.contains('\n') {
            return Cow::Borrowed(text);
        }
        // The last line has no ending of its own, so the one above it speaks
        // for it.
        let last = self.content.line_count().saturating_sub(1);
        let ending = |index| {
            self.content
                .with_line(index, |_, ending| ending)
                .filter(|ending| {
                    index < last && matches!(ending, LineEnding::Lf | LineEnding::CrLf)
                })
        };
        let ending = ending(line).or_else(|| line.checked_sub(1).and_then(ending));
        let has_crlf = text.contains("\r\n");
        match ending {
            Some(LineEnding::CrLf) => Cow::Owned(text.replace("\r\n", "\n").replace('\n', "\r\n")),
            Some(_) if has_crlf => Cow::Owned(text.replace("\r\n", "\n")),
            _ => Cow::Borrowed(text),
        }
    }

    /// Replaces `start..end` with `text` and measures the change for the
    /// history and the language server.
    pub(super) fn replace_measured(
        &mut self,
        start: text_editor::Position,
        end: text_editor::Position,
        text: &str,
    ) -> Option<(TextChange, Option<LspTextEdit>)> {
        let trailing_cr = trailing_carriage_return(&self.content).is_some();
        let change = self.content.replace_range_recorded(start, end, text)?;
        let protocol = if trailing_cr || trailing_carriage_return(&self.content).is_some() {
            None
        } else {
            protocol_edit(&self.content, &change)
        };
        Some((change, protocol))
    }

    /// Puts `text` in place of `start..end` with its own line breaks, whatever
    /// the lines around it end in, as one undo step.
    pub(super) fn restore(
        &mut self,
        start: text_editor::Position,
        end: text_editor::Position,
        text: &str,
    ) -> Applied {
        self.settle_closers();
        let before = self.content.selected_cursor();
        let Some((change, protocol)) = self.replace_measured(start, end, text) else {
            return Applied::Unchanged;
        };
        let now = self.now();
        self.history
            .record(change, EditKind::Other, before, self.content.cursor(), now);
        self.text_changed();
        Applied::Changed(protocol)
    }

    /// Records one typed change that left the caret at `caret`.
    pub(super) fn finish_typed(
        &mut self,
        (change, protocol): (TextChange, Option<LspTextEdit>),
        before: text_editor::Cursor,
        caret: text_editor::Position,
    ) -> Applied {
        self.content.set_cursor(text_editor::Cursor {
            position: caret,
            selection: None,
        });
        let now = self.now();
        self.history
            .record(change, EditKind::Insert, before, self.content.cursor(), now);
        self.text_changed();
        Applied::Changed(protocol)
    }

    /// Tab and Shift+Tab.
    ///
    /// Over a selection of several lines, or of one whole line, every line
    /// it touches moves by one level: one replacement, so one undo step and
    /// one protocol edit however many lines. Otherwise Tab indents at the
    /// caret, replacing any selection, and Shift+Tab outdents the caret's
    /// line. The caret and the selection stay on the text they were on.
    pub(super) fn shift_lines(&mut self, outdent: bool) -> Applied {
        let before = self.content.selected_cursor();
        let (start, end) = ordered(before);
        let indentation = self.indentation();
        // A selection of one whole line, as a triple click makes, shifts the
        // line rather than being replaced by the indentation.
        let whole_line = start != end
            && start.column == 0
            && self
                .content
                .with_line(end.line, |line, _| {
                    !line.is_empty() && end.column == line.len()
                })
                .unwrap_or(false);
        if !outdent && start.line == end.line && !whole_line {
            let Some(text) = self.content.with_line(start.line, |line, _| {
                indentation.insertion(line.get(..start.column).unwrap_or(line))
            }) else {
                return Applied::Unchanged;
            };
            let Some(measured) = self.replace_measured(start, end, &text) else {
                return Applied::Unchanged;
            };
            let caret = text_editor::Position {
                line: start.line,
                column: start.column + text.len(),
            };
            return self.finish_typed(measured, before, caret);
        }
        // A selection ending at the start of a line does not take that line.
        let last = if end.line > start.line && end.column == 0 {
            end.line - 1
        } else {
            end.line
        };
        let unit = indentation.unit();
        let mut change = TextChange {
            start: text_editor::Position {
                line: start.line,
                column: 0,
            },
            removed: String::new(),
            inserted: String::new(),
            removed_breaks: Vec::new(),
            inserted_breaks: Vec::new(),
        };
        // The columns each line moved by, from `start.line`.
        let mut widths = Vec::with_capacity(last - start.line + 1);
        for index in start.line..=last {
            let read = self.content.with_line(index, |line, ending| {
                let width = if outdent {
                    indentation.outdent_len(line)
                } else if line.is_empty() {
                    0
                } else {
                    unit.len()
                };
                change.removed.push_str(line);
                if outdent {
                    change.inserted.push_str(&line[width..]);
                } else {
                    if width > 0 {
                        change.inserted.push_str(&unit);
                    }
                    change.inserted.push_str(line);
                }
                // The lines' own endings, kept as they are.
                if index < last {
                    let ending = if ending == text_editor::LineEnding::None {
                        text_editor::LineEnding::default()
                    } else {
                        ending
                    };
                    change.removed.push_str(ending.as_str());
                    change.removed_breaks.push(change.removed.len());
                    change.inserted.push_str(ending.as_str());
                    change.inserted_breaks.push(change.inserted.len());
                }
                width
            });
            let Some(width) = read else {
                break;
            };
            widths.push(width);
        }
        if widths.iter().all(|width| *width == 0) {
            // Nothing to shift; the selection is as it was.
            return Applied::Unchanged;
        }
        let mut tracked = ProtocolTracked {
            content: &mut self.content,
            edits: Vec::with_capacity(1),
        };
        if !tracked.replace(
            change.start,
            &change.removed,
            &change.inserted,
            &change.inserted_breaks,
        ) {
            return Applied::Unchanged;
        }
        let protocol = tracked.edits.pop().flatten();
        let shift = |position: text_editor::Position| {
            let Some(&width) = position
                .line
                .checked_sub(start.line)
                .and_then(|offset| widths.get(offset))
            else {
                return position;
            };
            text_editor::Position {
                line: position.line,
                column: if outdent {
                    position.column.saturating_sub(width)
                } else if position.column > 0 {
                    position.column + width
                } else {
                    // A selection from a line's start keeps the whole line.
                    0
                },
            }
        };
        self.content.set_cursor(text_editor::Cursor {
            position: shift(before.position),
            selection: before.selection.map(shift),
        });
        let now = self.now();
        self.history
            .record_group(vec![change], before, self.content.cursor(), now);
        self.text_changed();
        Applied::Changed(protocol)
    }

    /// Enter: the new line keeps the indentation, one level deeper after an
    /// opening bracket. See [`crate::editor_indent::line_break`].
    pub(super) fn break_line(&mut self) -> Option<Applied> {
        let before = self.content.selected_cursor();
        let (start, end) = ordered(before);
        let indentation = self.indentation();
        let syntax = self.indent_syntax();
        // Text moved to the new line starts at the new indentation, so the
        // whitespace it had after the caret goes; Enter within a line's
        // indentation moves the line down as it is.
        let within_indentation = self.content.with_line(start.line, |line, _| {
            line.get(..start.column)
                .map(|before| before.bytes().all(|byte| matches!(byte, b' ' | b'\t')))
        })??;
        let (next, end) = self.content.with_line(end.line, |line, _| {
            let after = line.get(end.column..)?;
            let rest = if within_indentation {
                after
            } else {
                after.trim_start_matches([' ', '\t'])
            };
            Some((
                rest.chars().next().map(String::from).unwrap_or_default(),
                text_editor::Position {
                    line: end.line,
                    column: end.column + after.len() - rest.len(),
                },
            ))
        })??;
        let plan = self.content.with_line(start.line, |line, _| {
            line.get(..start.column)
                .map(|before| crate::editor_indent::line_break(before, &next, indentation, syntax))
        })??;
        let from = text_editor::Position {
            line: start.line,
            column: plan.keep,
        };
        let inserted = self.with_buffer_endings(start.line, &plan.inserted);
        let measured = self.replace_measured(from, end, &inserted)?;
        let caret = text_editor::Position {
            line: start.line + 1,
            column: plan.caret - 1,
        };
        Some(self.finish_typed(measured, before, caret))
    }

    /// A closing bracket typed on a line of nothing but indentation moves the
    /// line back to the indentation of the line holding the bracket it
    /// closes; without one found, the bracket is only typed.
    ///
    /// The history keeps the move apart from the typing, so one undo puts
    /// the bracket back where it was typed.
    pub(super) fn close_bracket(&mut self, closer: char) -> Option<Applied> {
        use crate::editor_indent::{BRACKET_SCAN_LINES, BracketScan, closing_indent};
        let before = self.content.selected_cursor();
        if before.selection.is_some() {
            return None;
        }
        let at = before.position;
        let blank = |text: &str| text.bytes().all(|byte| matches!(byte, b' ' | b'\t'));
        let typed = self.content.with_line(at.line, |line, _| {
            line.get(..at.column)
                .zip(line.get(at.column..))
                .filter(|(typed, rest)| !typed.is_empty() && blank(typed) && blank(rest))
                .map(|(typed, _)| typed.to_owned())
        })??;
        let mut scan = BracketScan::new(closer, self.indent_syntax())?;
        let matching = (0..at.line)
            .rev()
            .take(BRACKET_SCAN_LINES)
            .find_map(|index| {
                self.content
                    .with_line(index, |line, _| scan.line(line).map(str::to_owned))
                    .flatten()
            })?;
        let target = closing_indent(&typed, &matching)?.to_owned();
        let line_start = text_editor::Position {
            line: at.line,
            column: 0,
        };
        let (_, protocol) = self.replace_measured(line_start, at, &format!("{target}{closer}"))?;
        let typed_closer = TextChange {
            start: at,
            removed: String::new(),
            inserted: closer.to_string(),
            removed_breaks: Vec::new(),
            inserted_breaks: Vec::new(),
        };
        let moved = TextChange {
            start: line_start,
            removed: typed.clone(),
            inserted: target.clone(),
            removed_breaks: Vec::new(),
            inserted_breaks: Vec::new(),
        };
        let caret = |column| text_editor::Cursor {
            position: text_editor::Position {
                line: at.line,
                column,
            },
            selection: None,
        };
        let after_typing = caret(at.column + closer.len_utf8());
        let after_move = caret(target.len() + closer.len_utf8());
        self.content.set_cursor(after_move);
        let now = self.now();
        self.history
            .record(typed_closer, EditKind::Insert, before, after_typing, now);
        self.history
            .record(moved, EditKind::Other, after_typing, after_move, now);
        self.text_changed();
        Some(Applied::Changed(protocol))
    }

    /// Brings the derived state up to date after the text changed.
    pub(super) fn text_changed(&mut self) {
        self.revision = self.revision.wrapping_add(1).max(1);
        self.refresh_dirty();
        self.content_invalidated();
    }

    /// Marks everything derived from the whole text as needing a fresh read:
    /// the preview's parse and, for a buffer its name does not type, its
    /// language. Both are read at the edit debounce, never per keystroke.
    pub(super) fn content_invalidated(&mut self) {
        self.markdown_stale = true;
        if let LanguageSource::Content { stale } = &mut self.language {
            *stale = true;
        }
        if let Some(cancel) = &self.diagram_cancel {
            cancel.0.cancel();
        }
    }

    pub(super) fn refresh_dirty(&mut self) {
        // Signature inequality is constant-time on ordinary edits. Only a
        // possible return to the saved bytes pays for exact equality.
        self.dirty = self.history.revision() != self.saved_history_revision
            && !self.content.text_snapshot().same_text(&self.saved_snapshot);
        if !self.dirty {
            self.hold_saved_text();
        }
        self.settle_unsaved_copy();
    }

    /// The buffer holds the saved text, however it came to.
    fn hold_saved_text(&mut self) {
        // Adopting a revision ends the typing step, which a save landing
        // under it must not.
        if self.history.revision() != self.saved_history_revision {
            self.history.adopt_revision(self.saved_history_revision);
        }
        self.dirty = false;
        // Edits from here are made from the file, even if this text was
        // arrived at by editing older text.
        if self.made_from_older().is_some() {
            self.history.set_basis(self.file_basis.clone());
        }
        self.settle_question();
    }

    /// Withdraws a question about the buffer's text and the file as last
    /// read, once the one is no longer older than the other.
    fn settle_question(&mut self) {
        if self
            .disk_version
            .as_ref()
            .is_some_and(|version| version.is_baseline() && version.disk_hash == self.disk_hash)
        {
            if self.disk_problem.is_some() {
                // The file still can't be read, which is said on its own.
                self.disk_version = None;
            } else {
                self.resolve_disk_state();
            }
        }
    }

    /// Gives up the copy of the unsaved text once there is none.
    fn settle_unsaved_copy(&mut self) {
        if !self.dirty {
            self.unsaved_copy.clear();
        }
    }

    /// The version the buffer's text was made from, if the file has moved on
    /// from it and the reader has not chosen the text.
    fn made_from_older(&self) -> Option<&Basis> {
        self.history
            .basis()
            .map(Arc::as_ref)
            .filter(|basis| basis.is_older_than(&self.file_basis))
    }

    /// How the buffer came to hold unsaved text older than the file, which
    /// is not saved over it before the reader chooses to.
    pub(super) fn older_than_file(&self) -> Option<DiskVersionOrigin> {
        let basis = self.made_from_older().filter(|_| self.dirty)?;
        Some(if basis.is_recovered() {
            DiskVersionOrigin::Recovered
        } else if basis.is_carried() {
            DiskVersionOrigin::Carried
        } else {
            DiskVersionOrigin::Undone
        })
    }

    /// Whether the reader is only asked about text a window that is gone left
    /// behind: the file is still the one that text was made from.
    pub(super) fn recovered_over_its_own_file(&self) -> bool {
        self.disk_version
            .as_ref()
            .is_some_and(|version| version.origin == DiskVersionOrigin::Recovered)
            && self.older_than_file().is_none()
            && !self.save_was_refused_for_newer()
    }

    /// Whether the last save found the file changed. What it holds now may
    /// not have been read yet.
    pub(super) fn save_was_refused_for_newer(&self) -> bool {
        matches!(
            self.error.as_deref(),
            Some(SAVE_CONFLICT | DEVICE_SAVE_CONFLICT)
        )
    }

    /// The version of the file the buffer's edits were made to, as far as
    /// the reader has not chosen them over a newer one.
    pub(super) fn edited_version(&self) -> blake3::Hash {
        self.made_from_older().map_or(self.disk_hash, Basis::disk)
    }

    /// The file was read, or its last read is now taken account of, and has
    /// the hash `disk_hash`.
    fn file_read(&mut self, disk_hash: blake3::Hash) {
        if self.disk_hash != disk_hash {
            self.disk_hash = disk_hash;
            self.file_basis = Basis::read(disk_hash);
        }
    }

    /// Asks the reader to choose while the buffer is older than the file,
    /// unless they are being asked already.
    pub(super) fn ask_if_older(&mut self) {
        if !self.conflict
            && let Some(origin) = self.older_than_file()
        {
            self.ask_about(origin);
        }
    }

    /// Asks the reader to choose between the buffer and the file as last
    /// read, which differ because of `origin`.
    pub(super) fn ask_about(&mut self, origin: DiskVersionOrigin) {
        self.conflict = true;
        self.disk_version = Some(DiskVersion {
            text: self.as_written(&self.saved_text),
            disk_hash: self.disk_hash,
            device_revision: self.device_revision,
            origin,
        });
    }

    /// Puts text a window that is gone never saved over the file just read,
    /// as edits the reader decides about. Reported like
    /// [`EditorDocument::step_history`].
    pub(super) fn recover_unsaved(
        &mut self,
        recovered: crate::editor::unsaved::Recovered,
    ) -> Vec<Option<LspTextEdit>> {
        // The mark is the file's, which may have lost or gained it since.
        let text = crate::editor::without_byte_order_mark(&recovered.text);
        let edits = self.carry_text_made_from(text, recovered.base, true);
        self.unsaved_copy = crate::editor::unsaved::UnsavedCopy::recovered(recovered);
        self.settle_unsaved_copy();
        if self.dirty {
            self.ask_about(DiskVersionOrigin::Recovered);
        }
        edits
    }

    /// Puts text this file held unsaved before it was reopened over it,
    /// asking about it if the file has changed since. Reported like
    /// [`EditorDocument::step_history`].
    pub(super) fn carry_unsaved(&mut self, unsaved: &UnsavedText) -> Vec<Option<LspTextEdit>> {
        let edits = self.carry_text_made_from(&unsaved.text, unsaved.base, unsaved.recovered);
        self.ask_if_older();
        edits
    }

    /// Puts `text`, made from the version `base` of the file just read, over
    /// a clean buffer.
    fn carry_text_made_from(
        &mut self,
        text: &str,
        base: blake3::Hash,
        recovered: bool,
    ) -> Vec<Option<LspTextEdit>> {
        if base == self.disk_hash {
            return self.carry_text(text);
        }
        let made_from = if recovered {
            Basis::recovered(base)
        } else {
            Basis::carried(base)
        };
        // The file was read after the version the text was made from.
        self.file_basis = Basis::read(self.disk_hash);
        self.history.set_basis(self.file_basis.clone());
        let edits = self.carry_text(text);
        if self.dirty {
            self.history.set_basis(made_from);
        }
        edits
    }

    /// Puts `text` over a clean buffer as one step the user can undo.
    pub(super) fn carry_text(&mut self, text: &str) -> Vec<Option<LspTextEdit>> {
        self.closers = Default::default();
        match self
            .replace_changed_lines(text)
            .or_else(|| self.replace_text_in_place(text, |_, _, cursor, scroll| (cursor, scroll)))
        {
            Some(edits) => {
                self.text_changed();
                edits
            }
            None => {
                self.replace_text(text);
                vec![None]
            }
        }
    }

    /// Steps through the edit history, reporting what changed for the
    /// language server, or `None` when there was nothing to step to.
    ///
    /// Each entry describes one replacement in the order it was applied; an
    /// entry is `None` where the replacement had no protocol range.
    pub(super) fn step_history(&mut self, redo: bool) -> Option<Vec<Option<LspTextEdit>>> {
        self.closers = Default::default();
        let was_older = self.older_than_file().is_some();
        let mut buffer = ProtocolTracked {
            content: &mut self.content,
            edits: Vec::new(),
        };
        let replay = if redo {
            self.history.redo(&mut buffer)
        } else {
            self.history.undo(&mut buffer)
        };
        let edits = buffer.edits;
        match replay {
            Replay::Empty => return None,
            Replay::Applied => {}
            Replay::Diverged => {
                tracing::warn!("editor history no longer matched its buffer and was cleared");
            }
        }
        if !edits.is_empty() {
            self.text_changed();
        }
        if self.older_than_file().is_some() {
            self.ask_if_older();
        } else if was_older {
            // The buffer holds edits of the file again.
            self.settle_question();
        }
        Some(edits)
    }

    /// Returns the buffer to the text last read from or written to disk, as
    /// one step the user can undo.
    ///
    /// Reported like [`EditorDocument::step_history`]. A buffer whose lines
    /// cannot be addressed the way the history needs is rebuilt instead.
    pub(super) fn discard_edits(&mut self) -> Vec<Option<LspTextEdit>> {
        let edits = self.replace_with_saved_text();
        self.hold_saved_text();
        self.settle_unsaved_copy();
        debug_assert!(self.active_save.is_none());
        let problem = self.disk_problem.take();
        self.resolve_disk_state();
        // Going back to the saved text brings no file back.
        if let Some(problem) = problem {
            self.note_disk_problem(problem);
        }
        edits
    }

    /// Makes `text`, just read from disk, the buffer's saved contents and
    /// shows it, as one step the user can undo: undoing it brings back the
    /// text the buffer held, unsaved, against the new file.
    ///
    /// The document keeps its identity, so its language-server session, Find
    /// state and comparisons carry on with the new text. Reported like
    /// [`EditorDocument::step_history`].
    pub(super) fn reload_from_disk(
        &mut self,
        text: String,
        disk_hash: blake3::Hash,
    ) -> Vec<Option<LspTextEdit>> {
        self.closers = Default::default();
        self.take_saved_text(text);
        self.file_read(disk_hash);
        let edits = self.replace_with_saved_text();
        // The file's own lines may now show another indentation.
        self.forget_indentation();
        self.saved_snapshot = self.content.text_snapshot();
        self.saved_history_revision = self.history.revision();
        self.dirty = false;
        self.settle_unsaved_copy();
        self.durability_warning = None;
        self.resolve_disk_state();
        self.history.set_basis(self.file_basis.clone());
        edits
    }

    /// Whether the buffer holds something the file on disk does not, which
    /// a Reload that cannot read the file must not throw away.
    pub(super) fn holds_edits(&self) -> bool {
        self.dirty || self.conflict || self.durability_warning().is_some()
    }

    /// Forgets the disconnected saves that can no longer publish: a
    /// revision never recurs, so only those held to `current`, the file's
    /// version now, still can.
    pub(super) fn settle_unconfirmed(&mut self, current: Option<crate::fs_safety::FileRevision>) {
        self.device_unconfirmed
            .retain(|(held, _)| Some(*held) == current);
    }

    /// Whether the file, now at `revision` with the hash `disk_hash`, holds
    /// a save of this buffer whose answer was lost.
    ///
    /// Such a save lands on the version it was held to and on no other. The
    /// same text at a version after one read since, or after one a later
    /// save was held to, was put back by someone else.
    fn holds_unanswered_save(
        &self,
        disk_hash: blake3::Hash,
        revision: Option<crate::fs_safety::FileRevision>,
    ) -> bool {
        let saves = &self.device_unconfirmed;
        saves.iter().enumerate().any(|(at, (held, text))| {
            *text == disk_hash
                && Some(*held) != revision
                && self
                    .disk_version
                    .as_ref()
                    .is_none_or(|seen| seen.device_revision == Some(*held))
                && saves[at + 1..]
                    .iter()
                    .all(|(later, _)| later == held || Some(*later) == revision)
        })
    }

    /// Makes `text`, which the file holds and the buffer may not, what the
    /// buffer is compared and saved against.
    fn compare_against(
        &mut self,
        text: String,
        device_revision: Option<crate::fs_safety::FileRevision>,
    ) {
        // The snapshot is what tells a later return to these exact bytes,
        // typed or undone, that the buffer is clean.
        self.take_saved_text(text);
        self.saved_snapshot =
            text_editor::Content::<cosmic::Renderer>::with_text(&self.saved_text).text_snapshot();
        self.device_revision = device_revision;
        self.settle_unconfirmed(device_revision);
        // No state in the history is known to hold these bytes, so none may
        // claim to be saved until it is shown to match.
        self.saved_history_revision = self.history.reserve_revision();
    }

    /// Records that the file on disk now holds `text`, which the buffer has
    /// not taken, because it holds unsaved edits or a disk problem the
    /// reader has to see.
    ///
    /// A buffer that already reads exactly `text` is simply in step with the
    /// file again, such as after an agent wrote the same edit, and needs no
    /// choice. Nor does a save of its own whose answer was lost: that is
    /// saved now, and what was typed since is unsaved as after any save.
    pub(super) fn observe_disk(
        &mut self,
        text: String,
        disk_hash: blake3::Hash,
        device_revision: Option<crate::fs_safety::FileRevision>,
    ) {
        if self.durability_warning.is_none()
            && (self.error.is_none() || self.error_from_document_watch || self.conflict)
            && content_matches(&self.content, crate::editor::without_byte_order_mark(&text))
        {
            self.take_saved_text(text);
            self.file_read(disk_hash);
            self.device_revision = device_revision;
            self.settle_unconfirmed(device_revision);
            self.saved_snapshot = self.content.text_snapshot();
            self.saved_history_revision = self.history.revision();
            self.dirty = false;
            self.history.set_basis(self.file_basis.clone());
            self.settle_unsaved_copy();
            self.resolve_disk_state();
            return;
        }
        if self.holds_unanswered_save(disk_hash, device_revision) {
            self.disk_hash = disk_hash;
            self.compare_against(text, device_revision);
            self.refresh_dirty();
            self.resolve_disk_state();
            // Stepped back past the save since: older text again, which must
            // not be saved over the file unasked.
            self.ask_if_older();
            return;
        }
        self.note_document_watch_error(
            "The file changed on disk while it had unsaved edits, which are kept until you choose."
                .into(),
        );
        self.disk_version = Some(DiskVersion {
            text,
            disk_hash,
            device_revision,
            origin: DiskVersionOrigin::Changed,
        });
    }

    /// Keeps the buffer as it is and lets it replace the newer file: the
    /// version on disk becomes the one the buffer is compared and saved
    /// against, so autosave, or the next Save, writes the buffer over it
    /// without another conflict. A later change on disk conflicts again.
    ///
    /// Answers `false` when the newer file has not been read, and so cannot
    /// be the baseline.
    pub(super) fn keep_buffer(&mut self) -> bool {
        let Some(DiskVersion {
            text,
            disk_hash,
            device_revision,
            ..
        }) = self.disk_version.take()
        else {
            return false;
        };
        // Measured once, on the reader's choice, rather than for every disk
        // change.
        self.compare_against(text, device_revision);
        self.file_read(disk_hash);
        if let Some(basis) = self.history.basis() {
            basis.choose_over(&self.file_basis);
        }
        self.refresh_dirty();
        self.resolve_disk_state();
        true
    }

    /// Clears every disk-side condition a reader resolves by choosing which
    /// text the file should hold.
    pub(super) fn resolve_disk_state(&mut self) {
        self.conflict = false;
        self.error = None;
        self.error_from_document_watch = false;
        self.disk_version = None;
        self.disk_problem = None;
    }

    /// Replaces the buffer with [`EditorDocument::saved_text`] as one undo
    /// step, keeping the reader's place.
    ///
    /// The caret and the viewport keep pointing at the same text: lines the
    /// replacement added or removed above them move them by as much, and a
    /// place inside the replaced text keeps its line and column, which is
    /// where an edit in place leaves the same text. A buffer whose lines
    /// cannot be addressed the way the history needs is rebuilt instead,
    /// which is one undo step as well.
    pub(super) fn replace_with_saved_text(&mut self) -> Vec<Option<LspTextEdit>> {
        let text = std::mem::take(&mut self.saved_text);
        let edits = self
            .replace_changed_lines(&text)
            .or_else(|| {
                self.replace_text_in_place(&text, |_, change, cursor, mut scroll| {
                    let (removed_end, inserted_end) = (change.removed_end(), change.inserted_end());
                    if scroll.line > removed_end.line {
                        scroll.line = scroll.line - removed_end.line + inserted_end.line;
                    }
                    (map_cursor_through(cursor, change), scroll)
                })
            })
            .unwrap_or_else(|| {
                self.rebuild(&text, self.whole_text());
                vec![None]
            });
        self.saved_text = text;
        edits
    }

    /// Replaces the buffer with `text` by editing only the lines that
    /// differ, as one undo step, the way a formatter's or an agent's write
    /// is taken in: the caret, the selection and the first visible line
    /// are carried through each change, so a line added above the caret
    /// moves it down by one however far below the caret the file also
    /// changed.
    ///
    /// Answers `None`, with the buffer untouched, where lines cannot be
    /// matched one to one: a bare carriage return splits a native line
    /// where a line diff does not.
    pub(super) fn replace_changed_lines(&mut self, text: &str) -> Option<Vec<Option<LspTextEdit>>> {
        use imara_diff::{Algorithm, Diff, Hunk, InternedInput};
        /// Beyond this many separate changes, neighbours are made as one: the
        /// caret then moves by the lines added above its group.
        const MAX_HUNKS: usize = 1024;
        let current = self.content.text();
        if current == text {
            return Some(Vec::new());
        }
        let paired_returns = |text: &str| {
            !text
                .bytes()
                .zip(text.bytes().skip(1).chain([0]))
                .any(|(byte, next)| byte == b'\r' && next != b'\n')
        };
        if !paired_returns(&current) || !paired_returns(text) {
            return None;
        }
        // Where each line starts: the native lines, one for each, as no
        // carriage return stands alone.
        let line_starts = |text: &str| {
            std::iter::once(0)
                .chain(text.match_indices('\n').map(|(at, _)| at + 1))
                .collect::<Vec<_>>()
        };
        let (mut old_starts, new_starts) = (line_starts(&current), line_starts(text));
        if self.content.line_count() != old_starts.len() {
            return None;
        }
        // Only the lines between those both texts open and close with are
        // diffed, so a change to a large file costs what it changed rather
        // than interning every line on the UI thread.
        let common = current
            .bytes()
            .zip(text.bytes())
            .take_while(|(left, right)| left == right)
            .count();
        // On bytes: the shared run can end inside a character, but a line
        // break never does.
        let start = current.as_bytes()[..common]
            .iter()
            .rposition(|&byte| byte == b'\n')
            .map_or(0, |at| at + 1);
        let tail = current[start..]
            .bytes()
            .rev()
            .zip(text[start..].bytes().rev())
            .take_while(|(left, right)| left == right)
            .count();
        // The shared ending, from just after a break both texts share.
        let shared = &current.as_bytes()[current.len() - tail..];
        let tail = shared
            .iter()
            .position(|&byte| byte == b'\n')
            .map_or(0, |at| tail - at - 1);
        let skipped = old_starts.partition_point(|&line| line < start) as u32;
        let input = InternedInput::new(
            &current[start..current.len() - tail],
            &text[start..text.len() - tail],
        );
        let mut diff = Diff::compute(Algorithm::Histogram, &input);
        diff.postprocess_lines(&input);
        let hunks = diff.hunks().collect::<Vec<_>>();
        if hunks.is_empty() {
            return None;
        }
        let hunks = hunks
            .chunks(hunks.len().div_ceil(MAX_HUNKS))
            .map(|group| {
                let (first, last) = (&group[0], &group[group.len() - 1]);
                Hunk {
                    before: first.before.start..last.before.end,
                    after: first.after.start..last.after.end,
                }
            })
            .collect::<Vec<_>>();
        // The byte a diff line starts at; the last line has no line after it.
        let offset = |starts: &[usize], text: &str, line: u32| {
            starts.get(line as usize).copied().unwrap_or(text.len())
        };
        let position = |at: usize| {
            let line = old_starts.partition_point(|&start| start <= at) - 1;
            text_editor::Position {
                line,
                column: at - old_starts[line],
            }
        };
        // Whether a span may end, or start, at `at`: on a character, and
        // not between the two bytes of a CRLF break.
        let boundary = |text: &str, at: usize| {
            text.is_char_boundary(at)
                && !(at > 0
                    && text.as_bytes()[at - 1] == b'\r'
                    && text.as_bytes().get(at) == Some(&b'\n'))
        };
        let before = self.content.cursor();
        let scroll = self.content.scroll_position();
        let mut after = before;
        let mut top = text_editor::Cursor {
            position: text_editor::Position {
                line: scroll.line,
                column: 0,
            },
            selection: None,
        };
        let mut changes = Vec::with_capacity(hunks.len());
        let mut edits = Vec::with_capacity(hunks.len());
        // Last first, so each earlier change is still where the diff found it.
        for hunk in hunks.into_iter().rev() {
            let (mut removed, mut added) = (
                offset(&old_starts, &current, skipped + hunk.before.start)
                    ..offset(&old_starts, &current, skipped + hunk.before.end),
                offset(&new_starts, text, skipped + hunk.after.start)
                    ..offset(&new_starts, text, skipped + hunk.after.end),
            );
            // Within the changed lines, only the bytes that differ, so a
            // caret on a line edited elsewhere keeps its column.
            let (old, new) = (&current[removed.clone()], &text[added.clone()]);
            let mut prefix = old
                .bytes()
                .zip(new.bytes())
                .take_while(|(left, right)| left == right)
                .count();
            while !boundary(&current, removed.start + prefix)
                || !boundary(text, added.start + prefix)
            {
                prefix -= 1;
            }
            let mut suffix = old[prefix..]
                .bytes()
                .rev()
                .zip(new[prefix..].bytes().rev())
                .take_while(|(left, right)| left == right)
                .count();
            while !boundary(&current, removed.end - suffix) || !boundary(text, added.end - suffix) {
                suffix -= 1;
            }
            removed = removed.start + prefix..removed.end - suffix;
            added = added.start + prefix..added.end - suffix;
            let trailing_cr = trailing_carriage_return(&self.content).is_some();
            let Some(change) = self.content.replace_range_recorded(
                position(removed.start),
                position(removed.end),
                &text[added],
            ) else {
                continue;
            };
            edits.push(
                if trailing_cr || trailing_carriage_return(&self.content).is_some() {
                    None
                } else {
                    protocol_edit(&self.content, &change)
                },
            );
            after = map_cursor_through(after, &change);
            top = map_cursor_through(top, &change);
            changes.push(change);
        }
        if !content_matches(&self.content, text) {
            // The lines did not split the way they were measured, so start
            // the buffer afresh, with the text it held as the step before.
            old_starts.remove(0);
            self.rebuild(
                text,
                (Excerpt::from_native_text(current, &old_starts), before),
            );
            return Some(vec![None]);
        }
        self.content.set_cursor(after);
        self.history
            .record_group(changes, before, self.content.cursor(), Instant::now());
        self.content
            .restore_scroll_position(text_editor::ScrollPosition {
                line: top.position.line,
                ..scroll
            });
        self.revision = self.revision.wrapping_add(1).max(1);
        self.content_invalidated();
        Some(edits)
    }

    /// Replaces the buffer with `text` as one undo step whose Undo restores
    /// the caret it started from, answering what to tell the server.
    ///
    /// `place` answers where the caret and viewport go in the replaced
    /// buffer, given the one change measured between the texts and where
    /// they were before it. Only the span that differs is edited, so the
    /// history and the language server see that span rather than the whole
    /// document.
    ///
    /// Answers `None`, with the buffer untouched, when it cannot address
    /// that span. A buffer whose lines turn out to disagree with the split
    /// the change was measured on is rebuilt instead, as one undo step too.
    pub(super) fn replace_text_in_place(
        &mut self,
        text: &str,
        place: impl FnOnce(
            &text_editor::Content<cosmic::Renderer>,
            &TextChange,
            text_editor::Cursor,
            text_editor::ScrollPosition,
        ) -> (text_editor::Cursor, text_editor::ScrollPosition),
    ) -> Option<Vec<Option<LspTextEdit>>> {
        let scroll = self.content.scroll_position();
        let cursor = self.content.cursor();
        let (before, _) = self.whole_text();
        let Some(change) =
            crate::editor_history::replacement(&before, &Excerpt::document(text), usize::MAX)
        else {
            // The buffer already holds the text: nothing changed, so nothing
            // derived from it needs renewing.
            return Some(Vec::new());
        };
        let mut buffer = ProtocolTracked {
            content: &mut self.content,
            edits: Vec::new(),
        };
        if !buffer.replace(
            change.start,
            &change.removed,
            &change.inserted,
            &change.inserted_breaks,
        ) {
            return None;
        }
        let mut edits = buffer.edits;
        // Verified afterwards as well: the change was measured on the text
        // re-split into lines, and a buffer whose own lines disagree with
        // that split is rebuilt rather than trusted.
        let rebuilt = !content_matches(&self.content, text);
        if rebuilt {
            self.rebuild(text, (before, cursor));
            edits = vec![None];
        }
        let (after, scroll) = place(&self.content, &change, cursor, scroll);
        self.content.set_cursor(after);
        if !rebuilt {
            self.history
                .record_group(vec![change], cursor, self.content.cursor(), Instant::now());
        }
        self.content.restore_scroll_position(scroll);
        self.revision = self.revision.wrapping_add(1).max(1);
        self.content_invalidated();
        Some(edits)
    }

    /// The buffer's native lines and caret, which [`Self::rebuild`] records
    /// as what Undo returns to.
    pub(super) fn whole_text(&self) -> (Excerpt, text_editor::Cursor) {
        let last = self.content.line_count().saturating_sub(1);
        (self.content.excerpt(0, last), self.content.cursor())
    }

    /// Rebuilds the buffer from `text`, keeping the view, as one undo step
    /// from `before`, the lines and caret it held.
    ///
    /// The step is measured between the native lines of both buffers rather
    /// than on `text` split again, which is what the caller's own measure
    /// disagreed with.
    pub(super) fn rebuild(&mut self, text: &str, (before, cursor): (Excerpt, text_editor::Cursor)) {
        tracing::warn!("replaced the editor buffer by rebuilding it");
        let scroll = self.content.scroll_position();
        self.content = text_editor::Content::with_text(text);
        self.content.restore_scroll_position(scroll);
        let (after, _) = self.whole_text();
        self.history.record_group(
            crate::editor_history::replacement(&before, &after, usize::MAX)
                .into_iter()
                .collect(),
            cursor,
            self.content.cursor(),
            Instant::now(),
        );
        self.revision = self.revision.wrapping_add(1).max(1);
        self.content_invalidated();
    }

    /// Advances the version the language server will be told about, or reports
    /// `None` once the `i32` version space is spent.
    ///
    /// Exhaustion is not a wrap: a document that has been through two billion
    /// edits stops being synchronised rather than being resynchronised
    /// backwards, which a server would reject as a stale version.
    pub(super) fn bump_lsp_version(&mut self) -> Option<i32> {
        if self.lsp_version == i32::MAX {
            return None;
        }
        self.lsp_version += 1;
        Some(self.lsp_version)
    }

    /// Installs a whole new buffer text and brings the derived editor state
    /// with it.
    ///
    /// Used where the result is computed as text rather than as editor
    /// actions — applying a completion — which the widget's `Content` has no
    /// other way to express.
    pub(super) fn replace_text(&mut self, text: &str) {
        self.content = text_editor::Content::with_text(text);
        self.forget_indentation();
        // The positions the history recorded address the buffer that was
        // just thrown away.
        self.history.clear();
        self.content_invalidated();
        self.dirty = text != self.saved_text;
        if !self.dirty {
            self.hold_saved_text();
        }
        self.revision = self.revision.wrapping_add(1).max(1);
    }

    /// Applies replacements given as byte spans of `text`, the buffer's
    /// current text, in place and in the order given, returning the changes
    /// the history needs to undo them.
    ///
    /// Each span must still address the buffer when its turn comes, which
    /// holds for spans applied highest-first. A span the buffer cannot
    /// address — one splitting a line break — stops the splice and answers
    /// `None`; the caller then replaces the text wholesale, which is what
    /// the partly spliced buffer needs anyway.
    pub(super) fn splice<'t>(
        &mut self,
        text: &str,
        spans: impl Iterator<Item = (Range<usize>, &'t str)>,
    ) -> Option<Vec<TextChange>> {
        let mut changes = Vec::new();
        for (span, inserted) in spans {
            let removed = text.get(span.clone())?;
            if removed == inserted {
                continue;
            }
            let start = caret_for_offset(&self.content, span.start);
            let end = self.content.range_end(start, removed)?;
            if let Some(change) = self.content.replace_range_recorded(start, end, inserted) {
                changes.push(change);
            }
        }
        Some(changes)
    }

    /// Re-parses Markdown when an edit has invalidated the preview's items.
    ///
    /// Called from the preview debounce and from the moment the preview is
    /// mounted, never from [`EditorDocument::apply`]: this is the one place
    /// that pays for a full document walk, and nothing reads
    /// [`EditorDocument::markdown_items`] until the preview is on screen.
    ///
    /// Index the fences for the syntax worker and the preview.
    pub(super) fn sync_markdown(&mut self, theme: crate::settings::SyntaxTheme) {
        self.sync_language();
        if std::mem::take(&mut self.markdown_stale) {
            self.preview_text = self.content.text();
            if self.markdown {
                let (items, lines) = crate::code_fence::parse_with_lines(&self.preview_text);
                self.markdown_items = items;
                self.markdown_item_lines = lines;
            } else {
                self.markdown_items = Arc::default();
                self.markdown_item_lines = Arc::default();
            }
            self.preview_generation = preview_find::next_generation();
        } else if self.fences.theme() == Some(theme) && !self.fences.was_evicted() {
            return;
        }
        self.fences.sync(theme, [&self.markdown_items]);
    }
}
