use super::*;

impl RepositoryRuntime {
    pub(super) fn protect_editor_worktree(&mut self, directory: &Path) -> std::io::Result<()> {
        // A device's worktree is not this computer's to lease.
        if !self.host.is_local() {
            return Ok(());
        }
        // Compared as named, so a directory reached through a link is not
        // resolved and leased again on every refresh. If the link is
        // retargeted meanwhile, the lease stays on the original directory,
        // and the pane's retained read root refuses the replacement anyway.
        if self
            .worktree_protection
            .as_ref()
            .is_some_and(|guard| guard.requested() == directory)
        {
            return Ok(());
        }
        let next = crate::worktree_cleanup::protect(directory)?;
        self.worktree_protection = next;
        Ok(())
    }

    /// Reads and saves this pane's files through `host` from now on. A
    /// window's panes take their host from the window when they are made;
    /// this is for a test's fixture device.
    pub fn set_file_host(&mut self, host: FileHost) {
        self.host = host;
    }

    /// Whether this pane's files are on another computer, a device window's
    /// device, so that what only this computer has (a language server, an
    /// external editor, crash-recovery custody) does not apply to them.
    pub fn files_on_device(&self) -> bool {
        !self.host.is_local()
    }

    pub fn new(descriptor: RepositoryView) -> Self {
        let identity = descriptor.worktree.display().to_string();
        Self {
            directory_only: descriptor.selected_file.is_some(),
            descriptor,
            review_origin: None,
            host: FileHost::for_this_window(),
            original_editor_root: None,
            original_read_attested: false,
            save_recovery_window: None,
            known_checkout_paths: None,
            editor_recovery: None,
            worktree_protection: None,
            standalone: false,
            note: false,
            git: Arc::new(crate::repository::RepositoryService::system("git")),
            external_editors: Vec::new(),
            generation: 0,
            file_list_generation: 0,
            pdf_request: 0,
            document_tone: crate::editor::PdfTone::Original,
            file_list_loading: false,
            file_list_started: None,
            file_list_digest: None,
            file_list_read: None,
            file_list_deposit: Arc::new(std::sync::Mutex::new(None)),
            list_head: None,
            head_refresh: None,
            file_list_refresh_queued: false,
            background_file_refresh: false,
            mutation_refresh_pending: false,
            index_mutation_in_flight: false,
            stale_diff: None,
            disk_comparison: None,
            diff_presentation: 0,
            diff_hide_unchanged: true,
            files: FileListState::Loading,
            selected: None,
            search_mode: false,
            completion_intent: 0,
            editor_font: Font::MONOSPACE,
            editor_font_size: 14.0,
            find_open: false,
            find_query: String::new(),
            find_options: crate::editor_search::FindOptions::default(),
            find_selection: None,
            find_selection_revision: None,
            find_selection_candidate: None,
            find_select_on_finish: false,
            replace_preserve_case: false,
            find_index: 0,
            find_total: 0,
            find_input_focused: false,
            last_editor_input: EditorInput::Source,
            reload_input: None,
            kept_read_attested: false,
            reading_shown: false,
            replace_open: false,
            replace_query: String::new(),
            toolbar_overflow_open: false,
            find_matches: text_editor::MatchIndex::default(),
            find_cache: None,
            find_snapshot: None,
            find_active: None,
            find_replacement: None,
            #[cfg(any(test, feature = "test-support"))]
            find_replacement_pause: None,
            find_origin: None,
            find_origin_past_empty: false,
            find_error: None,
            document: DocumentState::None,
            document_watch: None,
            document_reading: false,
            document_reload_pending: false,
            diffs: Vec::new(),
            working_diff: WorkingDiffRefresh::default(),
            next_diff_request: 0,
            source_surface: SourceSurface::Editor,
            markdown_mode: MarkdownMode::Edit,
            pending_fragment: None,
            committed_selection: None,
            diff_mode: DiffMode::Inline,
            diff_basis: DiffBasis::IndexToWorktree,
            basis_resolution: None,
            auto_save: true,
            wrap: crate::settings::EditorWrap::default(),
            line_height: 1.5,
            syntax_theme: crate::settings::SyntaxTheme::Auto,
            listed_directories: BTreeSet::new(),
            file_search_generation: 0,
            file_search_cancel: CancellationToken::new(),
            auto_save_pending: None,
            next_auto_save_ticket: 0,
            deferred_open: None,
            diff_change: 0,
            diff_scroll_id: widget::Id::new(format!("repository.diff.{identity}")),
            diff_viewport: ListViewport::default(),
            pending_diff_anchor: None,
            pending_diff_source: None,
            diff_layout_revision: 0,
            review_line_anchor: None,
            diff_horizontal: 0.0,
            diff_scroll_seen: Cell::new(None),
            diff_viewport_height: Cell::new(0.0),
            preview_scroll_id: widget::Id::new(format!("repository.preview.{identity}")),
            preview_scroll_seen: Cell::new(None),
            preview_find: preview_find::PreviewFind::default(),
            preview_find_reveal: preview_find::Reveal::Nothing,
            preview_find_target: widget::Id::new(format!("repository.preview.find.{identity}")),
            preview_fence_scroll: widget::Id::new(format!(
                "repository.preview.find.fence.{identity}"
            )),
            viewports: FileViewportAnchors::default(),
            retained_viewports: VecDeque::new(),
            file_histories: FileHistories::default(),
            restored_navigation: None,
            pending_editor_navigation: None,
            pending_line: None,
            pending_editor_focus: None,
            next_save_ticket: 0,
            lsp_document: None,
            language: EditorLanguageState::default(),
            lsp_intents: Vec::new(),
            pending_lsp_change: None,
            lsp_edits: Vec::new(),
            lsp_edits_exact: true,
            markdown_debounce: MarkdownDebounce::default(),
            language_choices: BTreeMap::new(),
        }
    }

    /// Shares the safe editor with ordinary folders without inventing Git state.
    pub fn new_directory(descriptor: RepositoryView) -> Self {
        let mut runtime = Self::new(descriptor);
        runtime.directory_only = true;
        runtime
    }

    /// Pure handoff of an original reader/creator root. Never replace an
    /// existing physical scope through a later pathname or sidebar binding.
    pub fn set_original_editor_root(&mut self, root: Arc<crate::fs_safety::Root>) -> bool {
        if let Some(original) = &self.original_editor_root {
            return Arc::ptr_eq(original, &root);
        }
        self.original_editor_root = Some(root);
        true
    }

    pub fn retained_editor_root(&self) -> Option<Arc<crate::fs_safety::Root>> {
        self.original_editor_root.clone()
    }

    /// Pure window-owned custody and negative checkout census. The worker
    /// acquires the real original-root cleanup protection before any effect.
    pub fn configure_save_recovery(
        &mut self,
        window: crate::operation_recovery::Shared,
        known: Vec<PathBuf>,
    ) -> bool {
        if known.len() > 256
            || self
                .save_recovery_window
                .as_ref()
                .is_some_and(|original| !Arc::ptr_eq(original, &window))
        {
            return false;
        }
        self.save_recovery_window = Some(window);
        self.known_checkout_paths = Some(known);
        true
    }
    pub fn has_editor_recovery(&self) -> bool {
        self.editor_recovery
            .as_ref()
            .is_some_and(|authority| !authority.is_resolved())
    }
    pub(super) fn clear_resolved_operation_recovery(&mut self) {
        if let DocumentState::Editable(document) = &mut self.document
            && document
                .cleanup_recovery
                .as_ref()
                .is_some_and(|authority| authority.is_resolved())
        {
            document.cleanup_recovery = None;
            // Namespace/content recovery completing does not prove earlier
            // directory durability. Explicit Reload or another successful
            // Save owns that baseline transition, as in the ordinary writer.
        }
        if self
            .editor_recovery
            .as_ref()
            .is_some_and(|authority| authority.is_resolved())
        {
            self.editor_recovery = None;
        }
    }
    pub fn reconcile_operation_recovery(&mut self, card: CardId) -> Task<RepositoryAction> {
        self.clear_resolved_operation_recovery();
        self.auto_save_task(card)
    }
    pub fn retire_auto_save_due(
        &mut self,
        identity: &AsyncIdentity,
        revision: u64,
        ticket: u64,
    ) -> bool {
        if ticket == self.next_auto_save_ticket
            && self.accepts_selected(identity)
            && self.auto_save_pending == Some((identity.generation, revision))
            && self.auto_save_revision() == Some(revision)
        {
            self.auto_save_pending = None;
            // The host refused the save an open was waiting on; a later save
            // must not carry the reader off mid-work.
            self.deferred_open = None;
            return true;
        }
        false
    }

    /// Hides workbench launch controls in an independent editor window.
    pub fn set_standalone(&mut self, standalone: bool) {
        self.standalone = standalone;
    }

    /// Marks the pane as a note the shell autosaves to a scratch file, so the
    /// toolbar offers Save as… instead of a Save that is never needed.
    /// The shell answers that [`RepositoryAction::Save`] with its chooser.
    pub fn set_note(&mut self, note: bool) {
        self.note = note;
    }

    /// Reads comparisons with `git` rather than this computer's.
    pub fn set_git(&mut self, git: Arc<dyn crate::repository::PullRequestGit>) {
        self.git = git;
    }

    pub fn set_external_editors(&mut self, editors: Vec<crate::sidebar::SidebarEditor>) {
        self.external_editors = editors;
    }

    /// Changes presentation without replacing the open buffer or its edit history.
    pub fn set_wrap(&mut self, wrap: crate::settings::EditorWrap) {
        self.wrap = wrap;
    }

    /// Changes the editor's relative line height without replacing the buffer.
    pub fn set_line_height(&mut self, line_height: f32) {
        if line_height.is_finite() {
            self.line_height = line_height.clamp(1.0, 2.0);
            self.update_diff_typography();
        }
    }

    /// Installs the syntax palette and drops every comparison coloured with
    /// the old one; [`Self::refresh_diff_presentation`] requests them again.
    ///
    /// The Edit surface re-derives its highlighter in `view` and repaints at
    /// once; a [`DiffModel`] carries baked spans and would keep showing the
    /// previous palette until the next revision happened to rebuild it.
    pub fn set_syntax_theme(&mut self, theme: crate::settings::SyntaxTheme) {
        if self.syntax_theme == theme {
            return;
        }
        self.syntax_theme = theme;
        self.discard_rendered_diffs();
        if self.language.hover_visible {
            self.language
                .hover_fences
                .sync(theme, [&self.language.hover]);
        }
        if self.markdown_mode == MarkdownMode::Preview
            && let DocumentState::Editable(document) = &mut self.document
        {
            document.sync_markdown(theme);
        }
    }

    /// Drops every comparison built with a previous presentation.
    ///
    /// The one on screen stays readable until its successor arrives, which
    /// keeps what the reader unfolded and the row they are on, and keeps the
    /// editor's added-line markers: those name source lines, which no
    /// presentation changes. A working comparison already in flight is
    /// styled the old way, so it is cancelled and started again.
    pub(super) fn discard_rendered_diffs(&mut self) {
        self.diff_presentation = self.diff_presentation.wrapping_add(1);
        if let Some(active) = &self.working_diff.active
            && active.mode == WorkingDiffMode::Full
        {
            active.cancellation.cancel();
        }
        if let Some(path) = self.selected.as_ref().map(|file| file.path.clone())
            && let Some(index) = self.diffs.iter().position(|(basis, state)| {
                *basis == self.diff_basis && matches!(state, DiffState::Ready(..))
            })
        {
            let (basis, state) = self.diffs.remove(index);
            self.stale_diff = Some(RetainedDiff {
                path,
                basis,
                state,
                restyle: true,
            });
        }
        self.diffs.clear();
        self.diff_layout_revision = self.diff_layout_revision.wrapping_add(1);
    }

    pub fn set_diff_hide_unchanged(&mut self, enabled: bool) -> Task<RepositoryAction> {
        if self.diff_hide_unchanged == enabled {
            return Task::none();
        }
        let anchor = self.current_diff_viewport();
        self.diff_hide_unchanged = enabled;
        for (_, state) in &mut self.diffs {
            if let DiffState::Ready(RenderedDiff::Text { model, .. }, layout) = state {
                layout.set_folding(model, enabled);
            }
        }
        if let Some(RetainedDiff {
            state: DiffState::Ready(RenderedDiff::Text { model, .. }, layout),
            ..
        }) = &mut self.stale_diff
        {
            layout.set_folding(model, enabled);
        }
        self.diff_layout_revision = self.diff_layout_revision.wrapping_add(1);
        self.apply_diff_viewport(anchor);
        self.capture_diff_viewport();
        self.restore_visible_scroll()
    }

    /// Re-renders the open document page for `theme`.
    ///
    /// A page's colours are baked into its pixels when it is rasterized, so a
    /// document opened under a light shell stays a glaring white sheet on a
    /// dark one until the page is rendered again. Anything that is not a
    /// document, and a page whose tone the theme does not change, renders
    /// nothing.
    pub fn retone_document(
        &mut self,
        card: CardId,
        theme: &cosmic::Theme,
    ) -> Task<RepositoryAction> {
        if let DocumentState::Editable(document) = &mut self.document {
            let dark = theme.theme_type.is_dark();
            if document.diagram_dark != dark {
                document.diagram_dark = dark;
                document.diagram_tone_generation = document.diagram_tone_generation.wrapping_add(1);
                document.diagrams.clear();
                document.diagram_cancel = None;
                document.diagram_pending = None;
                return self.diagram_task(card);
            }
            return Task::none();
        }
        let DocumentState::Pdf {
            page,
            zoom,
            chosen_tone,
            ..
        } = &self.document
        else {
            return Task::none();
        };
        // A tone the reader picked is theirs to keep.
        if chosen_tone.is_some() {
            return Task::none();
        }
        let (page, zoom) = (*page, *zoom);
        let tone = pdf_tone(theme);
        // The tone the application's theme now asks for. Recording it is what
        // lets a render that lands afterwards tell whether it was rasterized
        // for the theme in force or for the one on its way out.
        self.document_tone = tone;
        self.update(RepositoryAction::PdfPage {
            card,
            page,
            tone,
            zoom,
        })
    }

    /// The selection in the buffer on screen, including one a Reload keeps
    /// while it reads, so Copy still works then.
    pub fn selected_text(&self) -> Option<String> {
        match &self.document {
            DocumentState::Editable(document)
            | DocumentState::Loading {
                predecessor: Some(document),
            } => document.content.selection(),
            _ => None,
        }
    }

    pub fn list_directory(&mut self, card: CardId, path: PathBuf) -> Task<RepositoryAction> {
        if !self.directory_only {
            return Task::none();
        }
        if self.listed_directories.contains(&path) {
            return Task::none();
        }
        self.listed_directories.insert(path.clone());
        self.directory_listing_task(card, path)
    }

    /// Re-lists every directory the user has expanded.
    ///
    /// A refresh replaces the root listing; without this the tree would keep
    /// showing whatever the children looked like when they were first
    /// expanded, and [`RepositoryRuntime::list_directory`]'s memo would never
    /// let them be read again.
    pub(super) fn relist_expanded_directories(&mut self, card: CardId) -> Task<RepositoryAction> {
        if !self.directory_only {
            return Task::none();
        }
        let expanded: Vec<PathBuf> = self
            .listed_directories
            .iter()
            .filter(|path| !path.as_os_str().is_empty())
            .cloned()
            .collect();
        Task::batch(
            expanded
                .into_iter()
                .map(|path| self.directory_listing_task(card, path)),
        )
    }

    pub(super) fn directory_listing_task(
        &self,
        card: CardId,
        path: PathBuf,
    ) -> Task<RepositoryAction> {
        let identity = AsyncIdentity {
            card,
            worktree: self.descriptor.worktree.clone(),
            path,
            generation: self.file_list_generation,
        };
        let worktree = identity.worktree.clone();
        let relative = identity.path.clone();
        let host = self.host.clone();
        cosmic::task::future(async move {
            let result =
                tokio::task::spawn_blocking(move || host.list_directory(&worktree, &relative))
                    .await
                    .map_err(|error| format!("folder listing failed: {error}"))
                    .and_then(|result| result);
            RepositoryAction::DirectoryListed { identity, result }
        })
    }

    /// Folds a fresh root listing into the folder tree already on screen.
    ///
    /// A folder tab's expanded children exist only as rows appended by
    /// [`RepositoryAction::DirectoryListed`], and
    /// [`load_directory_files`] lists the root level alone, so installing its
    /// result wholesale is what snapped every open folder shut on each
    /// ten-second refresh tick. Rows under a still-expanded directory are
    /// kept; rows whose parent has gone are dropped, and the expansion that
    /// named it is forgotten with them.
    pub(super) fn merge_directory_listing(
        &mut self,
        root: Vec<RepositoryFile>,
    ) -> Vec<RepositoryFile> {
        if !self.directory_only || self.listed_directories.len() <= 1 {
            return root;
        }
        let FileListState::Ready(previous) = &self.files else {
            return root;
        };
        let mut merged = root;
        merged.extend(
            previous
                .iter()
                .filter(|file| {
                    file.path
                        .parent()
                        .is_some_and(|parent| !parent.as_os_str().is_empty())
                })
                .cloned(),
        );
        merged.sort_by(|left, right| left.path.cmp(&right.path));
        merged.dedup_by(|left, right| left.path == right.path);
        // A parent sorts before its children, so one pass decides which
        // expansions still have a directory to hang from.
        let listed = std::mem::take(&mut self.listed_directories);
        let mut expanded = BTreeSet::from([PathBuf::new()]);
        merged.retain(|file| {
            if !expanded.contains(file.path.parent().unwrap_or(Path::new(""))) {
                return false;
            }
            if file.directory && listed.contains(&file.path) {
                expanded.insert(file.path.clone());
            }
            true
        });
        self.listed_directories = expanded;
        merged
    }

    /// Performs the editor context menu's clipboard commands.
    pub(super) fn clipboard(&mut self, card: CardId, op: ClipboardOp) -> Task<RepositoryAction> {
        match op {
            ClipboardOp::Copy => self
                .selected_text()
                .map_or_else(Task::none, iced::clipboard::write),
            ClipboardOp::Cut => {
                // A Reload's read refuses the deletion, so copying here would
                // leave the text in place.
                if self.retains_reload_buffer() {
                    return Task::none();
                }
                let Some(text) = self.selected_text() else {
                    return Task::none();
                };
                Task::batch([
                    iced::clipboard::write(text),
                    self.update(RepositoryAction::EditorAction {
                        card,
                        action: text_editor::Action::Edit(text_editor::Edit::Delete),
                    }),
                ])
            }
            ClipboardOp::Paste => {
                let Some(path) = self.selected_path() else {
                    return Task::none();
                };
                if !self.editable_surface_visible() {
                    return Task::none();
                }
                let identity = self.current_identity(card, path.to_path_buf());
                iced::clipboard::read().and_then(move |text| {
                    cosmic::task::message(RepositoryAction::ClipboardPasteRead {
                        identity: identity.clone(),
                        text: Arc::new(text),
                    })
                })
            }
            ClipboardOp::SelectAll => self.update(RepositoryAction::EditorAction {
                card,
                action: text_editor::Action::SelectAll,
            }),
        }
    }

    pub fn search_directory(&mut self, card: CardId, query: String) -> Task<RepositoryAction> {
        if !self.directory_only {
            return Task::none();
        }
        self.file_search_cancel.cancel();
        if query.trim().is_empty() {
            return Task::none();
        }
        let token = CancellationToken::new();
        self.file_search_cancel = token.clone();
        self.file_search_generation = self.file_search_generation.wrapping_add(1).max(1);
        let generation = self.file_search_generation;
        let worktree = self.descriptor.worktree.clone();
        let host = self.host.clone();
        cosmic::task::future(async move {
            tokio::time::sleep(Duration::from_millis(80)).await;
            if token.is_cancelled() {
                return RepositoryAction::DirectorySearchLoaded {
                    card,
                    generation,
                    query,
                    result: Ok(FileMatches::default()),
                };
            }
            let search_token = token.clone();
            let search_query = query.clone();
            let result = tokio::task::spawn_blocking(move || {
                host.search_files(&worktree, &search_query, &search_token)
            })
            .await
            .map_err(|error| format!("file search failed: {error}"))
            .and_then(|result| result);
            RepositoryAction::DirectorySearchLoaded {
                card,
                generation,
                query,
                result,
            }
        })
    }

    pub fn file_search_generation(&self) -> u64 {
        self.file_search_generation
    }

    pub fn cancel_file_search(&mut self) {
        self.file_search_cancel.cancel();
        self.file_search_generation = self.file_search_generation.wrapping_add(1);
    }

    #[cfg(any(test, feature = "test-support"))]
    pub fn post_persist_failure_fixture(card: CardId) -> (Self, RepositoryAction) {
        let path = PathBuf::from("notes.txt");
        let descriptor = RepositoryView {
            selected_file: None,
            project: crate::model::ProjectId::new(),
            repository: PathBuf::from("/repo/.git"),
            worktree: PathBuf::from("/repo"),
        };
        let mut runtime = Self::new(descriptor);
        runtime.generation = 1;
        runtime.files = FileListState::Ready(vec![RepositoryFile {
            path: path.clone(),
            staged_old_path: None,
            unstaged_old_path: None,
            staged: false,
            unstaged: true,
            status: Some(" M".into()),
            directory: false,
            index_oid: None,
        }]);
        runtime.selected = runtime.file(&path).cloned();
        let identity = AsyncIdentity {
            card,
            worktree: PathBuf::from("/repo"),
            path: path.clone(),
            generation: 1,
        };
        let mut document =
            EditorDocument::unlinked(path, "A\n".into(), blake3::hash(b"A\n"), false);
        document.content = text_editor::Content::with_text("A\n");
        document.dirty = false;
        document.revision = 2;
        document.active_save = Some(SaveTicket {
            id: 1,
            identity: identity.clone(),
            revision: 1,
            history_revision: if content_matches(&document.content, "B\n") {
                document.history.revision()
            } else {
                u64::MAX
            },
            snapshot_source: text_editor::Content::<cosmic::Renderer>::with_text("B\n")
                .text_snapshot(),
            snapshot: "B\n".into(),
        });
        runtime.document = DocumentState::Editable(document);
        let completion = RepositoryAction::SaveFinished {
            identity,
            ticket: 1,
            revision: 1,
            saved_text: "B\n".into(),
            result: Ok(SaveOutcome::Saved {
                content_hash: blake3::hash(b"B\n"),
                durability: SaveDurability::Unconfirmed {
                    error: "injected parent sync failure".into(),
                },
            }),
        };
        (runtime, completion)
    }

    #[cfg(any(test, feature = "test-support"))]
    pub fn post_persist_warning_fixture(card: CardId) -> Self {
        let (mut runtime, completion) = Self::post_persist_failure_fixture(card);
        let _ = runtime.update(completion);
        runtime
    }

    /// A runtime whose file list is `Ready` with exactly `paths` and nothing
    /// else: no selection, no open document, no save in flight.
    ///
    /// For callers that need [`Self::can_open_file`] to answer truthfully
    /// without also inheriting a fixture's document state.
    #[cfg(any(test, feature = "test-support"))]
    pub fn file_list_fixture(descriptor: RepositoryView, paths: &[&str]) -> Self {
        let mut runtime = Self::new(descriptor);
        runtime.files = FileListState::Ready(
            paths
                .iter()
                .map(|path| RepositoryFile {
                    path: PathBuf::from(path),
                    staged_old_path: None,
                    unstaged_old_path: None,
                    staged: false,
                    unstaged: true,
                    status: Some(" M".into()),
                    directory: false,
                    index_oid: None,
                })
                .collect(),
        );
        runtime
    }

    #[cfg(any(test, feature = "test-support"))]
    pub fn dirty_fixture(card: CardId) -> Self {
        let (mut runtime, _) = Self::post_persist_failure_fixture(card);
        let DocumentState::Editable(document) = &mut runtime.document else {
            unreachable!("post-persist fixture has an editable document");
        };
        document.content = text_editor::Content::with_text("unsaved\n");
        document.dirty = true;
        document.revision = 1;
        document.active_save = None;
        runtime
    }

    #[cfg(test)]
    pub(crate) fn durable_active_save_completion(&self) -> RepositoryAction {
        let DocumentState::Editable(document) = &self.document else {
            panic!("test fixture requires an editable document");
        };
        let ticket = document
            .active_save
            .as_ref()
            .expect("test fixture requires an active save");
        RepositoryAction::SaveFinished {
            identity: ticket.identity.clone(),
            ticket: ticket.id,
            revision: ticket.revision,
            saved_text: ticket.snapshot.clone(),
            result: Ok(SaveOutcome::Saved {
                content_hash: blake3::hash(ticket.snapshot.as_bytes()),
                durability: SaveDurability::Durable,
            }),
        }
    }

    /// A card whose file list is loaded and whose `notes.txt` selection is
    /// still in flight, plus the identity that selection's load will carry.
    ///
    /// `other.txt` is listed too, so a test can open a second file over the
    /// first the way the file list does.
    #[cfg(test)]
    pub(crate) fn lsp_selection_fixture(card: CardId) -> (Self, AsyncIdentity) {
        Self::selection_fixture(card, "notes.txt")
    }

    /// The same fixture under a chosen file name, so a test can vary the one
    /// thing a selection tells the highlighter: the extension it was opened
    /// under.
    #[cfg(any(test, feature = "test-support"))]
    pub fn selection_fixture(card: CardId, name: &str) -> (Self, AsyncIdentity) {
        let path = PathBuf::from(name);
        let descriptor = RepositoryView {
            selected_file: None,
            project: crate::model::ProjectId::new(),
            repository: PathBuf::from("/repo/.git"),
            worktree: PathBuf::from("/repo"),
        };
        let mut runtime = Self::new(descriptor);
        runtime.files = FileListState::Ready(
            [name, "other.txt"]
                .into_iter()
                .map(|path| RepositoryFile {
                    path: PathBuf::from(path),
                    staged_old_path: None,
                    unstaged_old_path: None,
                    staged: false,
                    unstaged: true,
                    status: Some(" M".into()),
                    directory: false,
                    index_oid: None,
                })
                .collect(),
        );
        // Drives the real selection path so the generation, the selection and
        // the loading document agree the way they do in the application.
        drop(runtime.open_file(card, path.clone()));
        let identity = AsyncIdentity {
            card,
            worktree: PathBuf::from("/repo"),
            path,
            generation: runtime.generation,
        };
        (runtime, identity)
    }

    /// The same card once `notes.txt` has loaded as an editable buffer holding
    /// `text`, with the resulting intents still queued.
    #[cfg(any(test, feature = "test-support"))]
    pub fn lsp_open_fixture(card: CardId, text: &str) -> (Self, AsyncIdentity) {
        let (mut runtime, identity) = Self::open_fixture(card, "notes.txt", text);
        runtime.set_lsp_document(Some(LspDocumentId(0)));
        (runtime, identity)
    }

    /// An unstaged file with its comparison on screen, for callers that
    /// change the settings comparisons are presented in.
    #[cfg(any(test, feature = "test-support"))]
    pub fn shown_diff_fixture(card: CardId) -> Self {
        let (mut runtime, _) = Self::open_fixture(card, "notes.txt", "added\nkept\n");
        runtime.source_surface = SourceSurface::Diff;
        runtime.set_diff_state(
            DiffBasis::IndexToWorktree,
            DiffState::ready(RenderedDiff::Text {
                model: crate::diff_view::build_diff("removed\nkept\n", "added\nkept\n"),
                old_label: "Index".into(),
                new_label: "Working tree".into(),
            }),
        );
        runtime
    }

    /// Whether the comparison on screen has been requested again: from Git,
    /// or, for one retained only for a restyle, rebuilt from the live buffer,
    /// which then asks Git nothing. A cancelled or differently styled rebuild
    /// does not count.
    #[cfg(any(test, feature = "test-support"))]
    pub fn requests_shown_diff(&self) -> bool {
        matches!(
            self.diff_state(&self.diff_basis),
            Some(DiffState::Loading { .. })
        ) || (self
            .retained_diff()
            .is_some_and(|retained| retained.restyle)
            && (self.working_diff.timer.is_some()
                || self.working_diff.active.as_ref().is_some_and(|active| {
                    active.presentation == self.diff_presentation
                        && !active.cancellation.is_cancelled()
                })))
    }

    /// The same, under a chosen file name.
    #[cfg(any(test, feature = "test-support"))]
    pub fn open_fixture(card: CardId, name: &str, text: &str) -> (Self, AsyncIdentity) {
        let (mut runtime, identity) = Self::selection_fixture(card, name);
        drop(runtime.update(RepositoryAction::FileLoaded {
            identity: identity.clone(),
            result: Ok(LoadedFile {
                source: identity.path.clone(),
                content: FileContent::Editable {
                    text: text.into(),
                    content_hash: blake3::hash(text.as_bytes()),
                    markdown: false,
                },
            }),
        }));
        (runtime, identity)
    }

    /// Completion that reports the in-flight save found the file changed
    /// underneath it.
    #[cfg(test)]
    pub(crate) fn conflicted_active_save_completion(&self) -> RepositoryAction {
        let DocumentState::Editable(document) = &self.document else {
            panic!("test fixture requires an editable document");
        };
        let ticket = document
            .active_save
            .as_ref()
            .expect("test fixture requires an active save");
        RepositoryAction::SaveFinished {
            identity: ticket.identity.clone(),
            ticket: ticket.id,
            revision: ticket.revision,
            saved_text: ticket.snapshot.clone(),
            result: Ok(SaveOutcome::Conflict {
                disk_hash: blake3::hash(b"changed underneath the editor"),
            }),
        }
    }

    /// Drives a document load as the shell would, including the re-read the
    /// runtime starts when its watch invalidates a read, and reports whether
    /// the real file worker answered. Other follow-up tasks are dropped.
    #[cfg(any(test, feature = "test-support"))]
    pub async fn settle_document_read(&mut self, task: Task<RepositoryAction>) -> bool {
        test_support::finish(self, task).await.answered()
    }

    /// Whether `action` is a file-read completion for the selected document.
    /// Shell-level drivers check this before applying the action.
    #[cfg(any(test, feature = "test-support"))]
    pub fn accepts_document_read(&self, action: &RepositoryAction) -> bool {
        matches!(action,
            RepositoryAction::FileLoadedAt { identity, .. }
                | RepositoryAction::DocumentReloaded { identity, .. }
                if self.accepts_selected(identity))
    }

    /// Whether an accepted read left the document loading behind a re-read.
    #[cfg(any(test, feature = "test-support"))]
    pub fn rereading_document(&self) -> bool {
        matches!(self.document, DocumentState::Loading { .. }) && self.document_reading
    }

    /// Apply only navigation for this exact pane recipe. Shared projections can
    /// replace the recipe but cannot replace another window's local selection.
    pub fn restore_navigation(&mut self, navigation: &crate::model::RepositoryNavigation) {
        if navigation.project != self.descriptor.project
            || navigation.worktree != self.descriptor.worktree
            || navigation
                .selected_file
                .as_ref()
                .is_none_or(|path| crate::repository::RepoPath::parse(path).is_err())
            || self
                .descriptor
                .selected_file
                .as_ref()
                .is_some_and(|path| Some(path) != navigation.selected_file.as_ref())
        {
            return;
        }
        self.restored_navigation = Some(navigation.clone());
    }

    pub fn navigation(&self) -> Option<crate::model::RepositoryNavigation> {
        if self.committed_selection.is_some() {
            return None;
        }
        let file = self.selected.as_ref()?;
        let editor = if let DocumentState::Editable(document) = &self.document {
            let cursor = document.content.cursor();
            let position = |position: text_editor::Position| crate::model::EditorPosition {
                line: position.line,
                column: position.column,
            };
            let scroll = if self.editable_surface_visible() {
                document.content.scroll_position()
            } else {
                self.viewports.editor
            };
            Some(crate::model::EditorNavigation {
                caret: position(cursor.position),
                selection: cursor.selection.map(position),
                scroll_line: scroll.line,
                scroll_vertical: scroll.vertical,
                scroll_horizontal: scroll.horizontal,
            })
        } else {
            self.pending_editor_navigation
                .as_ref()
                .filter(|(path, _)| *path == file.path)
                .map(|(_, editor)| *editor)
        };
        Some(crate::model::RepositoryNavigation {
            project: self.descriptor.project,
            worktree: self.descriptor.worktree.clone(),
            selected_file: Some(file.path.clone()),
            editor,
        })
    }

    pub fn initial_load(&mut self, card: CardId) -> Task<RepositoryAction> {
        if (self.descriptor.selected_file.is_some()
            || self
                .restored_navigation
                .as_ref()
                .is_some_and(|navigation| navigation.selected_file.is_some()))
            && let Err(error) = self.protect_editor_worktree(&self.descriptor.worktree.clone())
        {
            let path = self
                .descriptor
                .selected_file
                .clone()
                .or_else(|| {
                    self.restored_navigation
                        .as_ref()
                        .and_then(|navigation| navigation.selected_file.clone())
                })
                .expect("the protected load has a selected file");
            self.fail_file_open(card, path, &error);
            return Task::none();
        }
        if let Some(navigation) = self.restored_navigation.take() {
            let listing = if self.descriptor.selected_file.is_none() {
                // The direct file read can precede the initial Git listing.
                // Install that listing's current status without replacing the buffer.
                self.mutation_refresh_pending = true;
                self.initial_load(card)
            } else {
                self.files = FileListState::Ready(Vec::new());
                Task::none()
            };
            if let Some(path) = navigation.selected_file {
                let load = self.open_file_entry(
                    card,
                    RepositoryFile {
                        path: path.clone(),
                        ..RepositoryFile::default()
                    },
                );
                self.pending_editor_navigation = navigation.editor.map(|editor| (path, editor));
                return Task::batch([listing, load]);
            }
            return listing;
        }
        if let Some(path) = self.descriptor.selected_file.clone() {
            return if self.blocks_navigation() {
                Task::none()
            } else {
                self.files = FileListState::Ready(Vec::new());
                self.open_file(card, path)
            };
        }
        if self.file_list_read_outstanding() {
            self.file_list_refresh_queued = true;
            return Task::none();
        }
        self.files = FileListState::Loading;
        // An explicit load has already thrown the mounted list away, so the
        // "nothing changed" short-circuit would leave the card on `Loading`
        // forever. Only a background refresh, which keeps its list, may take
        // that path.
        self.file_list_digest = None;
        self.background_file_refresh = false;
        self.load_files(card)
    }

    /// Reuses a clean file pane without resetting async generations: an older
    /// read must not win after links switch A → B → A before loading finishes.
    pub fn retarget_file(&mut self, card: CardId, view: RepositoryView) -> Task<RepositoryAction> {
        if self.descriptor.selected_file.is_none()
            || view.selected_file.is_none()
            || self.blocks_navigation()
        {
            return Task::none();
        }
        let protection = self.protect_editor_worktree(&view.worktree);
        if self.descriptor.worktree != view.worktree {
            self.original_editor_root = None;
            self.original_read_attested = false;
            self.file_histories.clear();
            // The host tracks mutations per worktree, and this pane has left
            // the one it was told about.
            self.index_mutation_in_flight = false;
            // The same path there names another file, which no Reload of
            // this buffer may take as an edit of it, and whose place, view
            // and history are its own.
            if matches!(self.document, DocumentState::Editable(_)) {
                self.push_lsp_close();
                self.document = DocumentState::None;
            }
            self.kept_read_attested = false;
            self.selected = None;
        }
        self.descriptor = view;
        self.retained_viewports.clear();
        if let Err(error) = protection {
            self.fail_file_open(
                card,
                self.descriptor
                    .selected_file
                    .clone()
                    .expect("a retargeted file pane has a selected file"),
                &error,
            );
            return Task::none();
        }
        self.initial_load(card)
    }

    /// Forgets histories bound to a path whose identity changed, including
    /// histories opened through links to it.
    pub fn invalidate_file_history(&mut self, path: &Path) {
        self.file_histories.invalidate(path);
        if let DocumentState::Editable(document) = &mut self.document
            && (document.path == path || document.source == path)
            && !document.dirty
            && document.active_save.is_none()
        {
            document.history.clear();
            document.saved_history_revision = document.history.revision();
            document.reload_undo = None;
        }
    }

    /// Poll only visible panes. Keep the mounted list, viewport, and document
    /// intact while discovering external changes, and never overlap a read.
    pub fn refresh_visible(&mut self, card: CardId) -> Task<RepositoryAction> {
        if self.descriptor.selected_file.is_some() {
            return Task::none();
        }
        if self.file_list_read_outstanding() {
            return Task::none();
        }
        self.background_file_refresh = true;
        self.load_files(card)
    }

    /// Whether a file-list read is genuinely still in flight.
    ///
    /// A read whose result the shell dropped would otherwise wedge this card
    /// on `file_list_loading` for the rest of the session, and a card that
    /// silently stops refreshing is a far worse failure than one redundant
    /// Git read a minute.
    pub(super) fn file_list_read_outstanding(&self) -> bool {
        self.file_list_loading
            && self
                .file_list_started
                .is_some_and(|started| started.elapsed() < LOST_FILE_LIST_READ)
    }

    pub(super) fn load_files(&mut self, card: CardId) -> Task<RepositoryAction> {
        self.file_list_loading = true;
        self.file_list_started = Some(Instant::now());
        self.file_list_generation = self.file_list_generation.wrapping_add(1).max(1);
        // The expanded set is deliberately *not* cleared. In a folder tab the
        // children of an expanded directory exist only as rows this memo
        // admitted, so forgetting them here is what made every open folder
        // snap shut on each ten-second refresh tick. The root listing is
        // merged into the existing tree instead, and every retained
        // expansion is re-listed so external changes still show up.
        self.listed_directories.insert(PathBuf::new());
        let identity = AsyncIdentity {
            card,
            worktree: self.descriptor.worktree.clone(),
            path: PathBuf::from("."),
            generation: self.file_list_generation,
        };
        let cancellation = CancellationToken::new();
        // Replacing the job cancels the read it supersedes.
        self.file_list_read = Some(FileListReadJob(cancellation.clone()));
        files_task(
            self.host.clone(),
            identity,
            self.directory_only,
            self.file_list_digest,
            Arc::clone(&self.file_list_deposit),
            cancellation,
        )
    }

    /// Refreshes Git's status and mutable comparisons without replacing the
    /// open buffer or changing the identity of its loads and saves.
    pub fn refresh_after_mutation(&mut self, card: CardId) -> Task<RepositoryAction> {
        // A file pane lists no files, so there is no status to refresh, and
        // no file list would ever arrive to settle one: a pending refresh
        // would stay pending and reopen the file, caret, history and all,
        // after every later save. What the mutation may have done to the
        // file itself, such as a discard, is read in the background and
        // taken as an edit like any other change on disk.
        if self.descriptor.selected_file.is_some() {
            if matches!(self.document, DocumentState::Editable(_)) {
                self.document_reload_pending = true;
                // A comparison it shows against the index or `HEAD` may have
                // moved with the mutation; the one on screen stays until
                // Git's replaces it.
                self.retain_displayed_diff();
                self.drop_mutable_diffs();
                return Task::batch([
                    self.reload_changed_document(card),
                    self.ensure_current_diff(card),
                ]);
            }
            return self.initial_load(card);
        }
        self.mutation_refresh_pending = true;
        self.retain_displayed_diff();
        // Resolved branch ranges and commits name immutable objects.
        self.drop_mutable_diffs();
        self.initial_load(card)
    }

    /// Keeps the shown comparison against something Git may since have
    /// changed on screen until Git's answer replaces it.
    pub(super) fn retain_displayed_diff(&mut self) {
        if let Some(path) = self.selected.as_ref().map(|file| file.path.clone())
            && let Some(index) = self.diffs.iter().position(|(basis, state)| {
                *basis == self.diff_basis
                    && !basis.is_immutable()
                    && matches!(state, DiffState::Ready(..))
            })
        {
            let (basis, state) = self.diffs.remove(index);
            self.stale_diff = Some(RetainedDiff {
                path,
                basis,
                state,
                restyle: false,
            });
        }
    }

    /// Drops the comparisons Git may since have changed.
    pub(super) fn drop_mutable_diffs(&mut self) {
        self.diffs.retain(|(basis, _)| basis.is_immutable());
        self.expect_git_comparison();
    }

    /// A comparison kept on screen may now be out of date in what it
    /// compares, not just in its style, so only Git may replace it.
    pub(super) fn expect_git_comparison(&mut self) {
        if let Some(retained) = &mut self.stale_diff {
            retained.restyle = false;
        }
    }

    pub(super) fn refresh_selected_status(&mut self, card: CardId) -> Task<RepositoryAction> {
        let Some(path) = self.selected.as_ref().map(|file| file.path.clone()) else {
            return Task::none();
        };
        // A discarded untracked file or committed deletion can disappear from
        // the list entirely. Keep its buffer, but remove all obsolete Git facts.
        // The row stays the path that was opened. A link's comparisons follow
        // the target, which is decided again below from the buffer.
        let file = self.file(&path).cloned().unwrap_or_else(|| RepositoryFile {
            path: path.clone(),
            ..RepositoryFile::default()
        });
        self.selected = Some(file);
        let Some(subject) = self.subject_file() else {
            return Task::none();
        };
        if !self.file_has_basis(&subject, &self.diff_basis) && self.basis_resolution.is_none() {
            self.diff_basis = if subject.unstaged {
                DiffBasis::IndexToWorktree
            } else {
                DiffBasis::HeadToIndex
            };
            if !subject.changed() {
                self.set_source_surface(SourceSurface::Editor);
            }
            self.reset_diff_viewports();
        }
        self.ensure_current_diff(card)
    }

    /// Removes and returns every protocol notification the open buffer has
    /// earned since the last drain, oldest first.
    ///
    /// The application performs them in order against its
    /// [`crate::lsp::LspManager`]. Draining is destructive because a
    /// notification performed twice is worse than one performed late.
    pub fn take_lsp_intents(&mut self) -> Vec<LspIntent> {
        self.flush_lsp_change();
        let intents = std::mem::take(&mut self.lsp_intents);
        // A language server runs on this computer, where a device's files
        // are not.
        if !self.host.is_local() {
            return Vec::new();
        }
        intents
    }

    /// The editor edits behind the `didChange` this drain carries, oldest
    /// first, so the boundary can send content ranges instead of the whole
    /// document.
    ///
    /// Empty means the transition cannot be described as ranges — a buffer
    /// rebuilt wholesale, a keystroke this runtime does not model — and the
    /// caller must send the full text, which [`LspIntent::Change`] carries
    /// regardless.
    ///
    /// Drain *after* [`RepositoryRuntime::take_lsp_intents`]: that call is
    /// what materialises the change these edits describe.
    #[must_use]
    pub fn take_lsp_edits(&mut self) -> Vec<LspTextEdit> {
        if !std::mem::replace(&mut self.lsp_edits_exact, true) {
            self.lsp_edits.clear();
            return Vec::new();
        }
        std::mem::take(&mut self.lsp_edits)
    }

    /// Identity of the open buffer at the LSP boundary, if the application
    /// gave it one.
    #[must_use]
    pub fn lsp_document(&self) -> Option<LspDocumentId> {
        self.lsp_document
    }

    /// Records the identity the application minted for the open buffer, or
    /// clears it once the buffer has been closed at the boundary.
    pub fn set_lsp_document(&mut self, doc: Option<LspDocumentId>) {
        if self.lsp_document != doc {
            self.language = EditorLanguageState::default();
        }
        self.lsp_document = doc;
    }

    /// The caret as the protocol counts it: Unicode scalars, not bytes, and
    /// lines as [`crate::lsp`] breaks them rather than as the editor does.
    ///
    /// `None` when no editable buffer is open, which is also every case where
    /// a hover or completion request would have nothing to ask about.
    #[must_use]
    pub fn cursor_position(&self) -> Option<LspPosition> {
        let DocumentState::Editable(document) = &self.document else {
            return None;
        };
        caret_position(&document.content, document.content.cursor().position)
    }

    pub fn diagnostic_navigation_available(&self) -> bool {
        self.editable_surface_visible() && !self.language.diagnostics.is_empty()
    }

    /// The caret as an external editor counts it, so the selected file opens
    /// there where the reader left it.
    ///
    /// `None` unless the selected file's own buffer is open. A buffer with
    /// unsaved edits still reports its caret, although the external editor
    /// opens the saved file: the position is then approximate, and VS Code
    /// and Zed clamp a line or column past the end to the nearest place.
    #[must_use]
    pub fn external_caret(&self) -> Option<crate::external_editor::Caret> {
        let DocumentState::Editable(document) = &self.document else {
            return None;
        };
        if self.selected_path() != Some(document.path.as_path()) {
            return None;
        }
        external_caret(&document.content, document.content.cursor().position)
    }

    pub fn set_editor_diagnostics(&mut self, diagnostics: Vec<crate::lsp::LspDiagnostic>) {
        self.language.marks = if let DocumentState::Editable(document) = &self.document {
            text_editor::Diagnostics::new(
                diagnostics
                    .iter()
                    .filter_map(|diagnostic| {
                        Some(text_editor::Diagnostic {
                            start: caret_for_position(&document.content, diagnostic.range.start)?,
                            end: caret_for_position(&document.content, diagnostic.range.end)?,
                            severity: diagnostic.severity,
                        })
                    })
                    .collect(),
            )
        } else {
            text_editor::Diagnostics::default()
        };
        if self.language.hover_diagnostic.is_some() {
            self.dismiss_editor_results();
        }
        self.language.diagnostics = diagnostics;
        self.language.selected_diagnostic = None;
    }

    pub(super) fn navigate_diagnostic(&mut self, forward: bool) {
        let Some(at) = self.cursor_position() else {
            return;
        };
        let mut order: Vec<_> = self
            .language
            .diagnostics
            .iter()
            .enumerate()
            .map(|(index, item)| (item.range.start, index))
            .collect();
        order.sort_by_key(|entry| entry.0);
        if order.is_empty() {
            return;
        }
        let current = self.language.selected_diagnostic.and_then(|selected| {
            order
                .iter()
                .position(|(position, index)| *index == selected && *position == at)
        });
        let next = if let Some(current) = current {
            if forward {
                (current + 1) % order.len()
            } else {
                (current + order.len() - 1) % order.len()
            }
        } else if forward {
            order
                .iter()
                .position(|(position, _)| *position > at)
                .unwrap_or(0)
        } else {
            order
                .iter()
                .rposition(|(position, _)| *position < at)
                .unwrap_or(order.len() - 1)
        };
        let (position, index) = order[next];
        let diagnostic = self.language.diagnostics[index].clone();
        if self.move_cursor_to(position) {
            self.dismiss_editor_results();
            // Diagnostic.message is plain text, not MarkupContent. In
            // particular HTML/metadata-looking text must not hide a truncation
            // marker or the explicit full-copy control.
            self.set_editor_hover(None, Some(position));
            self.language.hover_diagnostic = Some(diagnostic);
            self.language.selected_diagnostic = Some(index);
        }
    }

    pub fn set_editor_completions(&mut self, items: Vec<LspCompletionItem>) {
        self.language.selected = items.iter().position(|item| item.preselect).unwrap_or(0);
        self.language.completion_popup = true;
        self.language.completion_epoch = CompletionEpoch::new();
        self.language.completions = items.into_iter().map(Arc::new).collect();
        self.language.hide_hover();
    }

    /// Cache the same response for a host that renders its own completion list.
    pub fn set_editor_completion_list(&mut self, items: Vec<LspCompletionItem>) {
        self.set_editor_completions(items);
        self.language.completion_popup = false;
    }

    pub fn editor_completion_targets(&self, card: CardId) -> Vec<CompletionTarget> {
        let Some(first) = self.completion_target(card, 0) else {
            return Vec::new();
        };
        self.language
            .completions
            .iter()
            .enumerate()
            .map(|(index, item)| CompletionTarget {
                identity: first.identity.clone(),
                document: first.document,
                revision: first.revision,
                epoch: first.epoch,
                index,
                item: item.clone(),
            })
            .collect()
    }

    pub fn set_editor_hover(&mut self, markdown: Option<&str>, at: Option<LspPosition>) {
        if let Some(raw) = markdown {
            self.language.hover_diagnostic = None;
            self.language.hover_visible = true;
            let same = self.language.hover_source.as_deref() == Some(raw);
            if !same {
                self.language.hover = crate::code_fence::parse(raw);
                self.language.hover_source = (raw.len() <= HOVER_CACHE_BYTES).then(|| raw.into());
            }
            if !same
                || self.language.hover_fences.theme() != Some(self.syntax_theme)
                || self.language.hover_fences.was_evicted()
            {
                self.language
                    .hover_fences
                    .sync(self.syntax_theme, [&self.language.hover]);
            }
        } else {
            self.language.hide_hover();
        }
        self.language.hover_at = at.and_then(|at| match &self.document {
            DocumentState::Editable(document) => caret_for_position(&document.content, at),
            _ => None,
        });
    }

    /// Changes even for an accepted no-op caret action or a Find round trip.
    /// Controllers use it to retire pending answers without changing text versions.
    pub fn editor_completion_intent(&self) -> u64 {
        self.completion_intent
    }

    pub fn dismiss_editor_results(&mut self) {
        self.language
            .retire_completions(&mut self.completion_intent);
        self.language.hide_hover();
    }

    /// Moves the caret to a protocol position, for jump-to-location.
    ///
    /// Reports whether the position named a line this buffer has; a character
    /// past the end of that line clamps to its end. The caller is responsible
    /// for only passing [`crate::lsp::LspCoordinates::Scalar`] positions: a
    /// location whose target file was not open at the LSP boundary still
    /// carries UTF-16 code units, and this runtime has no way to tell the two
    /// apart from an [`LspPosition`] alone.
    pub fn move_cursor_to(&mut self, at: LspPosition) -> bool {
        let position = match &self.document {
            DocumentState::Editable(document) => caret_for_position(&document.content, at),
            _ => None,
        };
        let Some(position) = position else {
            return false;
        };
        self.language
            .retire_completions(&mut self.completion_intent);
        let DocumentState::Editable(document) = &mut self.document else {
            unreachable!("the validated editor remains mounted");
        };
        // Typing after a jump is a new undo step, like typing after a click.
        document.history.seal();
        document.content.set_cursor(text_editor::Cursor {
            position,
            selection: None,
        });
        true
    }
    /// Where the caret is, for a status readout, while the buffer is on
    /// screen. A Markdown preview, a diff or a file with no text has no
    /// caret to report.
    pub fn caret_status(&self) -> Option<CaretStatus> {
        if !self.editable_surface_visible() {
            return None;
        }
        let DocumentState::Editable(document) = &self.document else {
            return None;
        };
        let cursor = document.content.cursor();
        let characters = |line: usize, column: usize| {
            document
                .content
                .with_line(line, |text, _| {
                    text[..char_boundary(text, column)].chars().count()
                })
                .unwrap_or(0)
        };
        let position = cursor.position;
        let column = characters(position.line, position.column);
        let selected = cursor.selection.and_then(|anchor| {
            if anchor.line == position.line {
                let other = characters(anchor.line, anchor.column);
                (other != column).then(|| SelectionExtent::Characters(other.abs_diff(column)))
            } else {
                // A selection that ends at the start of a line, as selecting
                // whole lines by dragging or Shift+Down leaves it, doesn't
                // take in that line.
                let end = if anchor.line > position.line {
                    anchor
                } else {
                    position
                };
                let touched = anchor.line.abs_diff(position.line) + usize::from(end.column > 0);
                Some(SelectionExtent::Lines(touched))
            }
        });
        Some(CaretStatus {
            line: position.line + 1,
            column: column + 1,
            lines: document.content.line_count(),
            selected,
        })
    }

    /// Whether the selected file is still being read.
    pub fn document_opening(&self) -> bool {
        matches!(self.document, DocumentState::Loading { .. })
    }

    /// How many lines the open buffer has, or `None` without one.
    pub fn line_count(&self) -> Option<usize> {
        match &self.document {
            DocumentState::Editable(document) => Some(document.content.line_count()),
            _ => None,
        }
    }

    /// Moves the caret to `line`, and to `column` on it, both counted from
    /// one as [`CaretStatus`] shows them, and scrolls that line to the middle
    /// of the view. A line past the end goes to the last line, and a column
    /// past the end of its line to the line's end.
    ///
    /// A Markdown preview or a diff switches back to the buffer, since the
    /// reader asked to see a line of it. Returns `None` when there is no
    /// buffer to move in, or it can't be shown yet, as while a save holds
    /// the preview or a comparison with the file on disk covers it;
    /// otherwise the task that shows and focuses it.
    pub fn go_to_line(
        &mut self,
        card: CardId,
        line: usize,
        column: Option<usize>,
    ) -> Option<Task<RepositoryAction>> {
        let shown = self.show_buffer_for_jump(card).ok()?;
        let DocumentState::Editable(document) = &mut self.document else {
            return None;
        };
        let line = line
            .saturating_sub(1)
            .min(document.content.line_count().saturating_sub(1));
        let column = column.map_or(0, |column| {
            document
                .content
                .with_line(line, |text, _| {
                    text.char_indices()
                        .nth(column.saturating_sub(1))
                        .map_or(text.len(), |(byte, _)| byte)
                })
                .unwrap_or(0)
        });
        // Typing after the jump is a new undo step, as after a click.
        document.history.seal();
        document.content.set_cursor(text_editor::Cursor {
            position: text_editor::Position { line, column },
            selection: None,
        });
        document.content.center_caret();
        Some(Task::batch([shown, self.focus_editor(card)]))
    }

    /// Shows the buffer with its caret at `at` and gives it the keyboard, for
    /// a jump the reader asked for from a list of locations, such as a
    /// diagnostic.
    ///
    /// A buffer behind Preview or Diff is brought on screen first: a caret
    /// moved there would land where nobody can see it, and the keystrokes
    /// that follow would go nowhere. Nothing changes when it is refused.
    pub fn reveal_position(
        &mut self,
        card: CardId,
        at: LspPosition,
    ) -> Result<Task<RepositoryAction>, RevealRefusal> {
        let fits = matches!(
            &self.document,
            DocumentState::Editable(document) if caret_for_position(&document.content, at).is_some()
        );
        if !fits {
            return Err(RevealRefusal::NotInBuffer);
        }
        let shown = self.show_buffer_for_jump(card)?;
        self.move_cursor_to(at);
        Ok(Task::batch([shown, self.focus_editor(card)]))
    }

    /// Brings the buffer on screen for a jump the reader asked for, from
    /// Preview or Diff, before the caret moves there.
    ///
    /// Refused while a comparison with the file on disk stands over the
    /// buffer, or while a save holds the preview. The jump, not Find, then
    /// decides where the caret goes: a search started on the way back from
    /// the preview must not, once it finishes, select a match near where the
    /// caret was before the jump.
    pub(super) fn show_buffer_for_jump(
        &mut self,
        card: CardId,
    ) -> Result<Task<RepositoryAction>, RevealRefusal> {
        if !matches!(self.document, DocumentState::Editable(_)) {
            return Err(RevealRefusal::NotInBuffer);
        }
        // Refused before anything switches, so a refusal changes nothing.
        if self.current_disk_comparison().is_some()
            || (!self.editable_surface_visible() && self.is_saving())
        {
            return Err(RevealRefusal::Busy);
        }
        let mut tasks = Vec::new();
        if self.source_surface != SourceSurface::Editor {
            tasks.push(self.update(RepositoryAction::ApplySourceSurface { card, diff: false }));
        }
        if self.markdown_mode == MarkdownMode::Preview {
            tasks.push(self.update(RepositoryAction::ApplyMarkdownMode {
                card,
                preview: false,
            }));
        }
        if !self.editable_surface_visible() {
            return Err(RevealRefusal::Busy);
        }
        self.find_select_on_finish = false;
        self.language
            .retire_completions(&mut self.completion_intent);
        Ok(Task::batch(tasks))
    }

    /// Keep the search focus policy while allowing normal buffer editing.
    pub fn set_search_mode(&mut self, enabled: bool) {
        self.search_mode = enabled;
    }

    pub fn set_find_preferences(
        &mut self,
        options: crate::editor_search::FindOptions,
        preserve_case: bool,
    ) {
        self.replace_preserve_case = preserve_case;
        if self.find_options != options {
            self.find_options = options;
            self.refresh_find_matches();
        }
        if let Some(active) = &self.find_replacement
            && !self.replacement_is_current(active)
        {
            active.cancellation.cancel();
        }
    }

    /// Apply shared preferences and dispatch any refreshed asynchronous search.
    pub fn update_find_preferences(
        &mut self,
        card: CardId,
        options: crate::editor_search::FindOptions,
        preserve_case: bool,
    ) -> Task<RepositoryAction> {
        self.set_find_preferences(options, preserve_case);
        self.find_task(card)
    }

    pub fn find_preferences(&self) -> (crate::editor_search::FindOptions, bool) {
        (self.find_options, self.replace_preserve_case)
    }

    pub(super) fn current_selection_scope(&self) -> Option<FindScope> {
        let (DocumentState::Editable(document)
        | DocumentState::Loading {
            predecessor: Some(document),
        }) = &self.document
        else {
            return None;
        };
        let cursor = document.content.selected_cursor();
        let anchor = cursor.selection?;
        let first = (anchor.line, anchor.column);
        let last = (cursor.position.line, cursor.position.column);
        (first != last).then(|| (first.min(last), first.max(last)))
    }

    /// Selects one case-insensitive occurrence in the open buffer and returns
    /// the total number of occurrences.
    pub fn select_text_match(&mut self, query: &str, occurrence: usize) -> Option<usize> {
        let DocumentState::Editable(document) = &self.document else {
            return None;
        };
        let key = FindKey {
            options: crate::editor_search::FindOptions::default(),
            selection: None,
            generation: self.generation,
            revision: document.revision,
            query: query.to_owned(),
        };
        if self.find_cache.as_ref() != Some(&key) {
            self.find_matches = document
                .content
                .find_matches_with(query, Default::default())
                .ok()?;
            self.find_cache = Some(key);
        }
        self.select_cached_match(occurrence)
    }

    pub(super) fn select_cached_match(&mut self, occurrence: usize) -> Option<usize> {
        if !self.editable_surface_visible() {
            return None;
        }
        self.language
            .retire_completions(&mut self.completion_intent);
        let DocumentState::Editable(document) = &mut self.document else {
            unreachable!("the validated editor remains mounted");
        };
        document.history.seal();
        let total = self.find_matches.len();
        if total == 0 {
            document
                .content
                .perform(text_editor::Action::ClearSelection);
            return None;
        }
        let (start, end) = self
            .find_matches
            .get(occurrence % total)
            .expect("current find occurrence");
        document.content.move_to(text_editor::Cursor {
            position: end,
            selection: Some(start),
        });
        Some(total)
    }

    /// Selects the first case-insensitive occurrence in the open buffer.
    pub fn select_text(&mut self, query: &str) -> bool {
        self.select_text_match(query, 0).is_some()
    }

    /// The focus target of the editable buffer while that buffer is the
    /// surface actually on screen, and `None` while it is not.
    #[must_use]
    pub fn editor_focus_target(&self, card: CardId) -> Option<widget::Id> {
        self.editable_surface_visible()
            .then(|| editor_focus_id(card))
    }

    /// The focus target of the rendered preview while it is the surface on
    /// screen, so the keyboard scrolls it, and `None` while it is not.
    #[must_use]
    pub fn preview_focus_target(&self, card: CardId) -> Option<widget::Id> {
        (matches!(self.document, DocumentState::Editable(_))
            && self.source_surface == SourceSurface::Editor
            && self.markdown_mode == MarkdownMode::Preview
            && self.current_disk_comparison().is_none())
        .then(|| preview_focus_id(card))
    }

    /// Where the keyboard goes when the reader arrives at this pane: the
    /// buffer in Edit, the rendered document in Preview.
    #[must_use]
    pub fn content_focus_target(&self, card: CardId) -> Option<widget::Id> {
        self.editor_focus_target(card)
            .or_else(|| self.preview_arrival_target(card))
    }

    /// The preview's keyboard target for a reader arriving at it, except
    /// that an open find strip over it keeps the keyboard, as it does over
    /// the buffer.
    pub(super) fn preview_arrival_target(&self, card: CardId) -> Option<widget::Id> {
        self.preview_focus_target(card).map(|preview| {
            if self.find_open {
                find_focus_id(card)
            } else {
                preview
            }
        })
    }

    /// Gives the keyboard to the surface on screen, as
    /// [`Self::content_focus_target`] names it.
    pub fn focus_content<Message: 'static>(&self, card: CardId) -> Task<Message> {
        self.content_focus_target(card)
            .map_or_else(Task::none, iced::widget::operation::focus)
    }

    /// Apply a history visit only to this load. A later open clears the pending position.
    pub fn restore_opening_editor(&mut self, editor: crate::model::EditorNavigation) {
        if matches!(self.document, DocumentState::Loading { .. })
            && let Some(file) = &self.selected
        {
            self.pending_editor_navigation = Some((file.path.clone(), editor));
        }
    }

    /// Goes to `line` and `column`, counted as [`Self::go_to_line`] counts
    /// them, once the file now loading arrives. A later open drops it.
    pub fn go_to_line_on_open(&mut self, line: usize, column: Option<usize>) {
        if matches!(self.document, DocumentState::Loading { .. })
            && let Some(file) = &self.selected
        {
            self.pending_line = Some((file.path.clone(), line, column));
        }
    }

    pub fn restores_editor_navigation(&self, identity: &AsyncIdentity) -> bool {
        self.accepts_selected(identity)
            && self
                .pending_editor_navigation
                .as_ref()
                .is_some_and(|(path, _)| path == &identity.path)
    }

    /// An accepted foreground buffer keeps its focus handoff until the app can
    /// mount it. Reading the file can finish before the first viewport arrives.
    pub fn take_restored_editor_focus(&mut self, card: CardId) -> Option<widget::Id> {
        let identity = self.pending_editor_focus.as_ref()?;
        if identity.card != card || !self.accepts_selected(identity) {
            self.pending_editor_focus = None;
            return None;
        }
        let target = self.loaded_focus_target(card)?;
        self.pending_editor_focus = None;
        Some(target)
    }

    /// Puts the open buffer's caret and view where the pending navigation
    /// names, when it names the open file, answering whether it did.
    pub(super) fn apply_pending_editor_navigation(&mut self) -> bool {
        let Some((path, editor)) = self.pending_editor_navigation.take() else {
            return false;
        };
        let DocumentState::Editable(document) = &mut self.document else {
            return false;
        };
        if !self.selected.as_ref().is_some_and(|file| file.path == path) {
            return false;
        }
        let position = |position: crate::model::EditorPosition| text_editor::Position {
            line: position.line,
            column: position.column,
        };
        document.content.set_cursor(text_editor::Cursor {
            position: position(editor.caret),
            selection: editor.selection.map(position),
        });
        self.viewports.editor = text_editor::ScrollPosition {
            line: editor.scroll_line,
            vertical: editor.scroll_vertical,
            horizontal: editor.scroll_horizontal,
        };
        // A navigation names the place to read.
        self.viewports.editor_moved = true;
        true
    }

    /// Whether the buffer a Reload keeps on screen holds something the file
    /// on disk does not: unsaved edits or a disk problem. A read that cannot
    /// replace such a buffer leaves it, and nothing may navigate it away
    /// meanwhile. A clean one is only the file being read, and blocks
    /// nothing.
    pub(super) fn reload_holds_edits(&self) -> bool {
        matches!(
            &self.document,
            DocumentState::Loading {
                predecessor: Some(document)
            } if document.holds_edits()
        )
    }

    /// Whether the pending explicit Reload still owns its predecessor.
    pub fn retains_reload_buffer(&self) -> bool {
        matches!(
            &self.document,
            DocumentState::Loading {
                predecessor: Some(_)
            }
        )
    }

    /// The control a completed read restores when no other control owns input.
    /// A retained Reload keeps a focused Find field with its predecessor.
    pub fn loaded_focus_target(&self, card: CardId) -> Option<widget::Id> {
        self.editor_focus_target(card)
            .map(|editor| match self.last_editor_input {
                EditorInput::Replace if self.find_open && self.replace_open => {
                    replace_focus_id(card)
                }
                EditorInput::Find | EditorInput::Replace if self.find_open => find_focus_id(card),
                _ => editor,
            })
            .or_else(|| self.preview_arrival_target(card))
    }

    /// Whether the editable buffer is the surface actually on screen.
    ///
    /// Only Edit mounts it. The comparison surface renders the diff model, and
    /// Markdown preview renders the parsed document, so neither has a buffer
    /// to focus or search.
    pub fn editable_surface_visible(&self) -> bool {
        let DocumentState::Editable(_) = &self.document else {
            return false;
        };
        self.source_surface == SourceSurface::Editor && self.markdown_mode != MarkdownMode::Preview
    }

    /// Whether an editable document's rendered preview is on screen, which
    /// Find then searches in place of the buffer. A diagram file's preview
    /// is a picture, with no text to search.
    pub(super) fn preview_surface_visible(&self) -> bool {
        let DocumentState::Editable(document) = &self.document else {
            return false;
        };
        self.source_surface == SourceSurface::Editor
            && self.markdown_mode == MarkdownMode::Preview
            && self.current_disk_comparison().is_none()
            && !preview::standalone(&document.path)
    }

    /// Whether Find has text on screen to search: the buffer, or its
    /// rendered preview. A shell disables its Find command otherwise.
    #[must_use]
    pub fn find_available(&self) -> bool {
        self.editable_surface_visible() || self.preview_surface_visible()
    }

    /// Gives the keyboard to the editable buffer.
    ///
    /// Moving the caret is not enough on its own to *show* a jump: an
    /// unfocused [`text_editor`] draws no caret at all, so a jump into a
    /// buffer the user has not clicked into lands invisibly. Callers that
    /// move the caret programmatically chain this after it.
    pub fn focus_editor<Message: 'static>(&self, card: CardId) -> Task<Message> {
        self.editor_focus_target(card)
            .map_or_else(Task::none, iced::widget::operation::focus)
    }

    /// Whether the find strip is mounted over the open buffer.
    ///
    /// The shell consults this to route Ctrl+F and Escape: a card already
    /// showing find owns them, and one that is not leaves them to the
    /// project-wide meaning.
    #[must_use]
    pub fn find_is_open(&self) -> bool {
        self.find_open
    }

    /// Current selected match (zero based) and total, after the current
    /// query and buffer revision have settled. Pending or closed Find has
    /// no current result; a settled query without matches returns `(0, 0)`.
    pub fn find_match_position(&self) -> Option<(usize, usize)> {
        (self.find_open && self.find_cache.as_ref() == self.wanted_find().as_ref())
            .then_some((self.find_index, self.find_total))
    }

    /// Whether the find strip shows its Replace row.
    #[must_use]
    pub fn replace_is_open(&self) -> bool {
        self.find_open && self.replace_open
    }

    pub fn find_input_is_focused(&self) -> bool {
        self.find_open && self.find_input_focused
    }

    /// Mounts the find strip and selects the occurrence the user is looking
    /// at.
    ///
    /// Seeding from the selection is why Ctrl+F feels instant, and starting
    /// from the caret rather than from occurrence zero is why it does not
    /// throw a reader a thousand lines back up the file. A selection
    /// spanning lines seeds nothing: this search is a substring search, and
    /// a paragraph is not a term anyone meant to look for.
    pub(super) fn open_find(&mut self, card: CardId) -> Task<RepositoryAction> {
        if !self.find_available() {
            return Task::none();
        }
        self.last_editor_input = EditorInput::Find;
        if self.find_open {
            return iced::widget::operation::focus(find_focus_id(card));
        }
        if self.preview_surface_visible() {
            // The preview has no caret to start from, so the search starts
            // where the reader is looking, once the update after this one
            // has searched and drawn the matches.
            self.find_open = true;
            self.set_search_mode(true);
            self.preview_find_reveal = preview_find::Reveal::FromView;
            return iced::widget::operation::focus(find_focus_id(card));
        }
        if let Some(selection) = self.selected_text()
            && !selection.trim().is_empty()
            && !selection.contains('\n')
        {
            self.find_query = selection;
        }
        self.find_selection_candidate = self.current_selection_scope();
        self.find_open = true;
        self.set_search_mode(true);
        self.select_find_from_caret();
        iced::widget::operation::focus(find_focus_id(card))
    }

    /// Selects the first match at or after the caret's selection. A search
    /// still running elsewhere keeps that origin and selects from it when it
    /// finishes, rather than from wherever the caret is by then.
    pub(super) fn select_find_from_caret(&mut self) {
        if let DocumentState::Editable(document) = &self.document {
            let cursor = document.content.cursor();
            let origin = cursor.selection.map_or(cursor.position, |anchor| {
                if (anchor.line, anchor.column) < (cursor.position.line, cursor.position.column) {
                    anchor
                } else {
                    cursor.position
                }
            });
            self.find_origin = Some((origin.line, origin.column));
            self.find_origin_past_empty = false;
        }
        self.prepare_find_matches();
        let occurrence = self.occurrence_from_caret();
        self.select_find_match(occurrence);
        if self.find_cache.as_ref() == self.wanted_find().as_ref() {
            self.find_origin = None;
        }
    }

    /// Opens Find with its Replace row showing.
    ///
    /// The keyboard goes to the Replace field once there is something to
    /// replace, as when the selection seeded the query, and to the Find
    /// field while the query is still to be typed.
    pub(super) fn open_replace(&mut self, card: CardId) -> Task<RepositoryAction> {
        let find = self.open_find(card);
        if !self.find_open || !self.editable_surface_visible() {
            return find;
        }
        self.replace_open = true;
        if self.find_query.is_empty() {
            return find;
        }
        self.last_editor_input = EditorInput::Replace;
        iced::widget::operation::focus(replace_focus_id(card))
    }

    /// Dismisses the find strip and gives the keyboard back to what is on
    /// screen: the buffer, or the preview so it still pages from the keys.
    pub(super) fn close_find(&mut self, card: CardId) -> Task<RepositoryAction> {
        self.clear_find();
        self.focus_content(card)
    }

    /// Drops the strip and its transient match/selection state.
    pub(super) fn clear_find(&mut self) {
        self.find_open = false;
        self.find_query.clear();
        self.find_index = 0;
        self.find_total = 0;
        self.find_input_focused = false;
        self.last_editor_input = EditorInput::Source;
        self.reload_input = None;
        self.find_matches.clear();
        self.find_cache = None;
        self.find_snapshot = None;
        self.find_origin = None;
        self.find_error = None;
        self.find_selection = None;
        self.find_selection_revision = None;
        self.find_selection_candidate = None;
        self.find_select_on_finish = false;
        self.preview_find = preview_find::PreviewFind::default();
        self.preview_find_reveal = preview_find::Reveal::Nothing;
        if let Some(active) = &self.find_active {
            active.cancellation.cancel();
        }
        if let Some(active) = &self.find_replacement {
            active.cancellation.cancel();
        }
        self.set_search_mode(false);
    }

    /// Selects one occurrence and records the count that search reported,
    /// which is the only place the count is ever computed.
    pub(super) fn select_find_match(&mut self, occurrence: usize) {
        self.prepare_find_matches();
        if self.find_cache.as_ref() != self.wanted_find().as_ref() {
            // Keep the requested occurrence while a revision is re-searched;
            // an empty pending result is not a completed zero-match search.
            self.find_index = occurrence;
            self.find_select_on_finish = true;
            return;
        }
        let total = self.select_cached_match(occurrence);
        match total {
            Some(total) => {
                self.find_index = occurrence % total;
                self.find_total = total;
            }
            // No query, or none of it in the buffer: the search already
            // cleared the selection, and there is no count to show.
            None => {
                self.find_index = 0;
                self.find_total = 0;
            }
        }
    }

    pub(super) fn wanted_find(&self) -> Option<FindKey> {
        let DocumentState::Editable(document) = &self.document else {
            return None;
        };
        // Over the preview, the buffer is not what Find searches; Edit
        // searches it again on the way back.
        if self.preview_surface_visible() {
            return None;
        }
        self.find_open.then(|| FindKey {
            options: self.find_options,
            selection: self.find_selection,
            generation: self.generation,
            revision: document.revision,
            query: self.find_query.clone(),
        })
    }

    /// Small literal searches complete immediately. Regex and larger buffers
    /// scan a reusable immutable snapshot off the update thread, preserving
    /// the engine's greedy semantics rather than enabling earliest-match mode.
    pub(super) fn prepare_find_matches(&mut self) {
        let Some(wanted) = self.wanted_find() else {
            return;
        };
        if let Some(active) = &self.find_active
            && active.key != wanted
        {
            active.cancellation.cancel();
        }
        if self.find_cache.as_ref() == Some(&wanted) {
            return;
        }
        self.find_matches.clear();
        self.find_total = 0;
        self.find_error = None;
        let DocumentState::Editable(document) = &mut self.document else {
            return;
        };
        if wanted.selection.is_some() && self.find_selection_revision != Some(document.revision) {
            // Native edits, Undo, completion and other transactions can all
            // move a captured span. Never reinterpret its old coordinates as
            // a different region or widen replacement to the whole file.
            self.find_selection_candidate = None;
            self.find_error = Some(
                "The captured selection changed. Select a new range and turn Selection off and on to search it.".into(),
            );
            self.find_cache = Some(wanted);
            return;
        }
        if wanted.query.is_empty()
            || (!wanted.options.regex
                && document.content.line_count() <= 2048
                && document.content.text_len() <= 64 * 1024)
        {
            match document
                .content
                .find_matches_with(&wanted.query, wanted.options)
            {
                Ok(mut matches) => {
                    scoped_matches(&mut matches, wanted.selection);
                    self.find_matches = matches;
                }
                Err(error) => self.find_error = Some(error),
            }
            self.find_cache = Some(wanted);
        }
    }

    /// Only one CPU worker is outstanding, including after cancellation. A
    /// completed superseded query releases that slot before the latest starts.
    pub(super) fn find_task(&mut self, card: CardId) -> Task<RepositoryAction> {
        self.prepare_find_matches();
        let Some(key) = self.wanted_find() else {
            return Task::none();
        };
        if self.find_cache.as_ref() == Some(&key) || self.find_active.is_some() {
            return Task::none();
        }
        let DocumentState::Editable(document) = &self.document else {
            return Task::none();
        };
        if self
            .find_snapshot
            .as_ref()
            .is_none_or(|(generation, revision, _)| {
                *generation != key.generation || *revision != key.revision
            })
        {
            self.find_snapshot = Some((
                key.generation,
                key.revision,
                Arc::new(document.content.search_snapshot()),
            ));
        }
        let snapshot = Arc::clone(&self.find_snapshot.as_ref().unwrap().2);
        // A card can replace its runtime while an already-completed task is
        // waiting for delivery. A fresh identity fences that old callback too.
        let ticket = uuid::Uuid::new_v4();
        let cancellation = CancellationToken::new();
        self.find_active = Some(FindJob {
            key: key.clone(),
            ticket,
            cancellation: cancellation.clone(),
        });
        cosmic::task::future(async move {
            let result = tokio::task::spawn_blocking(move || {
                snapshot
                    .find_matches_with(&key.query, key.options, || cancellation.is_cancelled())
                    .map(|result| {
                        result.map(|mut matches| {
                            scoped_matches(&mut matches, key.selection);
                            matches
                        })
                    })
            })
            .await
            .map_err(|error| format!("Find worker failed: {error}"))
            .and_then(std::convert::identity);
            RepositoryAction::FindLoaded {
                card,
                ticket,
                result,
            }
        })
    }

    pub(super) fn finish_find(
        &mut self,
        ticket: uuid::Uuid,
        result: Result<Option<text_editor::MatchIndex>, String>,
    ) {
        if self
            .find_active
            .as_ref()
            .is_none_or(|active| active.ticket != ticket)
        {
            return;
        }
        let active = self.find_active.take().unwrap();
        if active.cancellation.is_cancelled() || self.wanted_find().as_ref() != Some(&active.key) {
            return;
        }
        match result {
            Ok(Some(matches)) => self.find_matches = matches,
            Ok(None) => return,
            Err(error) => self.find_error = Some(error),
        }
        self.find_cache = Some(active.key.clone());
        let occurrence = if self.find_origin.is_some() {
            self.occurrence_from_caret()
        } else {
            self.find_index
        };
        self.find_origin = None;
        if std::mem::take(&mut self.find_select_on_finish) && self.editable_surface_visible() {
            self.select_find_match(occurrence);
        } else {
            self.find_total = self.find_matches.len();
            self.find_index = self.find_index.min(self.find_total.saturating_sub(1));
        }
    }

    /// Replaces the current match, or with `all` every match, leaving the
    /// reader where they were.
    ///
    /// Replace edits the match on screen: when the caret is not on a match,
    /// as after the reader clicked elsewhere, it first selects the next one
    /// instead. Once replaced, it selects the next match after the inserted
    /// text, so pressing it again walks the file.
    ///
    /// Replace all keeps the caret and viewport on the same text, and Undo
    /// returns the caret to where it was. Up to
    /// [`RECORDED_REPLACEMENTS`] matches are edited one by one, so the
    /// history retains only what changed; denser replacements build the new
    /// text in one pass, off the update thread for a large file, and apply
    /// the span that differs.
    pub(super) fn replace_find_matches(
        &mut self,
        card: CardId,
        all: bool,
        prepared: Option<PreparedFindReplacement>,
    ) -> Task<RepositoryAction> {
        if !self.editable_surface_visible()
            || self.is_saving()
            || self.find_cache.as_ref() != self.wanted_find().as_ref()
            || self.find_matches.is_empty()
        {
            return Task::none();
        }
        if prepared.is_none() {
            if self.find_replacement.is_some() {
                return Task::none();
            }
            if all
                && self.find_matches.len() > RECORDED_REPLACEMENTS
                && matches!(&self.document, DocumentState::Editable(document) if document.content.text_len() > 64 * 1024)
            {
                return self.prepare_find_replacement(card);
            }
        }
        if !all {
            match self.match_at_caret() {
                Some(occurrence) => self.find_index = occurrence,
                None => {
                    let occurrence = self.occurrence_after_caret(true);
                    self.select_find_match(occurrence);
                    return Task::none();
                }
            }
        }
        self.language
            .retire_completions(&mut self.completion_intent);
        let DocumentState::Editable(document) = &mut self.document else {
            return Task::none();
        };
        let mut protocols = Vec::new();
        let mut advance_from = None;
        if all && prepared.is_none() && self.find_matches.len() <= RECORDED_REPLACEMENTS {
            let snapshot = document.content.search_snapshot();
            let replacements = match snapshot.replacement_edits(
                &self.find_matches,
                &self.find_query,
                &self.replace_query,
                self.find_options,
                self.replace_preserve_case,
            ) {
                Ok(edits) => edits,
                Err(error) => {
                    self.find_error = Some(error);
                    return Task::none();
                }
            };
            let before = document.content.cursor();
            let scroll = document.content.scroll_position();
            // Each edit moves the caret onto itself; the reader's own caret
            // and first visible line are carried through every one instead.
            let mut after = before;
            let mut top = text_editor::Cursor {
                position: text_editor::Position {
                    line: scroll.line,
                    column: 0,
                },
                selection: None,
            };
            let mut changes = Vec::with_capacity(replacements.len());
            // Highest first, so each match is still where search found it.
            for (start, end, inserted) in replacements.into_iter().rev() {
                let trailing_cr = trailing_carriage_return(&document.content).is_some();
                if let Some(change) = document
                    .content
                    .replace_range_recorded(start, end, &inserted)
                {
                    protocols.push(
                        if trailing_cr || trailing_carriage_return(&document.content).is_some() {
                            None
                        } else {
                            protocol_edit(&document.content, &change)
                        },
                    );
                    after = map_cursor_through(after, &change);
                    top = map_cursor_through(top, &change);
                    changes.push(change);
                }
            }
            if !changes.is_empty() {
                document.content.set_cursor(after);
                document
                    .content
                    .restore_scroll_position(text_editor::ScrollPosition {
                        line: top.position.line,
                        ..scroll
                    });
                document.history.record_group(
                    changes,
                    before,
                    document.content.cursor(),
                    Instant::now(),
                );
                document.text_changed();
            }
        } else if all {
            let (text, carried) = if let Some(prepared) = prepared {
                (prepared.text, prepared.place)
            } else {
                let snapshot = document.content.search_snapshot();
                let mut carried = CarriedPlace::capture(
                    |position| snapshot.byte_offset(position),
                    document.content.cursor(),
                    document.content.scroll_position(),
                );
                match snapshot.replace_matches_carrying(
                    &self.find_matches,
                    &self.find_query,
                    &self.replace_query,
                    self.find_options,
                    self.replace_preserve_case,
                    || false,
                    &mut carried.marks,
                ) {
                    Ok(text) => (Arc::new(text), carried),
                    Err(error) => {
                        self.find_error = Some(error);
                        return Task::none();
                    }
                }
            };
            let replaced =
                document.replace_text_in_place(text.as_str(), |content, change, cursor, scroll| {
                    // What the reader moved while the text was prepared, or
                    // what could not be carried, follows the one change.
                    let (carried_cursor, carried_scroll) = carried.place(content, cursor, scroll);
                    (
                        carried_cursor.unwrap_or_else(|| map_cursor_through(cursor, change)),
                        carried_scroll.unwrap_or_else(|| text_editor::ScrollPosition {
                            line: map_cursor_through(
                                text_editor::Cursor {
                                    position: text_editor::Position {
                                        line: scroll.line,
                                        column: 0,
                                    },
                                    selection: None,
                                },
                                change,
                            )
                            .position
                            .line,
                            ..scroll
                        }),
                    )
                });
            protocols = match replaced {
                Some(edits) => edits,
                None => {
                    // The span could not be addressed in place: paste the
                    // whole text as one step and put the reader back.
                    let cursor = document.content.cursor();
                    let scroll = document.content.scroll_position();
                    document.content.perform(text_editor::Action::SelectAll);
                    let mut edits = Vec::new();
                    if let Applied::Changed(protocol) =
                        document.apply(text_editor::Action::Edit(text_editor::Edit::Paste(text)))
                    {
                        edits.push(protocol);
                    }
                    document.content.set_cursor(cursor);
                    document.content.restore_scroll_position(scroll);
                    edits
                }
            };
            document.refresh_dirty();
        } else {
            let (start, end) = self
                .find_matches
                .get(self.find_index)
                .expect("current find occurrence");
            let limit = crate::editor_search::replacement_budget(document.content.text_len())
                - (document.content.text_len() - (end.column - start.column));
            let replacement = document.content.with_line(start.line, |line, _| {
                crate::editor_search::Replacement::new(
                    &self.find_query,
                    &self.replace_query,
                    self.find_options,
                    self.replace_preserve_case,
                )
                .and_then(|replacement| {
                    replacement.expand_bounded(line, start.column, end.column, limit)
                })
            });
            let replacement = match replacement {
                Some(Ok(replacement)) => replacement,
                Some(Err(error)) => {
                    self.find_error = Some(error);
                    return Task::none();
                }
                None => {
                    self.find_error = Some("The selected match changed; search again.".into());
                    return Task::none();
                }
            };
            document.content.move_to(text_editor::Cursor {
                position: end,
                selection: Some(start),
            });
            if let Applied::Changed(protocol) = document.apply(text_editor::Action::Edit(
                text_editor::Edit::Paste(Arc::new(replacement)),
            )) {
                protocols.push(protocol);
            }
            // The caret now ends the inserted text, or still ends the match
            // when the replacement was the same text.
            advance_from = Some(document.content.cursor().position);
        }
        let mut protocols = protocols.into_iter();
        let task = if let Some(first) = protocols.next() {
            self.push_lsp_change(first);
            if self.pending_lsp_change.is_some() {
                for protocol in protocols {
                    self.append_lsp_edit(protocol);
                }
            }
            self.markdown_task(card)
        } else {
            Task::none()
        };
        if let Some(origin) = advance_from {
            // The next match is the first one starting at or after the
            // inserted text, so a replacement that contains the query is not
            // replaced again. A pending search selects it once it settles.
            self.find_origin = Some((origin.line, origin.column));
            self.find_origin_past_empty = true;
            let occurrence = self.occurrence_from_caret();
            self.select_find_match(occurrence);
            if self.find_cache.as_ref() == self.wanted_find().as_ref() {
                self.find_origin = None;
            }
        }
        task
    }

    pub(super) fn replacement_is_current(&self, active: &FindReplacementJob) -> bool {
        !active.cancellation.is_cancelled()
            && self.wanted_find().as_ref() == Some(&active.key)
            && self.find_cache.as_ref() == Some(&active.key)
            && self.replace_query == active.replacement
            && self.replace_preserve_case == active.preserve_case
            && self.editable_surface_visible()
            && !self.is_saving()
    }

    pub(super) fn prepare_find_replacement(&mut self, card: CardId) -> Task<RepositoryAction> {
        let Some(key) = self.wanted_find() else {
            return Task::none();
        };
        let DocumentState::Editable(document) = &self.document else {
            return Task::none();
        };
        let snapshot = document.content.search_snapshot();
        let mut place = CarriedPlace::capture(
            |position| snapshot.byte_offset(position),
            document.content.cursor(),
            document.content.scroll_position(),
        );
        let matches = self.find_matches.clone();
        let replacement = self.replace_query.clone();
        let preserve_case = self.replace_preserve_case;
        let ticket = uuid::Uuid::new_v4();
        let cancellation = CancellationToken::new();
        self.find_replacement = Some(FindReplacementJob {
            key: key.clone(),
            replacement: replacement.clone(),
            preserve_case,
            ticket,
            cancellation: cancellation.clone(),
        });
        #[cfg(any(test, feature = "test-support"))]
        let pause = self.find_replacement_pause.take();
        cosmic::task::future(async move {
            let result = tokio::task::spawn_blocking(move || {
                #[cfg(any(test, feature = "test-support"))]
                if let Some((entered, release)) = pause {
                    let _ = entered.send(());
                    release
                        .recv()
                        .map_err(|_| "Replacement fixture pause disconnected.".to_string())?;
                }
                let result = snapshot.replace_matches_carrying(
                    &matches,
                    &key.query,
                    &replacement,
                    key.options,
                    preserve_case,
                    || cancellation.is_cancelled(),
                    &mut place.marks,
                );
                if cancellation.is_cancelled() {
                    return Ok(None);
                }
                result.map(|text| {
                    Some(PreparedFindReplacement {
                        text: Arc::new(text),
                        place,
                    })
                })
            })
            .await
            .map_err(|error| format!("Replacement worker failed: {error}"))
            .and_then(std::convert::identity);
            RepositoryAction::FindReplacementLoaded {
                card,
                ticket,
                result,
            }
        })
    }

    pub(super) fn finish_find_replacement(
        &mut self,
        card: CardId,
        ticket: uuid::Uuid,
        result: Result<Option<PreparedFindReplacement>, String>,
    ) -> Task<RepositoryAction> {
        if self
            .find_replacement
            .as_ref()
            .is_none_or(|active| active.ticket != ticket)
        {
            return Task::none();
        }
        let active = self.find_replacement.take().unwrap();
        if !self.replacement_is_current(&active) {
            return Task::none();
        }
        match result {
            Ok(Some(prepared)) => self.replace_find_matches(card, true, Some(prepared)),
            Ok(None) => Task::none(),
            Err(error) => {
                self.find_error = Some(error);
                Task::none()
            }
        }
    }

    /// Renews the cached count after something changed the buffer under an
    /// open find strip, clamping the selected occurrence into the new total.
    ///
    /// Without this the strip keeps claiming "3 of 7" over text that no
    /// longer contains seven of anything.
    pub(super) fn refresh_find_matches(&mut self) {
        if !self.find_open {
            return;
        }
        self.find_select_on_finish = false;
        self.prepare_find_matches();
        self.find_total = self.find_matches.len();
        if self.find_cache.as_ref() == self.wanted_find().as_ref() {
            self.find_index = self.find_index.min(self.find_total.saturating_sub(1));
        }
    }

    /// Steps to the next or previous occurrence.
    ///
    /// From the selected match, that is its neighbour. Once the reader has
    /// moved the caret elsewhere, it is the nearest match after or before
    /// the caret instead, as in other editors, rather than one beside a
    /// match they have long left.
    ///
    /// Going backwards is written against the known total rather than as
    /// `wrapping_sub`: `usize::MAX % total` is `total - 1` only when `total`
    /// divides 2^64, so a wrapped index re-selects occurrence zero for a
    /// total of three or five and Previous appears to do nothing at all.
    pub(super) fn step_find(&mut self, forward: bool) {
        if self.preview_surface_visible() {
            if self.preview_find.step(forward) {
                self.preview_find_reveal =
                    self.preview_find_reveal.max(preview_find::Reveal::Current);
            }
            return;
        }
        if self.find_total == 0 {
            return;
        }
        let occurrence = match self.match_at_caret() {
            Some(current) if forward => (current + 1) % self.find_total,
            Some(current) => current
                .checked_sub(1)
                .unwrap_or(self.find_total.saturating_sub(1)),
            None if forward => self.occurrence_after_caret(true),
            None => self
                .occurrence_after_caret(false)
                .checked_sub(1)
                .unwrap_or(self.find_total.saturating_sub(1)),
        };
        self.select_find_match(occurrence);
    }

    /// The caret's selection as a range, earlier end first.
    pub(super) fn caret_range(&self) -> Option<(text_editor::Position, text_editor::Position)> {
        let DocumentState::Editable(document) = &self.document else {
            return None;
        };
        let cursor = document.content.cursor();
        let anchor = cursor.selection.unwrap_or(cursor.position);
        Some(
            if (anchor.line, anchor.column) <= (cursor.position.line, cursor.position.column) {
                (anchor, cursor.position)
            } else {
                (cursor.position, anchor)
            },
        )
    }

    /// The match the caret's selection is exactly, which is the one Replace
    /// edits and Next and Previous step from.
    pub(super) fn match_at_caret(&self) -> Option<usize> {
        let (start, end) = self.caret_range()?;
        let key = |position: text_editor::Position| (position.line, position.column);
        let occurrence = self
            .find_matches
            .partition_point(|(found, _)| key(found) < key(start));
        self.find_matches
            .get(occurrence)
            .filter(|&(found_start, found_end)| {
                key(found_start) == key(start) && key(found_end) == key(end)
            })
            .map(|_| occurrence)
    }

    /// The first occurrence starting at or after the caret's selection: past
    /// its end going `forward`, from its start going back. Equal to the total
    /// when none does.
    pub(super) fn occurrence_after_caret(&self, forward: bool) -> usize {
        self.caret_range().map_or(0, |(start, end)| {
            let origin = if forward { end } else { start };
            self.occurrence_at((origin.line, origin.column))
        })
    }

    pub(super) fn occurrence_at(&self, origin: (usize, usize)) -> usize {
        self.find_matches
            .partition_point(|(start, _)| (start.line, start.column) < origin)
    }

    /// Which occurrence of the current query the caret is sitting at or
    /// before, and zero when the caret is past the last one — a search that
    /// runs off the end of the buffer wraps to the top.
    ///
    /// A selection is measured from its own start, so opening find on a
    /// selected word keeps that very word selected instead of jumping to the
    /// next copy of it.
    pub(super) fn occurrence_from_caret(&self) -> usize {
        if self.find_query.is_empty() {
            return 0;
        }
        let Some((start, _)) = self.caret_range() else {
            return 0;
        };
        let Some(origin) = self.find_origin else {
            return self.occurrence_at((start.line, start.column));
        };
        let occurrence = self.occurrence_at(origin);
        let empty_at_origin = self.find_origin_past_empty
            && self
                .find_matches
                .get(occurrence)
                .is_some_and(|(found, end)| (found.line, found.column) == origin && found == end);
        occurrence + usize::from(empty_at_origin)
    }

    pub(super) fn completion_target(&self, card: CardId, index: usize) -> Option<CompletionTarget> {
        let DocumentState::Editable(document) = &self.document else {
            return None;
        };
        Some(CompletionTarget {
            identity: Arc::new(AsyncIdentity {
                card,
                worktree: self.descriptor.worktree.clone(),
                path: self.selected_path()?.to_path_buf(),
                generation: self.generation,
            }),
            document: self.lsp_document()?,
            revision: document.revision,
            epoch: self.language.completion_epoch,
            index,
            item: self.language.completions.get(index)?.clone(),
        })
    }

    pub fn apply_completion_target(&mut self, card: CardId, target: &CompletionTarget) -> bool {
        if target.card() != card
            || target.epoch != self.language.completion_epoch
            || !self
                .language
                .completions
                .get(target.index)
                .is_some_and(|item| Arc::ptr_eq(item, &target.item))
            || !self.accepts_selected(&target.identity)
            || self.lsp_document() != Some(target.document)
            || !matches!(&self.document, DocumentState::Editable(document) if document.revision == target.revision)
        {
            return false;
        }
        self.apply_completion(target.item())
    }

    /// Applies a completion's edits to the open buffer.
    ///
    /// Reports whether it was applied. A completion is refused rather than
    /// half-applied when any of its edits cannot be addressed against the
    /// current buffer or when two of them overlap, because a partially applied
    /// completion is a corrupted file the user did not ask for.
    ///
    /// A snippet is inserted as its literal
    /// [`crate::lsp::LspSnippet::text`] — equal to
    /// [`LspCompletionEdit::new_text`], so the text is right — and its tab
    /// stops are not entered. `text_editor` has no multi-caret or placeholder
    /// concept to enter them with; a following pass that adds one can consume
    /// [`crate::lsp::LspSnippet::stops`], which is why they are carried this
    /// far rather than dropped at the protocol boundary.
    ///
    /// Unlike an [`crate::lsp::LspLocation`], a completion edit carries no
    /// [`crate::lsp::LspCoordinates`] to check: the manager converts every
    /// completion range against the snapshot of *this* document, so scalar
    /// coordinates are the only kind that can arrive here. There is
    /// consequently nothing to refuse on that ground, and pretending to check
    /// would only suggest the field exists.
    pub fn apply_completion(&mut self, item: &LspCompletionItem) -> bool {
        if self.source_surface != SourceSurface::Editor {
            return false;
        }
        // A keystroke recorded but not yet materialised describes the buffer
        // as it was before this completion; it has to be said first.
        self.flush_lsp_change();
        let DocumentState::Editable(document) = &mut self.document else {
            return false;
        };
        let text = document.content.text();
        // Every range is resolved against the buffer as it stands *now*,
        // before anything is applied, and the edits are then applied
        // last-first. Resolving as we go would let an earlier insertion shift
        // a later edit's range out from under it — which is how "add the `use`
        // line and complete the call" quietly writes the call into the middle
        // of the import.
        let mut edits = Vec::with_capacity(1 + item.additional_edits.len());
        for edit in std::iter::once(&item.edit).chain(&item.additional_edits) {
            let Some(span) = completion_span(&text, edit) else {
                return false;
            };
            edits.push((span, edit.new_text.as_str(), edit.range));
        }
        let primary = edits[0].0.clone();
        edits.sort_by(|left, right| left.0.start.cmp(&right.0.start));
        if edits.windows(2).any(|pair| pair[0].0.end > pair[1].0.start) {
            // Overlapping edits have no defined joint meaning; applying them
            // in either order would invent one.
            return false;
        }

        let mut updated = text.clone();
        for (span, new_text, _) in edits.iter().rev() {
            updated.replace_range(span.clone(), new_text);
        }
        // The caret belongs after the text the user chose. Edits that sit
        // before the primary one displace it by however much they inserted
        // less however much they removed; none of them can reach past
        // `primary.start`, having just been proven disjoint, so this cannot
        // underflow.
        let (inserted, removed) = edits
            .iter()
            .filter(|(span, _, _)| span.start < primary.start)
            .fold((0, 0), |(inserted, removed), (span, new_text, _)| {
                (inserted + new_text.len(), removed + (span.end - span.start))
            });
        let caret = primary.start + item.edit.new_text.len() + inserted - removed;

        // One version for the whole application: the server is told about a
        // completion as the single document transition the user performed, not
        // as one transition per edit it happened to decompose into.
        let version = document.bump_lsp_version();
        let before = document.content.cursor();
        let changes = document.splice(
            &text,
            edits
                .iter()
                .rev()
                .map(|(span, new_text, _)| (span.clone(), *new_text)),
        );
        if changes.is_none() {
            document.replace_text(&updated);
        }
        debug_assert_eq!(document.content.text(), updated);
        // Resolved against the edited buffer, so the caret lands where the
        // editor now believes that offset to be.
        let position = caret_for_offset(&document.content, caret);
        document.content.set_cursor(text_editor::Cursor {
            position,
            selection: None,
        });
        if let Some(changes) = changes {
            // One step, like the one choice the user made.
            document.history.record_group(
                changes,
                before,
                document.content.cursor(),
                Instant::now(),
            );
            document.text_changed();
        }
        if let Some(version) = version {
            // Recorded highest-range-first, the order they were applied in:
            // each range then still addresses the document the one before it
            // produced.
            self.lsp_edits
                .extend(edits.iter().rev().map(|(_, new_text, range)| LspTextEdit {
                    range: *range,
                    new_text: (*new_text).to_owned(),
                }));
            self.lsp_intents.push(LspIntent::Change {
                version,
                text: LspChangeText::Snapshot(document.content.text_snapshot()),
            });
        }
        // The one buffer mutation that does not pass through
        // `push_lsp_change`, because it owns its own version bookkeeping —
        // and therefore the one that has to renew the find count by hand.
        self.refresh_find_matches();
        true
    }

    /// Records that the open buffer became the card's LSP document, and does
    /// nothing at all when what loaded was read-only or unreadable.
    ///
    /// The path comes from the buffer rather than from the caller, so the
    /// intent cannot name a file other than the one that was opened. It is
    /// worktree-relative, as every [`AsyncIdentity`] carries it, and is joined
    /// here because a document URI cannot be built from a relative path.
    pub(super) fn push_lsp_open(&mut self, worktree: &Path) {
        self.flush_lsp_change();
        // A new baseline: ranges measured against the previous document
        // address nothing here.
        self.lsp_edits.clear();
        self.lsp_edits_exact = true;
        let DocumentState::Editable(document) = &self.document else {
            return;
        };
        self.lsp_intents.push(LspIntent::Open {
            absolute_path: worktree.join(&document.source),
            worktree: worktree.to_path_buf(),
            version: document.lsp_version,
            text: LspChangeText::Snapshot(document.content.text_snapshot()),
        });
    }

    /// Whether `path` names a row this card's file list can open.
    ///
    /// A location can resolve into a file the card has no row for - a
    /// gitignored or generated source a build script produced - or arrive
    /// while the list is still loading, and [`Self::update`]'s `OpenFile`
    /// answers both by doing nothing. A caller about to park work on that open
    /// has to know that before it waits for something that will never happen.
    #[must_use]
    pub fn can_open_file(&self, path: &Path) -> bool {
        self.file(path).map_or_else(
            || self.directory_only && crate::repository::RepoPath::parse(path).is_ok(),
            |file| !file.directory,
        )
    }

    pub fn listed_files(&self) -> &[RepositoryFile] {
        match &self.files {
            FileListState::Ready(files) => files,
            _ => &[],
        }
    }
    #[must_use]
    pub fn is_directory_only(&self) -> bool {
        self.directory_only
    }

    /// Whether the runtime compares a fetched pull request range. The
    /// working tree plays no part in that comparison, so staging and the
    /// basis switch are left out of the toolbar.
    pub fn reviews_pull_request(&self) -> bool {
        matches!(self.diff_basis, DiffBasis::PullRequest { .. })
    }

    pub fn shows_diff(&self) -> bool {
        self.source_surface == SourceSurface::Diff
    }

    pub fn selected_diff_basis(&self) -> &DiffBasis {
        &self.diff_basis
    }

    pub fn selected_path(&self) -> Option<&Path> {
        self.selected.as_ref().map(|file| file.path.as_path())
    }

    /// The file the open buffer really is, when the selected path is a
    /// symbolic link to it; `None` for a buffer that is its own file.
    ///
    /// The chrome shows this so a reader editing `AGENTS.md` can see that the
    /// keystrokes land in `CLAUDE.md`, which is also where a save will be
    /// reported by the file list.
    #[must_use]
    pub fn linked_source(&self) -> Option<&Path> {
        let source = match &self.document {
            DocumentState::Editable(document) => &document.source,
            DocumentState::Image { source, .. }
            | DocumentState::Pdf { source, .. }
            | DocumentState::ReadOnly { path: source, .. } => source,
            DocumentState::None | DocumentState::Loading { .. } | DocumentState::Failed { .. } => {
                return None;
            }
        };
        let selected = self.selected.as_ref()?;
        (*source != selected.path).then_some(source.as_path())
    }

    /// The file the open buffer's bytes belong to, when that is not the row.
    ///
    /// A refused link stays on the row: its source names the link that failed,
    /// not a file Git can compare. An editable, image, or document buffer
    /// names the target the bytes were read from.
    pub(super) fn followed_source(&self) -> Option<&Path> {
        let selected = self.selected.as_ref()?;
        let source = match &self.document {
            DocumentState::Editable(document) => &document.source,
            DocumentState::Image { source, .. } | DocumentState::Pdf { source, .. } => source,
            _ => return None,
        };
        (source != &selected.path).then_some(source.as_path())
    }

    /// Git's facts for the open buffer.
    ///
    /// A link aliases the target's row while it is open, so a diff, a gutter
    /// baseline, and stage or unstage describe that file. The selected row
    /// stays the link, which is what a result is matched against. A target
    /// the list does not name has no index facts, and staging stays hidden.
    pub(super) fn subject_file(&self) -> Option<RepositoryFile> {
        let selected = self.selected.as_ref()?;
        let Some(source) = self.followed_source() else {
            return Some(selected.clone());
        };
        Some(
            self.file(source)
                .cloned()
                .unwrap_or_else(|| RepositoryFile {
                    path: source.to_path_buf(),
                    ..RepositoryFile::default()
                }),
        )
    }

    /// The path a comparison of the open buffer asks Git to read.
    pub(super) fn diff_pathspec(&self) -> Option<PathBuf> {
        self.subject_file().map(|file| file.path)
    }

    /// Whether the open buffer's bytes live in a file other than the selected
    /// row, so that a save changes a row the list has to be asked about.
    pub(super) fn saves_elsewhere(&self) -> bool {
        matches!(&self.document, DocumentState::Editable(document) if document.source != document.path)
    }

    pub fn preview_fragment(&mut self, card: CardId, fragment: &str) -> Task<RepositoryAction> {
        if matches!(self.document, DocumentState::Loading { .. }) {
            self.pending_fragment = Some(fragment.to_owned());
            return Task::none();
        }
        if let Some(coordinates) = fragment.strip_prefix('L') {
            let (line, column) = coordinates
                .split_once(':')
                .or_else(|| coordinates.split_once('C'))
                .unwrap_or((coordinates, "1"));
            if let (Ok(line), Ok(column)) = (line.parse::<u32>(), column.parse::<u32>()) {
                self.set_surface_mode(SourceSurface::Editor, MarkdownMode::Edit);
                self.move_cursor_to(LspPosition::new(
                    line.saturating_sub(1),
                    column.saturating_sub(1),
                ));
                if let DocumentState::Editable(document) = &mut self.document {
                    document
                        .content
                        .restore_scroll_position(text_editor::ScrollPosition {
                            line: line.saturating_sub(1) as usize,
                            vertical: 0.0,
                            horizontal: 0.0,
                        });
                }
                return Task::none();
            }
        }
        let DocumentState::Editable(document) = &mut self.document else {
            return Task::none();
        };
        document.sync_language();
        if !document.markdown {
            return Task::none();
        }
        document.sync_markdown(self.syntax_theme);
        let target_heading = (!fragment.is_empty())
            .then(|| crate::markdown_links::heading_index(&document.markdown_items, fragment))
            .flatten();
        self.set_surface_mode(SourceSurface::Editor, MarkdownMode::Preview);
        if fragment.is_empty() {
            self.viewports.preview = 0.0;
            self.preview_scroll_seen.set(None);
            return Task::batch([
                self.diagram_task(card),
                iced::widget::scrollable::scroll_to(
                    self.preview_scroll_id.clone(),
                    iced::widget::scrollable::AbsoluteOffset {
                        x: None,
                        y: Some(0.0),
                    },
                ),
            ]);
        }
        let scroll = target_heading.map_or_else(Task::none, |index| {
            crate::markdown_links::scroll_to_heading(
                self.preview_scroll_id.clone(),
                crate::markdown_links::heading_id(card, index),
            )
        });
        Task::batch([scroll, self.diagram_task(card)])
    }

    /// The language the reader chose for the buffer at worktree-relative
    /// `source`, for a shell that keeps the choice across sessions.
    pub fn language_choice(&self, source: &Path) -> Option<DocumentLanguage> {
        self.language_choices
            .get(&self.descriptor.worktree.join(source))
            .copied()
    }

    /// The language the reader chose for the file this pane shows, or is
    /// opening: the open buffer's own choice, which follows a symbolic link
    /// to the file it names, including a buffer kept while a reload of it is
    /// read, or else the choice kept for the selected path.
    pub fn shown_language_choice(&self) -> Option<DocumentLanguage> {
        match &self.document {
            DocumentState::Editable(document)
            | DocumentState::Loading {
                predecessor: Some(document),
            } => document.chosen_language(),
            _ => self
                .selected_path()
                .and_then(|path| self.language_choice(path)),
        }
    }

    /// Restores a language chosen in an earlier session, before the buffer
    /// at worktree-relative `source` is opened.
    pub fn restore_language_choice(&mut self, source: &Path, language: DocumentLanguage) {
        self.language_choices
            .insert(self.descriptor.worktree.join(source), language);
    }

    /// The open buffer's language as the toolbar offers it: whether it reads
    /// as Markdown and what the reader chose, or `None` when its name decides
    /// and there is nothing to choose.
    pub(super) fn language_offer(&self) -> Option<(bool, Option<DocumentLanguage>)> {
        match &self.document {
            DocumentState::Editable(document) if document.language != LanguageSource::Name => {
                Some((document.markdown, document.chosen_language()))
            }
            _ => None,
        }
    }

    /// The live buffer, or nothing while no editable document is open.
    pub fn editor_text(&self) -> Option<String> {
        match &self.document {
            DocumentState::Editable(document) => Some(document.content.text()),
            _ => None,
        }
    }

    pub fn selected_staging_selection(
        &self,
        stage: bool,
    ) -> Option<crate::repository::PathSelection> {
        use crate::repository::{PathSelection, RepoPath};
        let file = self.subject_file()?;
        if self.mutation_refresh_pending
            || self.blocks_navigation()
            || !(if stage { file.unstaged } else { file.staged })
        {
            return None;
        }
        let old_path = if stage {
            &file.unstaged_old_path
        } else {
            &file.staged_old_path
        };
        Some(PathSelection {
            path: RepoPath::parse(file.path.as_os_str()).ok()?,
            old_path: old_path
                .as_ref()
                .and_then(OldPath::rename_source)
                .map(|path| RepoPath::parse(path.as_os_str()))
                .transpose()
                .ok()?,
        })
    }

    /// The comparison the surface would act on: the current one for the
    /// selected basis, never one retained while it reloads.
    pub(super) fn current_diff_model(&self) -> Option<&DiffModel> {
        match self.diff_state(&self.diff_basis) {
            Some(DiffState::Ready(RenderedDiff::Text { model, .. }, _)) => Some(model),
            _ => None,
        }
    }

    /// Which hunk actions the comparison on screen offers, enabled or not.
    pub(super) fn hunk_offers(&self) -> HunkOffers {
        if self.directory_only || self.reviews_pull_request() || self.basis_resolution.is_some() {
            return HunkOffers::default();
        }
        match self.diff_basis {
            DiffBasis::IndexToWorktree => HunkOffers {
                stage: Some(true),
                // Reverting edits the buffer, so it needs one, and one whose
                // text this comparison was computed from.
                revert: matches!(self.document, DocumentState::Editable(_))
                    && self
                        .current_diff_model()
                        .is_some_and(|model| !model.changes_existence()),
            },
            DiffBasis::HeadToIndex => HunkOffers {
                stage: Some(false),
                revert: false,
            },
            _ => HunkOffers::default(),
        }
    }

    /// Whether the comparison on screen describes the buffer as it is now.
    /// A live comparison lags typing by its debounce; a hunk taken from a
    /// superseded one would name lines that have since moved.
    /// Records that a Git mutation of this worktree was admitted. Hunk
    /// actions stand down until the host reports it finished and the refresh
    /// after it lands: reverting a hunk the mutation is staging would
    /// otherwise leave the index and the file disagreeing.
    pub fn index_mutation_started(&mut self) {
        self.index_mutation_in_flight = true;
    }

    /// Records that the admitted Git mutation finished, whatever it did. The
    /// host follows this with [`Self::refresh_after_mutation`].
    pub fn index_mutation_finished(&mut self) {
        self.index_mutation_in_flight = false;
    }

    pub(super) fn hunks_current(&self) -> bool {
        !self.index_mutation_in_flight
            && !self.mutation_refresh_pending
            && self.current_diff_model().is_some()
            && (!self.editable_working_diff() || self.working_model_current())
    }

    pub(super) fn can_revert_hunks(&self) -> bool {
        self.hunk_offers().revert && self.hunks_current() && !self.is_saving()
    }

    pub(super) fn can_stage_hunks(&self) -> bool {
        self.hunk_offers().stage.is_some() && self.hunks_current() && !self.blocks_navigation()
    }

    /// What staging (`stage`) or unstaging `hunk` of the comparison on
    /// screen asks Git to do, or `None` when it cannot be done now.
    ///
    /// A file that one side lacks is a single hunk that creates or deletes
    /// it, which the whole-file action already records with the right mode
    /// and filters; every other hunk is a patch applied to the index alone.
    pub fn hunk_staging(&self, hunk: &HunkRef, stage: bool) -> Option<HunkStaging> {
        use crate::repository::{IndexPatchRequest, RepoPath};
        if !self.can_stage_hunks() || self.hunk_offers().stage != Some(stage) {
            return None;
        }
        let model = self.current_diff_model()?;
        let index = model.hunk_index(hunk)?;
        if model.changes_existence() {
            return self
                .selected_staging_selection(stage)
                .map(HunkStaging::File);
        }
        // Staging patches the index shown as the old side, unstaging the
        // one shown as the new side; staged lines come from the working file.
        let (target, index_text) = if stage {
            (PatchTarget::Before, &model.before)
        } else {
            (PatchTarget::After, &model.after)
        };
        Some(HunkStaging::Patch(IndexPatchRequest {
            worktree: self.descriptor.worktree.clone(),
            path: RepoPath::parse(self.diff_pathspec()?.as_os_str()).ok()?,
            index: index_text.to_string(),
            hunks: model.hunk_patch(index, target)?,
            worktree_text: stage.then(|| model.after.to_string()),
        }))
    }

    pub(super) fn revert_hunk(&mut self, card: CardId, hunk: &HunkRef) -> Task<RepositoryAction> {
        if !self.can_revert_hunks() {
            return Task::none();
        }
        let Some(model) = self.current_diff_model() else {
            return Task::none();
        };
        let Some((span, restored)) = model
            .hunk_index(hunk)
            .and_then(|index| model.hunk_reversal(index))
        else {
            return Task::none();
        };
        let restored = restored.to_owned();
        let DocumentState::Editable(document) = &mut self.document else {
            return Task::none();
        };
        // The comparison is current, so its new side is this buffer's text
        // and the span addresses it.
        let start = caret_for_offset(&document.content, span.start);
        let end = caret_for_offset(&document.content, span.end);
        self.language
            .retire_completions(&mut self.completion_intent);
        document.content.move_to(text_editor::Cursor {
            position: end,
            selection: ((start.line, start.column) != (end.line, end.column)).then_some(start),
        });
        let edit = if restored.is_empty() {
            text_editor::Edit::Delete
        } else {
            text_editor::Edit::Paste(Arc::new(restored))
        };
        if let Applied::Changed(protocol) = document.apply(text_editor::Action::Edit(edit)) {
            self.push_lsp_change(protocol);
        }
        Task::batch([self.markdown_task(card), self.working_diff_task(card)])
    }

    /// Re-announces the open buffer to a replaced language-server manager.
    ///
    /// A manager's server set is fixed at construction, so a changed
    /// configuration is a new manager holding no documents. Without this the
    /// buffer stays open on screen while the servers it is checked against know
    /// nothing about it, and no diagnostic arrives until the next keystroke.
    pub fn resync_lsp(&mut self) {
        let worktree = self.descriptor.worktree.clone();
        self.push_lsp_open(&worktree);
    }

    /// Arms the Markdown preview's parse, coalescing a burst of edits into
    /// one parse once typing stops.
    ///
    /// Shaped like [`RepositoryRuntime::working_diff_task`]: at most one
    /// timer exists at a time and it always observes the latest deadline,
    /// so continuous typing in a large Markdown file parses once rather than
    /// once per character.
    pub(super) fn markdown_task(&mut self, card: CardId) -> Task<RepositoryAction> {
        let DocumentState::Editable(document) = &self.document else {
            return Task::none();
        };
        // The edit surface reads nothing parsed, but highlights a nameless
        // buffer in the language its content reads as.
        let due = if self.markdown_mode == MarkdownMode::Preview {
            document.markdown_stale
        } else {
            document.language_stale()
        };
        if !due {
            return Task::none();
        }
        self.markdown_debounce.deadline = Some(Instant::now() + MARKDOWN_DEBOUNCE);
        if self.markdown_debounce.timer.is_some() {
            return Task::none();
        }
        self.markdown_debounce.next_ticket =
            self.markdown_debounce.next_ticket.wrapping_add(1).max(1);
        let ticket = self.markdown_debounce.next_ticket;
        self.markdown_debounce.timer = Some(ticket);
        cosmic::task::future(async move {
            tokio::time::sleep(MARKDOWN_DEBOUNCE).await;
            RepositoryAction::MarkdownDue { card, ticket }
        })
    }

    pub(super) fn finish_markdown(&mut self, card: CardId, ticket: u64) -> Task<RepositoryAction> {
        if self.markdown_debounce.timer != Some(ticket) {
            return Task::none();
        }
        self.markdown_debounce.timer = None;
        if self
            .markdown_debounce
            .deadline
            .is_some_and(|deadline| Instant::now() < deadline)
        {
            // Typing continued while this timer ran; wait out the newer
            // deadline instead of parsing a document about to change again.
            return self.markdown_task(card);
        }
        self.markdown_debounce.deadline = None;
        if let DocumentState::Editable(document) = &mut self.document {
            if self.markdown_mode == MarkdownMode::Preview {
                document.sync_markdown(self.syntax_theme);
            } else {
                // The parse waits for the preview to be mounted.
                document.sync_language();
            }
        }
        self.diagram_task(card)
    }

    pub(super) fn diagram_task(&mut self, card: CardId) -> Task<RepositoryAction> {
        if self.markdown_mode != MarkdownMode::Preview {
            return Task::none();
        }
        let DocumentState::Editable(document) = &mut self.document else {
            return Task::none();
        };
        if document.diagram_pending.is_some() {
            return Task::none();
        }
        document.sync_markdown(self.syntax_theme);
        let sources = preview::sources(
            &document.path,
            &document.preview_text,
            &document.markdown_items,
        );
        let keys: std::collections::HashSet<_> = sources
            .iter()
            .map(|source| blake3::hash(source.as_bytes()))
            .collect();
        document.diagrams.retain(|key, _| keys.contains(key));
        let sources: Vec<_> = sources
            .into_iter()
            .filter(|source| {
                !document
                    .diagrams
                    .contains_key(&blake3::hash(source.as_bytes()))
            })
            .collect();
        if sources.is_empty() {
            return Task::none();
        }
        let available = preview::available_budget(&document.diagrams);
        let path = document.path.clone();
        let revision = document.revision;
        document.diagram_pending = Some(revision);
        let cancel = tokio_util::sync::CancellationToken::new();
        document.diagram_cancel = Some(preview::CancellationGuard(cancel.clone()));
        let dark = document.diagram_dark;
        let tone_generation = document.diagram_tone_generation;
        let identity = self.current_identity(card, path);
        cosmic::task::future(async move {
            let result = preview::render(sources, dark, available, cancel).await;
            RepositoryAction::DiagramsRendered {
                identity,
                revision,
                tone_generation,
                result,
            }
        })
    }

    /// Records that the open buffer's text changed, whatever changed it, and
    /// how — `None` where the change cannot be described as one range.
    ///
    /// Silent once the version space is spent: the buffer keeps working and
    /// the server keeps its last coherent version rather than being rewound.
    ///
    /// The text is deliberately *not* produced here. Serializing the buffer
    /// is work proportional to the document and a keystroke arrives on the
    /// COSMIC update thread, so the whole burst of edits inside one drain
    /// window collapses onto one serialization at
    /// [`RepositoryRuntime::take_lsp_intents`]. Intermediate versions are
    /// never sent, which is exactly what a full-text `didChange` allows.
    pub(super) fn push_lsp_change(&mut self, edit: Option<LspTextEdit>) {
        // Every path that changes the buffer's text passes through here, so
        // this is where the find strip's cached count is renewed rather than
        // recounted per frame in `view`. It runs before the version
        // bookkeeping because an exhausted version space stops that
        // bookkeeping early and must not leave the strip counting text that
        // is no longer there.
        self.refresh_find_matches();
        let DocumentState::Editable(document) = &mut self.document else {
            return;
        };
        let Some(version) = document.bump_lsp_version() else {
            return;
        };
        self.pending_lsp_change = Some(version);
        self.append_lsp_edit(edit);
    }

    pub(super) fn append_lsp_edit(&mut self, edit: Option<LspTextEdit>) {
        match edit {
            Some(edit) => self.lsp_edits.push(edit),
            // One indescribable edit poisons the batch: every later range is
            // measured against a document the server was never told about.
            None => {
                self.lsp_edits.clear();
                self.lsp_edits_exact = false;
            }
        }
    }

    /// Undoes or redoes one step in the open buffer.
    pub(super) fn step_history(&mut self, card: CardId, redo: bool) -> Task<RepositoryAction> {
        // A history step edits the mounted source buffer, including while Find is open.
        if self.source_surface != SourceSurface::Editor {
            return Task::none();
        }
        let DocumentState::Editable(document) = &mut self.document else {
            return Task::none();
        };
        let Some(edits) = document.step_history(redo) else {
            return Task::none();
        };
        self.push_lsp_edits(edits);
        // Undo from the context menu leaves the keyboard on the menu; the
        // restored caret is only visible in a focused buffer.
        Task::batch([self.markdown_task(card), self.focus_editor(card)])
    }

    /// Reports a run of replacements, in the order they were applied, and
    /// nothing at all for an empty run.
    pub(super) fn push_lsp_edits(&mut self, edits: Vec<Option<LspTextEdit>>) {
        for edit in edits {
            self.push_lsp_change(edit);
        }
    }

    /// Materialises the text of a deferred `didChange`, if one is pending.
    pub(super) fn flush_lsp_change(&mut self) {
        let Some(version) = self.pending_lsp_change.take() else {
            return;
        };
        if self.lsp_document.is_none() {
            self.lsp_edits.clear();
            self.lsp_edits_exact = true;
            return;
        }
        let DocumentState::Editable(document) = &self.document else {
            // The buffer stopped existing before anyone drained; the close
            // that replaced it is the only thing left worth saying.
            self.lsp_edits.clear();
            self.lsp_edits_exact = true;
            return;
        };
        let text = LspChangeText::Snapshot(document.content.text_snapshot());
        self.lsp_intents.push(LspIntent::Change { version, text });
    }

    /// Records that the open buffer reached disk.
    pub(super) fn push_lsp_save(&mut self) {
        self.flush_lsp_change();
        let DocumentState::Editable(document) = &self.document else {
            return;
        };
        self.lsp_intents.push(LspIntent::Save {
            text: document.saved_text.clone(),
        });
    }

    /// Closes the language server's copy without changing the reader's Find
    /// state. A same-document replacement reopens that protocol document while
    /// keeping the query, options and keyboard focus in the mounted strip.
    pub(super) fn push_lsp_close_notification(&mut self) {
        self.flush_lsp_change();
        self.lsp_edits.clear();
        self.lsp_edits_exact = true;
        if matches!(&self.document, DocumentState::Editable(_)) {
            self.lsp_intents.push(LspIntent::Close);
        }
    }

    /// Records that the open buffer is about to stop existing.
    ///
    /// Conditioned on there being an editable buffer rather than on
    /// [`RepositoryRuntime::lsp_document`], which is only set once the
    /// application has drained the matching [`LspIntent::Open`]: gating on it
    /// would drop the close of a document opened and abandoned between two
    /// drains, and leak that session.
    pub(super) fn push_lsp_close(&mut self) {
        self.pending_diff_source = None;
        self.push_lsp_close_notification();
        // The buffer the strip was searching is going away, and a strip left
        // mounted over the next one would hold it in search mode while
        // counting occurrences of a query nobody typed for it.
        self.clear_find();
    }

    /// Whether the working-tree comparison is taken from the live buffer
    /// rather than from the file on disk.
    ///
    /// It is taken from the buffer whenever the index baseline is already
    /// known, on either surface: the comparison then keeps step with unsaved
    /// edits, and the editor can tint the lines the author added while they
    /// are still typing them. Without a loaded comparison there is no baseline
    /// to diff against; [`Self::ensure_current_diff`] asks Git for one on
    /// either surface.
    pub(super) fn editable_working_diff(&self) -> bool {
        self.editable_working_tree() && self.diff_model().is_some()
    }

    /// Whether the open buffer is editable text compared with the index: the
    /// comparison Edit marks its uncommitted lines from.
    pub(super) fn editable_working_tree(&self) -> bool {
        self.diff_basis == DiffBasis::IndexToWorktree
            && self.basis_resolution.is_none()
            && matches!(self.document, DocumentState::Editable(_))
    }

    pub(super) fn wanted_working_diff(&self) -> Option<(u64, u64, Arc<str>)> {
        if !self.editable_working_diff() || self.mutation_refresh_pending {
            return None;
        }
        let DocumentState::Editable(document) = &self.document else {
            return None;
        };
        Some((
            self.generation,
            document.revision,
            Arc::clone(self.working_baseline()?),
        ))
    }

    /// The index text a live comparison is built against: the current
    /// comparison's, or one retained only for a restyle. One retained across
    /// a Git refresh may name an index that has since moved, and a rebuild
    /// against it would replace the comparison Git is reading.
    pub(super) fn working_baseline(&self) -> Option<&Arc<str>> {
        let state = match self.diff_state(&self.diff_basis) {
            Some(state @ DiffState::Ready(..)) => state,
            _ => {
                &self
                    .retained_diff()
                    .filter(|retained| retained.restyle)?
                    .state
            }
        };
        match state {
            DiffState::Ready(RenderedDiff::Text { model, .. }, _) => Some(&model.before),
            _ => None,
        }
    }

    pub(super) fn wanted_working_diff_mode(&self) -> WorkingDiffMode {
        match self.source_surface {
            SourceSurface::Diff => WorkingDiffMode::Full,
            SourceSurface::Editor => WorkingDiffMode::GutterOnly,
        }
    }

    /// Whether the live-buffer comparison wanted is satisfied for the active surface.
    pub(super) fn working_diff_settled(&self) -> bool {
        match self.wanted_working_diff_mode() {
            WorkingDiffMode::GutterOnly => {
                same_diff_revision(
                    &self.working_diff.desired,
                    &self.working_diff.gutter_applied,
                ) || same_diff_revision(&self.working_diff.desired, &self.working_diff.applied)
            }
            WorkingDiffMode::Full => {
                same_diff_revision(&self.working_diff.desired, &self.working_diff.applied)
                    && self.working_diff.presentation == self.diff_presentation
            }
        }
    }

    /// Whether the full working-buffer `DiffModel` in `self.diffs` matches the
    /// current buffer revision.
    pub(super) fn working_model_current(&self) -> bool {
        self.editable_working_diff()
            && same_diff_revision(&self.working_diff.applied, &self.wanted_working_diff())
            && self.working_diff.error.is_none()
    }

    /// Whether the editor's gutter addition markers match the current buffer revision.
    pub(super) fn working_annotations_current(&self) -> bool {
        let wanted = self.wanted_working_diff();
        self.editable_working_diff()
            && (same_diff_revision(&self.working_diff.gutter_applied, &wanted)
                || same_diff_revision(&self.working_diff.applied, &wanted))
            && self.working_diff.error.is_none()
    }

    /// The live-buffer comparison's failure, while that comparison is the one
    /// the surface would show.
    pub(super) fn working_diff_failure(&self) -> Option<&str> {
        self.editable_working_tree()
            .then_some(self.working_diff.error.as_deref())
            .flatten()
    }

    /// Call after repository actions and LSP edits, alongside autosave. At most
    /// one timer or one immutable CPU snapshot exists, even under continuous
    /// typing or selection/basis churn. The timer observes the latest deadline.
    pub fn working_diff_task(&mut self, card: CardId) -> Task<RepositoryAction> {
        let wanted = self.wanted_working_diff();
        let mode = self.wanted_working_diff_mode();
        if !same_diff_revision(&wanted, &self.working_diff.desired) {
            self.working_diff.desired = wanted;
            self.working_diff.deadline = Some(Instant::now() + Duration::from_millis(180));
            if self.working_diff.error.take().is_some() {
                self.working_diff.applied = None;
                self.working_diff.gutter_applied = None;
            }
            if let Some(active) = &self.working_diff.active {
                active.cancellation.cancel();
            }
        }
        if mode == WorkingDiffMode::Full
            && let Some(active) = &self.working_diff.active
            && active.mode == WorkingDiffMode::GutterOnly
        {
            active.cancellation.cancel();
        }
        if self.working_diff.active.is_some()
            || self.working_diff.timer.is_some()
            || self.working_diff.desired.is_none()
            || self.working_diff_settled()
        {
            return Task::none();
        }
        self.working_diff.next_ticket = self.working_diff.next_ticket.wrapping_add(1).max(1);
        let ticket = self.working_diff.next_ticket;
        self.working_diff.timer = Some(ticket);
        let delay = self
            .working_diff
            .deadline
            .unwrap_or_else(Instant::now)
            .saturating_duration_since(Instant::now());
        cosmic::task::future(async move {
            tokio::time::sleep(delay).await;
            RepositoryAction::WorkingDiffDue { card, ticket }
        })
    }

    /// When entering Diff after editing in Edit (where only gutter marks ran),
    /// trigger the full diff build without waiting another 180ms debounce window.
    pub(super) fn trigger_diff_surface_working_diff(
        &mut self,
        card: CardId,
    ) -> Task<RepositoryAction> {
        if self.source_surface == SourceSurface::Diff && !self.working_diff_settled() {
            self.working_diff.deadline = Some(Instant::now());
            self.working_diff.timer = None;
        }
        self.working_diff_task(card)
    }

    pub(super) fn start_working_diff(
        &mut self,
        card: CardId,
        ticket: u64,
    ) -> Task<RepositoryAction> {
        if self.working_diff.timer != Some(ticket) {
            return Task::none();
        }
        self.working_diff.timer = None;
        if !same_diff_revision(&self.wanted_working_diff(), &self.working_diff.desired)
            || self
                .working_diff
                .deadline
                .is_some_and(|deadline| Instant::now() < deadline)
        {
            return self.working_diff_task(card);
        }
        let Some((_, revision, before)) = self.wanted_working_diff() else {
            return Task::none();
        };
        if self.working_diff.active.is_some() || self.working_diff_settled() {
            return Task::none();
        }
        let DocumentState::Editable(document) = &self.document else {
            return Task::none();
        };
        let identity = self.current_identity(card, document.path.clone());
        // Highlighting follows the bytes, which is the source; the identity
        // stays the row, which is what the result is matched against.
        let source = document.source.clone();
        // Capture an O(1) persistent line-tree snapshot on the UI thread;
        // materialization and diffing run off-thread inside spawn_blocking.
        let snapshot = document.content.text_snapshot();
        if snapshot.len() as u64 > MAX_DIFF_SIDE_BYTES {
            self.working_diff.applied = self.working_diff.desired.clone();
            self.working_diff.gutter_applied = self.working_diff.desired.clone();
            self.working_diff.presentation = self.diff_presentation;
            self.working_diff.error = Some("The unsaved buffer exceeds the diff size limit. Editing and safe saving remain available.".into());
            // A restyle left Git's comparison to this rebuild.
            return self.ensure_current_diff(card);
        }
        let cancellation = CancellationToken::new();
        let syntax_theme = self.syntax_theme;
        let font = self.editor_font;
        let mode = self.wanted_working_diff_mode();
        self.working_diff.active = Some(WorkingDiffJob {
            identity: identity.clone(),
            revision,
            ticket,
            before: Arc::clone(&before),
            presentation: self.diff_presentation,
            mode,
            cancellation: cancellation.clone(),
        });
        cosmic::task::future(async move {
            let baseline = Arc::clone(&before);
            let result = tokio::task::spawn_blocking(move || match mode {
                WorkingDiffMode::GutterOnly => {
                    let after = snapshot.without_cached_text().to_string_uncached();
                    diff_added_source_lines(&baseline, &after, &cancellation)
                        .ok()
                        .map(WorkingDiffOutcome::Gutter)
                }
                WorkingDiffMode::Full => {
                    let after = snapshot.without_cached_text().text();
                    build_document_diff(baseline, after, &source, syntax_theme, font, &cancellation)
                        .map(|model| WorkingDiffOutcome::Full(Box::new(model)))
                }
            })
            .await
            .map_err(|error| format!("Diff worker failed: {error}"));
            RepositoryAction::WorkingDiffLoaded {
                identity,
                revision,
                ticket,
                before,
                result,
            }
        })
    }

    pub(super) fn finish_working_diff(
        &mut self,
        identity: AsyncIdentity,
        revision: u64,
        ticket: u64,
        before: Arc<str>,
        result: Result<Option<WorkingDiffOutcome>, String>,
    ) -> Task<RepositoryAction> {
        let matches_active = self.working_diff.active.as_ref().is_some_and(|active| {
            active.ticket == ticket
                && active.identity == identity
                && active.revision == revision
                && Arc::ptr_eq(&active.before, &before)
        });
        if !matches_active {
            return Task::none();
        }
        // A full job styled in a superseded presentation is cancelled when that
        // presentation is dropped; checking both keeps a result already queued
        // from installing the old palette or measurements. Gutter-only jobs do
        // not depend on presentation.
        let cancelled = self.working_diff.active.as_ref().is_some_and(|active| {
            active.cancellation.is_cancelled()
                || (active.mode == WorkingDiffMode::Full
                    && active.presentation != self.diff_presentation)
        });
        self.working_diff.active = None;
        let mut installed = false;
        let completed = Some((identity.generation, revision, Arc::clone(&before)));
        if !cancelled
            && self.accepts_selected(&identity)
            && same_diff_revision(&completed, &self.wanted_working_diff())
        {
            match result {
                Ok(Some(WorkingDiffOutcome::Gutter(additions))) => {
                    self.working_diff.additions = additions;
                    if let DocumentState::Editable(document) = &self.document {
                        let lines = document.content.source_line_ranges();
                        self.working_diff.additions = self
                            .working_diff
                            .additions
                            .iter()
                            .filter_map(|line| lines.get(*line))
                            .cloned()
                            .flatten()
                            .collect();
                    }
                    self.working_diff.gutter_applied = completed;
                    self.working_diff.error = None;
                }
                Ok(Some(WorkingDiffOutcome::Full(model))) => {
                    let mut model = *model;
                    model.before = before;
                    // The buffer exists; whether the index has the file is
                    // the baseline's to say.
                    model.absent = [
                        self.diff_model().is_some_and(|baseline| baseline.absent[0]),
                        false,
                    ];
                    self.working_diff.additions = added_source_lines(&model);
                    if let DocumentState::Editable(document) = &self.document {
                        let lines = document.content.source_line_ranges();
                        self.working_diff.additions = self
                            .working_diff
                            .additions
                            .iter()
                            .filter_map(|line| lines.get(*line))
                            .cloned()
                            .flatten()
                            .collect();
                    }
                    self.working_diff.applied = completed.clone();
                    self.working_diff.gutter_applied = completed;
                    self.working_diff.presentation = self.diff_presentation;
                    self.working_diff.error = None;
                    self.set_diff_state(
                        DiffBasis::IndexToWorktree,
                        DiffState::ready(RenderedDiff::Text {
                            model,
                            old_label: "Index".into(),
                            new_label: "Working buffer".into(),
                        }),
                    );
                    self.diff_change = self.diff_change.min(self.change_count().saturating_sub(1));
                    installed = true;
                }
                Ok(None) => {}
                Err(error) => {
                    self.working_diff.applied = completed.clone();
                    self.working_diff.gutter_applied = completed;
                    self.working_diff.presentation = self.diff_presentation;
                    self.working_diff.error = Some(error);
                }
            }
        }
        let mut next = self.working_diff_task(identity.card);
        if self.working_diff.error.is_some() {
            // A restyle may have left Git's comparison to this rebuild.
            next = Task::batch([next, self.ensure_current_diff(identity.card)]);
        }
        // A rebuild re-anchors the viewport in rows of the new model; a
        // mounted comparison has to be moved to match.
        if installed && self.source_surface == SourceSurface::Diff {
            return Task::batch([next, self.restore_visible_scroll()]);
        }
        next
    }

    pub(super) fn file_has_basis(&self, file: &RepositoryFile, basis: &DiffBasis) -> bool {
        file.has_basis(basis) || (*basis == DiffBasis::IndexToWorktree && self.is_dirty())
    }

    pub(super) fn can_show_diff(&self) -> bool {
        !self.is_saving()
            && !self.directory_only
            && self.subject_file().is_some_and(|file| {
                self.file_has_basis(&file, &self.diff_basis) || self.basis_resolution.is_some()
            })
    }

    /// Whether the diff surface can hold a discussion of the whole file: it
    /// renders one only above a text or no-text comparison, so a failed,
    /// empty, or unresolved comparison would hide a draft begun there. A
    /// comparison still loading does not count: a failure would leave its
    /// draft without a visible Save or Cancel control.
    pub fn can_show_file_discussion(&self) -> bool {
        self.can_show_diff()
            && self.basis_resolution.is_none()
            && self.working_diff_failure().is_none()
            && matches!(
                self.diff_state(&self.diff_basis),
                Some(DiffState::Ready(
                    RenderedDiff::Text { .. } | RenderedDiff::NoText(_),
                    _
                ))
            )
    }

    pub(super) fn can_apply_markdown_mode(&self, preview: bool) -> bool {
        !self.is_saving() && self.offers_markdown_mode(preview)
    }

    /// Whether the open file has the mode at all, which a save or a Reload
    /// of the buffer on screen only holds still rather than takes away: the
    /// toolbar keeps showing the mode the reader is in meanwhile.
    pub(super) fn offers_markdown_mode(&self, preview: bool) -> bool {
        match &self.document {
            DocumentState::Editable(_)
            | DocumentState::Loading {
                predecessor: Some(_),
            } => true,
            DocumentState::Image { .. } => preview,
            _ => false,
        }
    }

    /// Why the open file cannot switch to `basis` in place, as the toolbar's
    /// comparison control does without leaving its buffer, or `None` when it
    /// can.
    pub fn diff_basis_refusal(&self, basis: &DiffBasis) -> Option<DiffBasisRefusal> {
        if self.is_saving() {
            Some(DiffBasisRefusal::Saving)
        } else if self.directory_only {
            Some(DiffBasisRefusal::NoComparisons)
        } else if self.mutation_refresh_pending && !basis.is_immutable() {
            Some(DiffBasisRefusal::Refreshing)
        } else if !self
            .subject_file()
            .is_some_and(|file| self.file_has_basis(&file, basis))
        {
            Some(DiffBasisRefusal::NotListed)
        } else {
            None
        }
    }

    pub(super) fn can_select_diff_basis(&self, basis: &DiffBasis) -> bool {
        self.diff_basis_refusal(basis).is_none()
    }

    pub(super) fn can_select_committed_basis(&self, choice: CommittedChoice) -> bool {
        !self.is_saving()
            && !self.directory_only
            && self.selected.is_some()
            && self.basis_resolution != Some(BasisResolution::Resolving(choice))
            && !matches!(self.basis_resolution, Some(BasisResolution::NoCommits))
    }

    pub(super) fn can_change_diff_layout(&self) -> bool {
        !self.is_saving()
            && self.source_surface == SourceSurface::Diff
            && self.diff_model().is_some()
    }

    pub(super) fn can_navigate_diff(&self) -> bool {
        self.can_change_diff_layout()
            && self.change_count() != 0
            && (!self.editable_working_diff() || self.working_model_current())
    }

    pub(super) fn can_retry_diff(&self) -> bool {
        self.source_surface == SourceSurface::Diff
            && self.basis_resolution.is_none()
            && self.can_select_diff_basis(&self.diff_basis)
            && (matches!(
                self.diff_state(&self.diff_basis),
                Some(DiffState::Ready(RenderedDiff::Error(_), _))
            ) || (self.editable_working_diff() && self.working_diff.error.is_some()))
    }

    pub fn is_dirty(&self) -> bool {
        matches!(&self.document,
            DocumentState::Editable(document)
                | DocumentState::Loading { predecessor: Some(document) }
                if document.dirty)
    }

    pub fn can_save(&self) -> bool {
        matches!(&self.document, DocumentState::Editable(document)
            if (document.dirty || document.durability_warning().is_some() || !document.device_unconfirmed.is_empty())
                && document.active_save.is_none())
    }

    pub(super) fn can_discard_edits(&self) -> bool {
        matches!(&self.document, DocumentState::Editable(document) if document.dirty)
            && !self.is_saving()
            && !self.has_editor_recovery()
    }

    pub fn can_open_external(&self) -> bool {
        !self.standalone && self.selected.is_some() && !self.is_saving() && self.host.is_local()
    }

    /// Whether the open buffer reads as Markdown, by its name, its content or
    /// the reader's choice.
    pub fn reads_as_markdown(&self) -> bool {
        matches!(&self.document, DocumentState::Editable(document) if document.markdown)
    }

    pub fn is_saving(&self) -> bool {
        matches!(&self.document, DocumentState::Editable(document) if document.active_save.is_some())
    }

    pub fn blocks_navigation(&self) -> bool {
        self.has_editor_recovery()
            || self.is_dirty()
            || self.is_saving()
            || self.reload_holds_edits()
            || matches!(&self.document, DocumentState::Editable(document) if document.durability_warning().is_some())
    }

    /// Whether abandoning the editor buffer is sufficient to release every
    /// repository navigation fence.
    ///
    /// A post-persist durability warning describes unresolved disk state, not
    /// merely unsaved editor contents. Discarding the buffer cannot resolve it.
    pub fn can_abandon_unsaved_changes(&self) -> bool {
        !self.has_editor_recovery()
            && matches!(
                &self.document,
                DocumentState::Editable(document)
                    if document.dirty
                        && document.active_save.is_none()
                        && document.durability_warning().is_none()
            )
    }

    pub fn has_durability_warning(&self) -> bool {
        matches!(&self.document, DocumentState::Editable(document) if document.durability_warning().is_some())
    }

    pub fn inspector_context(&self) -> RepositoryInspectorContext {
        let (file_list, file_count, file_error) = match &self.files {
            FileListState::Loading => ("Loading", None, None),
            FileListState::Ready(files) => ("Ready", Some(files.len()), None),
            FileListState::Failed(error) => ("Unavailable", None, Some(error.clone())),
        };
        let selected_path = self.selected.as_ref().map(|file| file.path.clone());
        let selected_status = self.selected.as_ref().and_then(|file| file.status.clone());
        let document = match &self.document {
            DocumentState::None => "No file selected",
            DocumentState::Loading { .. } => "Loading",
            DocumentState::Editable(_) if self.is_saving() => "Saving",
            DocumentState::Editable(document) if document.conflict => "Save conflict",
            DocumentState::Editable(document) if document.durability_warning().is_some() => {
                "Durability warning"
            }
            DocumentState::Editable(document) if document.error.is_some() => "Save failed",
            DocumentState::Editable(_) if self.is_dirty() => "Unsaved changes",
            DocumentState::Editable(_) => "Editable",
            DocumentState::Image { .. } => "Image preview",
            DocumentState::Pdf { rendering, .. } if rendering.is_some() => "Rendering page",
            DocumentState::Pdf { .. } => "Document preview",
            DocumentState::ReadOnly { .. } => "Read-only",
            DocumentState::Failed { .. } => "Unavailable",
        };
        let (document_error, conflict) = match &self.document {
            DocumentState::Editable(document) => (
                document
                    .error
                    .clone()
                    .or_else(|| document.durability_warning.clone()),
                document.conflict,
            ),
            DocumentState::Failed { message, .. } => (Some(message.clone()), false),
            _ => (None, false),
        };
        let selected = self.selected.is_some();
        let selected_changed = self.selected.as_ref().is_some_and(RepositoryFile::changed);
        let subject = self.subject_file();
        let has_staged = subject.as_ref().is_some_and(|file| file.staged);
        let has_unstaged = subject.as_ref().is_some_and(|file| file.unstaged);
        let editor = selected && self.source_surface == SourceSurface::Editor;
        let diff = selected && self.source_surface == SourceSurface::Diff;
        let markdown_mode = editor.then_some(match self.markdown_mode {
            MarkdownMode::Edit => "Edit",
            MarkdownMode::Preview => "Preview",
        });
        let markdown_mode = matches!(&self.document, DocumentState::Editable(_))
            .then_some(markdown_mode)
            .flatten();
        let (diff_state, diff_error, diff_additions, diff_deletions, diff_change) = if !diff {
            (None, None, None, None, None)
        } else if let Some(resolution) = &self.basis_resolution {
            // An unresolved comparison is the whole story of the surface, so
            // no stale diff is reported behind it.
            match resolution {
                BasisResolution::Resolving(_) => (Some("Loading"), None, None, None, None),
                BasisResolution::NeedsBase(_) => (Some("Choose a base"), None, None, None, None),
                BasisResolution::NoCommits => (
                    Some("Unavailable"),
                    Some("This branch has no commits yet, so there is nothing to compare.".into()),
                    None,
                    None,
                    None,
                ),
                BasisResolution::Unavailable(message) => {
                    (Some("Unavailable"), Some(message.clone()), None, None, None)
                }
            }
        } else {
            match self.displayed_diff_state() {
                None => (Some("No changes"), None, Some(0), Some(0), None),
                Some(DiffState::Loading { .. }) => (Some("Loading"), None, None, None, None),
                Some(DiffState::Ready(RenderedDiff::Text { model, .. }, _)) => {
                    let changes = model.change_starts(self.diff_mode).len();
                    (
                        Some(if changes == 0 { "No changes" } else { "Ready" }),
                        None,
                        Some(model.additions),
                        Some(model.deletions),
                        (changes != 0).then_some((self.diff_change + 1, changes)),
                    )
                }
                Some(DiffState::Ready(RenderedDiff::Error(error), _)) => {
                    (Some("Unavailable"), Some(error.clone()), None, None, None)
                }
                Some(DiffState::Ready(RenderedDiff::NoText(content), _)) => {
                    (Some(no_text_kind(content)), None, None, None, None)
                }
            }
        };
        // A retry re-reads the comparison. A basis that never resolved has no
        // comparison to re-read, and its own surface offers the base choice,
        // so the retry control stays unarmed for it.
        let can_retry_diff = self.can_retry_diff();
        RepositoryInspectorContext {
            file_list,
            file_count,
            file_error,
            selected_path,
            selected_status,
            selected_changed,
            has_staged,
            has_unstaged,
            surface: if !selected {
                "Files"
            } else if diff {
                "Diff"
            } else {
                "Editor"
            },
            document,
            document_error,
            conflict,
            markdown_mode,
            diff_basis: diff.then(|| basis_choice_label(&self.diff_basis)),
            diff_mode: diff.then_some(match self.diff_mode {
                DiffMode::Inline => "Inline",
                DiffMode::Split => "Split",
            }),
            diff_state,
            diff_error,
            diff_additions,
            diff_deletions,
            diff_change,
            dirty: self.is_dirty(),
            saving: self.is_saving(),
            can_save: self.can_save(),
            // Discarding the local buffer is still a valid editor action when
            // a durability warning remains; it just cannot authorize closing
            // or navigation, because that disk-state fence stays installed.
            can_discard: self.can_discard_edits(),
            can_reload: conflict
                || matches!(&self.document, DocumentState::Editable(document) if document.durability_warning().is_some())
                || matches!(&self.document, DocumentState::Failed { .. }),
            can_retry_diff,
            can_show_diff: self.can_show_diff(),
            can_change_diff_layout: self.can_change_diff_layout(),
            can_select_staged_diff: self.can_select_diff_basis(&DiffBasis::HeadToIndex),
            can_select_unstaged_diff: self.can_select_diff_basis(&DiffBasis::IndexToWorktree),
            can_back: selected
                && self.descriptor.selected_file.is_none()
                && !self.blocks_navigation(),
        }
    }

    pub fn abandon_unsaved_changes(&mut self) -> bool {
        if !self.can_abandon_unsaved_changes() {
            return false;
        }
        let DocumentState::Editable(document) = &mut self.document else {
            unreachable!("discard eligibility requires an editable document");
        };
        // Reached from the application's dirty-close dialog, which throws the
        // buffer away without the editor ever seeing an action for it.
        let edits = document.discard_edits();
        self.push_lsp_edits(edits);
        true
    }

    pub fn save_error(&self) -> Option<&str> {
        match &self.document {
            DocumentState::Editable(document) => document
                .error
                .as_deref()
                .or(document.durability_warning.as_deref()),
            _ => None,
        }
    }

    pub fn has_save_conflict(&self) -> bool {
        matches!(&self.document, DocumentState::Editable(document) if document.conflict)
    }

    pub fn set_auto_save(&mut self, enabled: bool) {
        if self.auto_save != enabled {
            self.auto_save = enabled;
            self.auto_save_pending = None;
            self.next_auto_save_ticket = self.next_auto_save_ticket.wrapping_add(1);
        }
    }

    /// Diff rows are editor lines: they follow the editor's family, size and
    /// line height, keeping the reader's logical position.
    ///
    /// A size change scales the measured line widths. Another family has
    /// other advances, so its comparisons are dropped like a palette change
    /// and measured again; [`Self::refresh_diff_presentation`] requests them.
    pub fn set_editor_font(&mut self, font: Font, size: f32) {
        if self.editor_font == font && self.editor_font_size == size {
            return;
        }
        let family_changed = self.editor_font.family != font.family;
        self.editor_font = font;
        self.editor_font_size = size;
        if family_changed {
            self.discard_rendered_diffs();
        }
        self.update_diff_typography();
    }

    /// Requests the comparisons a presentation change dropped, the live
    /// buffer's or else the Git one on screen, and moves the mounted surface
    /// to its retained position.
    pub fn refresh_diff_presentation(&mut self, card: CardId) -> Task<RepositoryAction> {
        Task::batch([
            self.ensure_current_diff(card),
            self.working_diff_task(card),
            self.restore_visible_scroll(),
        ])
    }

    pub(super) fn diff_typography(&self) -> DiffTypography {
        DiffTypography {
            font: self.editor_font,
            size: self.editor_font_size,
            line_height: self.editor_font_size * self.line_height,
        }
    }

    /// Re-lays every retained comparison at the current row height, keeping
    /// the logical row the reader is on.
    pub(super) fn update_diff_typography(&mut self) {
        let anchor = self.current_diff_viewport();
        let height = self.diff_typography().line_height;
        for (_, state) in &mut self.diffs {
            if let DiffState::Ready(_, layout) = state {
                layout.set_row_height(height);
            }
        }
        if let Some(RetainedDiff {
            state: DiffState::Ready(_, layout),
            ..
        }) = &mut self.stale_diff
        {
            layout.set_row_height(height);
        }
        self.diff_layout_revision = self.diff_layout_revision.wrapping_add(1);
        self.apply_diff_viewport(anchor);
    }

    pub(super) fn auto_save_revision(&self) -> Option<u64> {
        if self.has_editor_recovery() {
            return None;
        }
        match &self.document {
            DocumentState::Editable(document)
                if self.auto_save
                    && document.dirty
                    && document.active_save.is_none()
                    && !document.conflict
                    && document.error.is_none()
                    && document.durability_warning().is_none() =>
            {
                Some(document.revision)
            }
            _ => None,
        }
    }

    /// Called after buffer changes (including LSP completions) and save results.
    /// Unchanged revisions do not create timers; stale timers cannot write.
    pub fn auto_save_task(&mut self, card: CardId) -> Task<RepositoryAction> {
        let Some(revision) = self.auto_save_revision() else {
            self.auto_save_pending = None;
            return Task::none();
        };
        if self.auto_save_pending == Some((self.generation, revision)) {
            return Task::none();
        }
        let Some(due) = self.schedule_auto_save(card, revision) else {
            return Task::none();
        };
        cosmic::task::future(async move {
            tokio::time::sleep(Duration::from_millis(800)).await;
            due
        })
    }

    /// Makes the automatic save of the current edits due now rather than
    /// after the idle delay, as leaving the file does. The save goes through
    /// the host as a timed one would, as [`RepositoryAction::AutoSaveDue`],
    /// and the timer already waiting is retired.
    pub fn auto_save_now(&mut self, card: CardId) -> Task<RepositoryAction> {
        self.auto_save_revision()
            .and_then(|revision| self.schedule_auto_save(card, revision))
            .map_or_else(Task::none, Task::done)
    }

    pub(super) fn schedule_auto_save(
        &mut self,
        card: CardId,
        revision: u64,
    ) -> Option<RepositoryAction> {
        let selected = self.selected.as_ref()?;
        let identity = self.current_identity(card, selected.path.clone());
        self.auto_save_pending = Some((self.generation, revision));
        self.next_auto_save_ticket = self.next_auto_save_ticket.wrapping_add(1);
        Some(RepositoryAction::AutoSaveDue {
            identity,
            revision,
            ticket: self.next_auto_save_ticket,
        })
    }

    /// Holds an open asked for while this buffer blocks navigation. When its
    /// save alone stands in the way, the save is started now and the open
    /// follows it; anything that needs the reader refuses the open, as before.
    pub(super) fn defer_open(&mut self, open: RepositoryAction) -> Task<RepositoryAction> {
        if !self.save_releases_navigation() {
            return Task::none();
        }
        let card = open.card();
        self.deferred_open = Some((self.generation, open));
        self.auto_save_now(card)
    }

    /// Runs the deferred open once its save has landed, or drops it when the
    /// save failed or met something the reader has to resolve.
    /// `save_finished` says whether a save has just ended.
    pub(super) fn resume_deferred_open(&mut self, save_finished: bool) -> Task<RepositoryAction> {
        let Some((generation, _)) = &self.deferred_open else {
            return Task::none();
        };
        if *generation != self.generation {
            self.deferred_open = None;
            return Task::none();
        }
        if !self.blocks_navigation() {
            let (_, open) = self.deferred_open.take().expect("checked above");
            return self.update_inner(open);
        }
        if !self.save_releases_navigation() {
            self.deferred_open = None;
            return Task::none();
        }
        if !save_finished || self.is_saving() {
            return Task::none();
        }
        // Edits made while the save ran are saved too, rather than after the
        // idle delay.
        let card = self.deferred_open.as_ref().expect("checked above").1.card();
        self.auto_save_now(card)
    }

    /// Whether saving alone stands between this buffer and leaving it: its
    /// edits are waiting only for autosave, or a save of them is running,
    /// and nothing needs the reader, such as a conflict, a failed save or a
    /// durability warning. Leaving can then wait for the save rather than
    /// refuse.
    pub fn save_releases_navigation(&self) -> bool {
        !self.has_editor_recovery()
            && matches!(&self.document, DocumentState::Editable(document)
                if !document.conflict
                    && document.error.is_none()
                    && document.durability_warning().is_none()
                    && (document.active_save.is_some() || (self.auto_save && document.dirty)))
    }

    pub fn request_save(&mut self, card: CardId, overwrite: bool) -> Task<RepositoryAction> {
        // Save is an editing boundary even when the current bytes are already
        // saved, or a background write currently prevents starting a new one.
        if let DocumentState::Editable(document) = &mut self.document {
            document.history.seal();
        }
        self.request_save_inner(card, overwrite)
    }

    /// Saves without changing what the pane shows: a reader saving from
    /// Preview stays in Preview. Only a failed or conflicting save reveals the
    /// editor, when its result arrives, so the reader can recover the buffer.
    pub(super) fn request_save_inner(
        &mut self,
        card: CardId,
        overwrite: bool,
    ) -> Task<RepositoryAction> {
        self.request_save_with_writer(card, overwrite, crate::editor::retained_save::save_file_at)
    }

    #[cfg(any(test, feature = "test-support"))]
    pub fn request_save_with_sync_warning_for_test(
        &mut self,
        card: CardId,
    ) -> Task<RepositoryAction> {
        self.request_save_with_writer(card, false, |root, path, text, hash, overwrite, context| {
            crate::editor::retained_save::save_file_with_cleanup_warning_at(
                root,
                path,
                text,
                hash,
                overwrite,
                context,
                |_, _| Ok(()),
            )
        })
    }

    pub(super) fn request_save_with_writer(
        &mut self,
        card: CardId,
        overwrite: bool,
        write: impl FnOnce(
            &crate::fs_safety::Root,
            &Path,
            &str,
            blake3::Hash,
            bool,
            &crate::filesystem_recovery_context::FilesystemRecoveryContext,
        ) -> Result<
            crate::editor::retained_save::RetainedSaveOutcome,
            crate::editor::retained_save::RetainedSaveError,
        > + Send
        + 'static,
    ) -> Task<RepositoryAction> {
        self.clear_resolved_operation_recovery();
        if self.has_editor_recovery() {
            return Task::none();
        }
        if let FileHost::Device(device) = &self.host {
            return self.request_device_save(card, overwrite, device.clone());
        }
        let Some(root) = self
            .original_editor_root
            .clone()
            .filter(|_| self.original_read_attested)
        else {
            if let DocumentState::Editable(document) = &mut self.document {
                document.error = Some(
                    "The original read root is unavailable; reopen this file before saving.".into(),
                );
                document.error_from_document_watch = false;
            }
            return Task::none();
        };
        let Some((window, known)) = self
            .save_recovery_window
            .clone()
            .zip(self.known_checkout_paths.clone())
        else {
            if let DocumentState::Editable(document) = &mut self.document {
                document.error = Some("File recovery custody is unavailable; the save was refused before changing files.".into());
                document.error_from_document_watch = false;
            }
            return Task::none();
        };
        let (path, destination, text, disk_hash, revision, history_revision, snapshot_source) =
            match &self.document {
                DocumentState::Editable(document)
                    if (document.dirty || document.durability_warning().is_some())
                        && document.active_save.is_none() =>
                {
                    (
                        document.path.clone(),
                        document.source.clone(),
                        document.content.text(),
                        document.disk_hash,
                        document.revision,
                        document.history.revision(),
                        document.content.text_snapshot(),
                    )
                }
                _ => return Task::none(),
            };
        let operation = match crate::operation_recovery::begin_operation(
            &window,
            self.descriptor.worktree.clone(),
            root.clone(),
        ) {
            Ok(operation) => operation,
            Err(error) => {
                if let DocumentState::Editable(document) = &mut self.document {
                    document.error = Some(error);
                    document.error_from_document_watch = false;
                }
                return Task::none();
            }
        };

        // The ticket is about the selected row, which is what a result is
        // matched against; the bytes go where they were read from.
        let identity = self.current_identity(card, path);
        self.next_save_ticket = self.next_save_ticket.wrapping_add(1).max(1);
        let ticket = SaveTicket {
            id: self.next_save_ticket,
            identity: identity.clone(),
            revision,
            history_revision,
            snapshot_source,
            snapshot: text.clone(),
        };
        if let DocumentState::Editable(document) = &mut self.document {
            // Background persistence is not a new editing gesture. Its
            // 800 ms debounce can expire inside a one-second typing group;
            // explicit Save seals that group at its public entry point.
            document.active_save = Some(ticket.clone());
            document.error = None;
            document.error_from_document_watch = false;
        }
        let saved_text = text.clone();
        cosmic::task::future(async move {
            let result = tokio::task::spawn_blocking(move || {
                operation.start();
                let result =
                    crate::filesystem_recovery_context::FilesystemRecoveryContext::acquire_for_save(
                        &root, &destination, &known,
                    )
                    .map_err(|error| {
                        #[cfg(any(test, feature = "test-support"))]
                        {
                            use std::io::Write as _;
                            let _ = writeln!(
                                std::io::stderr().lock(),
                                "[save-worker-diagnostic] stage=acquire_for_save boundary=Err fd_role=original_source source={:?} destination={:?} raw_errno=not_retained error={}",
                                root.path(),
                                destination,
                                error,
                            );
                        }
                        match error.authority {
                            Some(authority) => {
                                crate::editor::retained_save::RetainedSaveError::Recovery {
                                    message: error.message,
                                    authority,
                                }
                            }
                            None => crate::editor::retained_save::RetainedSaveError::Io(error.message),
                        }
                    })
                    .and_then(|context| {
                        let result = write(
                            &root,
                            &destination,
                            &text,
                            disk_hash,
                            overwrite,
                            &context,
                        );
                        #[cfg(any(test, feature = "test-support"))]
                        if let Err(error) = &result {
                            use std::io::Write as _;
                            let _ = writeln!(
                                std::io::stderr().lock(),
                                "[save-worker-diagnostic] stage=write boundary=Err fd_roles=original_source,recovery_placement source={:?} destination={:?} placement={:?} raw_errno=not_retained error={}",
                                root.path(),
                                destination,
                                context.placement().directory().path(),
                                error,
                            );
                        }
                        crate::editor::retained_save::finish_context(&context, result)
                    });
                let authority = match &result {
                    Ok(outcome) => outcome.recovery_authority(),
                    Err(error) => error.recovery_authority(),
                }
                .cloned();
                operation.finish(authority);
                result
            })
            .await
            .map_err(|error| {
                crate::editor::retained_save::RetainedSaveError::Io(format!(
                    "save worker failed: {error}"
                ))
            })
            .and_then(|result| result);
            RepositoryAction::RetainedSaveFinished {
                identity,
                ticket: ticket.id,
                revision,
                saved_text,
                result,
            }
        })
    }

    /// Saves a device pane's buffer on its device. The device holds the
    /// save to the file the buffer was read from, as a save here is held to
    /// this computer's; there is no crash-recovery copy on this computer to
    /// take custody of, because the bytes never touch its disk.
    pub(super) fn request_device_save(
        &mut self,
        card: CardId,
        overwrite: bool,
        device: Arc<dyn DeviceFiles>,
    ) -> Task<RepositoryAction> {
        if !self.original_read_attested {
            if let DocumentState::Editable(document) = &mut self.document {
                document.error = Some("Reopen this file before saving it.".into());
                document.error_from_document_watch = false;
            }
            return Task::none();
        }
        let (
            path,
            destination,
            text,
            disk_hash,
            disk_revision,
            overwrite,
            unconfirmed,
            revision,
            history_revision,
            snapshot_source,
        ) = match &self.document {
            DocumentState::Editable(document)
                if (document.dirty
                    || document.durability_warning().is_some()
                    || !document.device_unconfirmed.is_empty())
                    && document.active_save.is_none() =>
            {
                // Overwrite replaces the version the reader was shown, so
                // a change made after they looked is a conflict again.
                let (disk_hash, disk_revision, overwrite_current) = match &document.disk_version {
                    Some(DiskVersion {
                        disk_hash,
                        device_revision: Some(revision),
                        ..
                    }) if overwrite => (*disk_hash, Some(*revision), false),
                    _ => (document.disk_hash, document.device_revision, overwrite),
                };
                (
                    document.path.clone(),
                    document.source.clone(),
                    document.content.text(),
                    disk_hash,
                    disk_revision,
                    overwrite_current,
                    document.device_unconfirmed.clone(),
                    document.revision,
                    document.history.revision(),
                    document.content.text_snapshot(),
                )
            }
            _ => return Task::none(),
        };
        let identity = self.current_identity(card, path);
        self.next_save_ticket = self.next_save_ticket.wrapping_add(1).max(1);
        let ticket = SaveTicket {
            id: self.next_save_ticket,
            identity: identity.clone(),
            revision,
            history_revision,
            snapshot_source,
            snapshot: text.clone(),
        };
        if let DocumentState::Editable(document) = &mut self.document {
            document.active_save = Some(ticket.clone());
            document.error = None;
            document.error_from_document_watch = false;
        }
        let save = device_host::DeviceSave {
            worktree: identity.worktree.clone(),
            destination,
            text: text.clone(),
            disk_hash,
            disk_revision,
            unconfirmed,
            overwrite,
        };
        cosmic::task::future(async move {
            let saved =
                tokio::task::spawn_blocking(move || device_host::save(device.as_ref(), save))
                    .await
                    .unwrap_or_else(|error| device_host::DeviceSaved {
                        result: Err(FileIoError::Io(format!("save worker failed: {error}"))),
                        revision: None,
                        // Whatever it sent, the file's version is unknown.
                        earlier: EarlierSaves::Pending,
                    });
            RepositoryAction::DeviceSaveFinished {
                identity,
                ticket: ticket.id,
                revision,
                saved_text: text,
                result: saved.result,
                device_revision: saved.revision,
                earlier: saved.earlier,
            }
        })
    }

    /// The shell owns this subscription for every open buffer, including
    /// background tabs. Its identity is the document lifetime, not its path.
    pub fn document_subscription(&self, card: CardId) -> iced::Subscription<RepositoryAction> {
        let Some(watch) = &self.document_watch else {
            return iced::Subscription::none();
        };
        #[derive(Clone)]
        struct Source(CardId, DocumentWatch);
        impl std::hash::Hash for Source {
            fn hash<H: std::hash::Hasher>(&self, hasher: &mut H) {
                std::hash::Hash::hash(&self.0, hasher);
                std::hash::Hash::hash(&self.1.id(), hasher);
            }
        }
        iced::Subscription::run_with(Source(card, watch.clone()), |source| {
            let card = source.0;
            let watch = source.1.id();
            let receiver = source.1.receiver();
            iced::futures::stream::unfold(receiver, move |receiver| async move {
                receiver.recv().await.ok()?;
                Some((RepositoryAction::DocumentChanged { card, watch }, receiver))
            })
        })
    }

    /// Shows the file's new contents in the open buffer as one undoable edit,
    /// keeping the document, its caret, scroll position and comparisons.
    ///
    /// The working comparison follows the new text the way it follows typing;
    /// the index and committed sides it compares against are unchanged by a
    /// write to the worktree file.
    pub(super) fn reload_in_place(
        &mut self,
        card: CardId,
        text: String,
        disk_hash: blake3::Hash,
    ) -> Task<RepositoryAction> {
        let DocumentState::Editable(document) = &mut self.document else {
            return Task::none();
        };
        let edits = document.reload_from_disk(text, disk_hash);
        self.disk_comparison = None;
        self.push_lsp_edits(edits);
        // Completions and hover answered positions in the replaced text.
        self.dismiss_editor_results();
        self.refresh_find_matches();
        Task::batch([self.markdown_task(card), self.diagram_task(card)])
    }

    /// The comparison with the newer file on disk, while it still compares
    /// the buffer and the disk version the reader is deciding between.
    pub(super) fn current_disk_comparison(&self) -> Option<&DiskComparison> {
        let comparison = self.disk_comparison.as_ref()?;
        let DocumentState::Editable(document) = &self.document else {
            return None;
        };
        (self.accepts_selected(&comparison.identity)
            && comparison.revision == document.revision
            && document
                .disk_version
                .as_ref()
                .is_some_and(|version| version.disk_hash == comparison.disk_hash))
        .then_some(comparison)
    }

    /// Starts comparing the buffer with the newer file on disk, off the UI
    /// thread, and shows the comparison in the editor's place.
    pub(super) fn compare_with_disk(&mut self, card: CardId) -> Task<RepositoryAction> {
        let DocumentState::Editable(document) = &self.document else {
            return Task::none();
        };
        let Some(version) = &document.disk_version else {
            self.disk_comparison = None;
            return Task::none();
        };
        let identity = self.current_identity(card, document.path.clone());
        let (revision, disk_hash) = (document.revision, version.disk_hash);
        let cancellation = CancellationToken::new();
        // A comparison rebuilt for a newer file keeps the reader's place.
        let (viewport, horizontal, scroll_id) = self.disk_comparison.take().map_or_else(
            || (ListViewport::default(), 0.0, widget::Id::unique()),
            |previous| {
                (
                    previous.live_viewport(),
                    previous.live_horizontal(),
                    previous.scroll_id,
                )
            },
        );
        let comparison = |state| DiskComparison {
            identity: identity.clone(),
            revision,
            disk_hash,
            state,
            viewport,
            horizontal,
            scroll_id: scroll_id.clone(),
            scroll_seen: Cell::new(None),
        };
        let snapshot = document.content.text_snapshot();
        if snapshot.len() as u64 > MAX_DIFF_SIDE_BYTES
            || version.text.len() as u64 > MAX_DIFF_SIDE_BYTES
        {
            self.disk_comparison = Some(comparison(DiffState::ready(RenderedDiff::Error(
                "This file is too large to compare. Reload or keep your edits without a comparison."
                    .into(),
            ))));
            return Task::none();
        }
        let before: Arc<str> = Arc::from(version.text.as_str());
        let source = document.source.clone();
        let (syntax_theme, font) = (self.syntax_theme, self.editor_font);
        self.disk_comparison = Some(comparison(DiffState::Loading {
            request: 0,
            cancellation: cancellation.clone(),
        }));
        cosmic::task::future(async move {
            let result = tokio::task::spawn_blocking(move || {
                let after = snapshot.without_cached_text().text();
                build_document_diff(before, after, &source, syntax_theme, font, &cancellation)
            })
            .await
            .map_err(|error| format!("Diff worker failed: {error}"));
            RepositoryAction::DiskComparisonLoaded {
                identity,
                revision,
                disk_hash,
                result: result.map(|model| model.map(Box::new)),
            }
        })
    }

    pub(super) fn reload_changed_document(&mut self, card: CardId) -> Task<RepositoryAction> {
        if !self.document_reload_pending
            || self.document_reading
            || self.is_saving()
            || self.has_editor_recovery()
        {
            return Task::none();
        }
        let Some(selected) = &self.selected else {
            return Task::none();
        };
        let watch = self.document_watch.clone();
        if watch.is_none() && self.host.is_local() {
            return Task::none();
        }
        self.document_reload_pending = false;
        self.document_reading = true;
        let identity = self.current_identity(card, selected.path.clone());
        let retained_source = match &self.document {
            DocumentState::Editable(document)
            | DocumentState::Loading {
                predecessor: Some(document),
            } => Some(document.source.clone()),
            _ => None,
        };
        file_task(
            self.host.clone(),
            identity,
            self.document_tone,
            self.original_editor_root.clone(),
            retained_source,
            watch,
            true,
        )
    }

    pub fn update(&mut self, action: RepositoryAction) -> Task<RepositoryAction> {
        self.clear_resolved_operation_recovery();
        if let Some(authority) = action
            .recovery_authority()
            .filter(|authority| !authority.is_resolved())
        {
            self.editor_recovery = Some(
                match self.editor_recovery.take().filter(|old| !old.is_resolved()) {
                    Some(old) => old.combine(authority.clone()),
                    None => authority.clone(),
                },
            );
        }
        let card = action.card();
        // Another destination replaces an open still waiting on a save.
        if matches!(
            action,
            RepositoryAction::OpenWorkingDiff { .. }
                | RepositoryAction::OpenCommittedFile { .. }
                | RepositoryAction::BackToFiles { .. }
        ) {
            self.deferred_open = None;
        }
        let save_finished = matches!(
            action,
            RepositoryAction::SaveFinished { .. } | RepositoryAction::RetainedSaveFinished { .. }
        );
        let task = self.update_inner(action);
        let task = Task::batch([task, self.resume_deferred_open(save_finished)]);
        if let Some(active) = &self.find_replacement
            && !self.replacement_is_current(active)
        {
            active.cancellation.cancel();
        }
        Task::batch([
            task,
            self.find_task(card),
            self.reload_changed_document(card),
            self.sync_preview_find(card),
        ])
    }

    /// Searches the rendered preview while Find is open over it. A new
    /// search lands on the first match from the top of the viewport; a step
    /// scrolls to the match it moved to.
    pub(super) fn sync_preview_find(&mut self, card: CardId) -> Task<RepositoryAction> {
        if !self.find_open || !self.preview_surface_visible() {
            return Task::none();
        }
        let DocumentState::Editable(document) = &self.document else {
            return Task::none();
        };
        // The view's own style, so the parsed text's cached spans survive.
        let style =
            crate::design::markdown_settings(&cosmic::theme::active(), self.editor_font_size).style;
        if self.preview_find.sync(
            document.preview_generation,
            &document.markdown_items,
            &document.preview_text,
            document.markdown,
            style,
            &self.find_query,
            self.find_options,
        ) {
            self.preview_find_reveal = preview_find::Reveal::FromView;
        }
        let reveal = std::mem::take(&mut self.preview_find_reveal);
        if self.preview_find.total() == 0 {
            return Task::none();
        }
        match reveal {
            preview_find::Reveal::Nothing => Task::none(),
            preview_find::Reveal::Current => preview_find::scroll_to_current(
                self.preview_scroll_id.clone(),
                self.preview_fence_scroll.clone(),
                self.preview_find_target.clone(),
            ),
            preview_find::Reveal::FromView => {
                let revision = self.preview_find.revision();
                preview_find::first_in_view(
                    self.preview_scroll_id.clone(),
                    self.preview_find_target.clone(),
                )
                .map(move |occurrence| RepositoryAction::PreviewFindAnchored {
                    card,
                    revision,
                    occurrence,
                })
            }
        }
    }

    pub(super) fn update_inner(&mut self, action: RepositoryAction) -> Task<RepositoryAction> {
        if matches!(
            &action,
            RepositoryAction::Save { .. }
                | RepositoryAction::DiscardEdits { .. }
                | RepositoryAction::StageSelected { .. }
                | RepositoryAction::StageHunk { .. }
                | RepositoryAction::RevertHunk { .. }
                | RepositoryAction::ApplySourceSurface { .. }
                | RepositoryAction::ApplyMarkdownMode { .. }
                | RepositoryAction::ApplyDiffMode { .. }
                | RepositoryAction::ApplyDiffBasis { .. }
                | RepositoryAction::OpenExternal { .. }
        ) {
            self.toolbar_overflow_open = false;
        }
        match action {
            RepositoryAction::RefreshFiles { card } => self.initial_load(card),
            RepositoryAction::ListDirectory { card, path } => self.list_directory(card, path),
            RepositoryAction::SearchDirectory { card, query } => self.search_directory(card, query),
            RepositoryAction::DirectoryListed { identity, result } => {
                if identity.generation != self.file_list_generation {
                    return Task::none();
                }
                let FileListState::Ready(files) = &mut self.files else {
                    return Task::none();
                };
                let Ok(entries) = result else {
                    return Task::none();
                };
                let prefix = &identity.path;
                files
                    .retain(|file| file.path == *prefix || file.path.strip_prefix(prefix).is_err());
                files.extend(entries);
                files.sort_by(|left, right| left.path.cmp(&right.path));
                Task::none()
            }
            RepositoryAction::NewTerminal { .. }
            | RepositoryAction::DirectorySearchLoaded { .. } => Task::none(),
            RepositoryAction::Clipboard { card, op } => self.clipboard(card, op),
            RepositoryAction::ClipboardPasteRead { identity, text } => {
                if !self.accepts_selected(&identity) {
                    return Task::none();
                }
                self.update_inner(RepositoryAction::EditorAction {
                    card: identity.card,
                    action: text_editor::Action::Edit(text_editor::Edit::Paste(text)),
                })
            }
            RepositoryAction::StageSelected { .. } | RepositoryAction::StageHunk { .. } => {
                Task::none()
            }
            RepositoryAction::RevertHunk { card, hunk } => self.revert_hunk(card, &hunk),
            RepositoryAction::FileListUnchanged { identity } => {
                if !self.accepts_file_list(&identity) || identity.path != Path::new(".") {
                    return Task::none();
                }
                self.file_list_loading = false;
                self.file_list_started = None;
                self.background_file_refresh = false;
                if std::mem::take(&mut self.file_list_refresh_queued) {
                    return self.initial_load(identity.card);
                }
                // Nothing in the worktree moved, so nothing here moves
                // either: no rebuild, no assignment to `files`, no repaint.
                // A comparison that could not be named again last time, for
                // a save or a choice in progress, gets another chance.
                self.refresh_head_basis(identity.card)
            }
            RepositoryAction::FilesLoaded { identity, result } => {
                if !self.accepts_file_list(&identity) || identity.path != Path::new(".") {
                    return Task::none();
                }
                self.file_list_loading = false;
                self.file_list_started = None;
                if std::mem::take(&mut self.file_list_refresh_queued) {
                    // A save or mutation happened after this read started.
                    // Discard its status and perform one authoritative follow-up.
                    return self.initial_load(identity.card);
                }
                // Committed only now: a digest recorded for a list this card
                // never installed would make the next refresh believe the
                // worktree it describes is already on screen.
                let deposited = self
                    .file_list_deposit
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner())
                    .clone()
                    .filter(|deposit| deposit.generation == identity.generation);
                self.file_list_digest = deposited.as_ref().map(|deposit| deposit.digest);
                let head_moved = match deposited {
                    Some(deposit) => self
                        .list_head
                        .replace(deposit.head.clone())
                        .is_some_and(|previous| previous != deposit.head),
                    None => false,
                };
                let result = result.map(|files| self.merge_directory_listing(files));
                let changed = match (&result, &self.selected) {
                    (Ok(after), Some(selected)) => {
                        // A successful save already updates this snapshot.
                        // Comparing the older list would discard its current
                        // native diff after every first autosave.
                        after
                            .iter()
                            .find(|file| file.path == selected.path)
                            .map_or(selected.changed(), |file| status_moved(file, selected))
                    }
                    _ => false,
                };
                // A moved `HEAD` changes what the staged comparison is taken
                // against even when the file's own status reads the same, and
                // whichever read sees the move first is the only one that
                // will.
                let background_changed =
                    (std::mem::take(&mut self.background_file_refresh) && changed) || head_moved;
                if background_changed {
                    self.drop_mutable_diffs();
                }
                let refresh_selected =
                    (self.mutation_refresh_pending || background_changed) && result.is_ok();
                self.files = result.map_or_else(FileListState::Failed, FileListState::Ready);
                let rebase = self.refresh_head_basis(identity.card);
                let relist = Task::batch([self.relist_expanded_directories(identity.card), rebase]);
                if refresh_selected {
                    self.mutation_refresh_pending = false;
                    Task::batch([relist, self.refresh_selected_status(identity.card)])
                } else {
                    relist
                }
            }
            RepositoryAction::OpenFile { .. } | RepositoryAction::OpenFileFromBrowser { .. }
                if self.blocks_navigation() =>
            {
                self.defer_open(action)
            }
            RepositoryAction::OpenFile { card, path } => {
                self.deferred_open = None;
                self.open_file(card, path)
            }
            RepositoryAction::OpenFileFromBrowser { card, path } => {
                self.deferred_open = None;
                let path = path.as_path().to_path_buf();
                let file = self.file(&path).cloned().unwrap_or(RepositoryFile {
                    path,
                    ..RepositoryFile::default()
                });
                if file.directory {
                    return Task::none();
                }
                self.open_file_entry(card, file)
            }
            RepositoryAction::DocumentReloaded { identity, result } => {
                self.update_inner(RepositoryAction::FileLoadedAt { identity, result })
            }
            RepositoryAction::RetryDocumentWatch { .. } => {
                self.document_reload_pending = self.document_watch.is_some();
                Task::none()
            }
            RepositoryAction::DocumentChanged { card: _, watch } => {
                if self
                    .document_watch
                    .as_ref()
                    .is_some_and(|current| current.id() == watch)
                {
                    self.document_reload_pending = true;
                }
                Task::none()
            }
            RepositoryAction::FileLoadedAt {
                mut identity,
                result,
            } => {
                let result = result.map(|read| *read);
                if !self.accepts_selected(&identity) {
                    return Task::none();
                }
                self.document_reading = false;
                let watched = result.as_ref().ok().and_then(|read| read.watch_revision);
                if let (Some(revision), Some(watch)) = (watched, &self.document_watch)
                    && revision != watch.revision()
                {
                    self.document_reload_pending = true;
                    return Task::none();
                }
                // A device pane has no watch, and reads in the background
                // only to learn what a conflicting save found.
                let background = (self.document_watch.is_some() || !self.host.is_local())
                    && !matches!(self.document, DocumentState::Loading { .. });
                // A save's events are reconciled against its final disk hash.
                if background && (self.is_saving() || self.has_editor_recovery()) {
                    self.document_reload_pending = true;
                    return Task::none();
                }
                let mut device_revision = None;
                let mut local_revision = None;
                let mut editorconfig = crate::editor_indent::EditorConfig::default();
                let result = match result {
                    Ok(read) if read.worktree() == identity.worktree => {
                        local_revision = read.local_revision;
                        editorconfig = read.editorconfig;
                        let (origin, result) = read.into_parts();
                        if let crate::editor::ReadOrigin::Device { revision } = origin {
                            device_revision = revision;
                        }
                        if let crate::editor::ReadOrigin::Local(root) = origin
                            && !self.set_original_editor_root(root)
                        {
                            Err(FileIoError::Io(
                                "The file read belongs to another physical root; reopen the pane"
                                    .into(),
                            ))
                        } else {
                            result
                        }
                    }
                    Ok(_) => Err(FileIoError::Io(
                        "The file read belongs to another worktree".into(),
                    )),
                    Err(error) => Err(error),
                };
                // A refused noneditable replacement does not attest the old
                // retained buffer merely because its read succeeded.
                let attested = result.is_ok() && !self.rejects_reload_replacement(&result);
                if !matches!(
                    &result,
                    Ok(LoadedFile {
                        content: FileContent::Editable { .. },
                        ..
                    })
                ) {
                    self.file_histories.invalidate(&identity.path);
                }
                if background {
                    let comparing = self.current_disk_comparison().is_some();
                    if let DocumentState::Editable(document) = &mut self.document {
                        let unchanged = matches!(&result, Ok(LoadedFile { source, content: FileContent::Editable { content_hash, .. } })
                            if *content_hash == document.disk_hash && *source == document.source
                                && device_revision == document.device_revision);
                        if unchanged {
                            // The validated original-root read may recover a
                            // failed explicit Reload without replacing its
                            // retained buffer or clearing a newer Save error.
                            self.original_read_attested = attested;
                            document.clear_document_watch_error();
                            return Task::none();
                        }
                        // A missing or refused symlink target is classified
                        // as read-only rather than an I/O error. It still
                        // cannot replace the last readable editor buffer.
                        let unavailable = result.is_err()
                            || matches!(
                                &result,
                                Ok(LoadedFile {
                                    content: FileContent::ReadOnly(ReadOnlyReason::Symlink { .. }),
                                    ..
                                })
                            );
                        let held = document.dirty
                            || !document.device_unconfirmed.is_empty()
                            || document.durability_warning().is_some()
                            || (document.error.is_some() && !document.error_from_document_watch);
                        // Still the same file and still text, so the buffer
                        // can take the new contents as an edit of its own.
                        let in_place = matches!(&result, Ok(LoadedFile { source, content: FileContent::Editable { .. } }) if *source == document.source);
                        if in_place && !held {
                            let Ok(LoadedFile {
                                content:
                                    FileContent::Editable {
                                        text, content_hash, ..
                                    },
                                ..
                            }) = result
                            else {
                                unreachable!("an in-place reload reads editable text");
                            };
                            self.original_read_attested = attested;
                            // A change on disk is not a foreground navigation,
                            // and must not take the keyboard.
                            self.pending_editor_focus = None;
                            document.device_revision = device_revision;
                            return self.reload_in_place(identity.card, text, content_hash);
                        }
                        if unavailable || held {
                            if let Ok(LoadedFile {
                                content: FileContent::Editable { content_hash, .. },
                                ..
                            }) = &result
                                && in_place
                                && document.disk_version.as_ref().is_some_and(|version| {
                                    version.disk_hash == *content_hash
                                        && version.device_revision == device_revision
                                })
                            {
                                // Already the version the reader is deciding
                                // about.
                                return Task::none();
                            }
                            match result {
                                Ok(LoadedFile {
                                    content:
                                        FileContent::Editable {
                                            text, content_hash, ..
                                        },
                                    ..
                                }) if in_place => document.observe_disk(text, content_hash, device_revision),
                                Err(error) => document.note_document_watch_error(format!("File unavailable on disk: {error}. Your text is preserved. Reload to retry.")),
                                Ok(LoadedFile { source, content: FileContent::ReadOnly(reason @ ReadOnlyReason::Symlink { .. }) }) => document.note_document_watch_error(format!("File unavailable on disk: {} Your text is preserved. Reload to retry.", read_only_detail(&source, &reason))),
                                Ok(LoadedFile { content: FileContent::Editable { .. }, .. }) => document.note_document_watch_error("The link now points to a different file. Your edits are kept. Reload to open the file it points to now.".into()),
                                Ok(_) => document.note_document_watch_error("The file changed on disk and no longer opens as editable text. Your edits are kept. Reload to open it as it is now.".into()),
                            }
                            // An open comparison follows the file it compares
                            // against, or closes once there is none.
                            if comparing {
                                return self.compare_with_disk(identity.card);
                            }
                            self.disk_comparison = None;
                            return Task::none();
                        }
                    }
                    // A new buffer must not share revision-zero jobs or find
                    // caches with the old document, even at the same path.
                    identity = self.next_identity(identity.card, identity.path.clone());
                    self.capture_native_viewport();
                    if let Some(navigation) = self.navigation()
                        && let Some(editor) = navigation.editor
                    {
                        self.pending_editor_navigation = Some((identity.path.clone(), editor));
                    }
                    self.push_lsp_close_notification();
                    self.dismiss_editor_results();
                    self.drop_mutable_diffs();
                }
                let card = identity.card;
                // A reload of a kept buffer carries that buffer's own history.
                let opening = matches!(self.document, DocumentState::Loading { predecessor: None });
                // A Reload the buffer on screen takes as an edit: the read is
                // now the version on disk its device saves are held against.
                let kept = matches!(&self.document, DocumentState::Loading { predecessor: Some(document) }
                    if matches!(&result, Ok(LoadedFile { source, content: FileContent::Editable { .. } })
                        if *source == document.source));
                let task = self.update_inner(RepositoryAction::FileLoaded { identity, result });
                self.original_read_attested = attested;
                if attested && let DocumentState::Editable(document) = &mut self.document {
                    document.device_revision = device_revision;
                    if kept {
                        document.settle_unconfirmed(device_revision);
                    }
                    document.local_history_revision = local_revision;
                    document.set_editorconfig(editorconfig);
                    if opening
                        && let Some(retained) = self
                            .file_histories
                            .take(&document.path, &document.disk_revision())
                        && retained.line_layout == document.history_line_layout()
                    {
                        document.history = retained.history;
                        document.saved_history_revision = document.history.revision();
                        document.reload_undo = retained.reload_undo;
                    }
                }
                if background {
                    // Restoring the caret is not a foreground navigation.
                    self.pending_editor_focus = None;
                    self.refresh_find_matches();
                    Task::batch([task, self.diagram_task(card)])
                } else {
                    task
                }
            }
            RepositoryAction::FileLoaded { identity, result } => {
                if !self.accepts_selected(&identity) {
                    return Task::none();
                }
                if let Some(input) = self.reload_input.take() {
                    self.last_editor_input = input;
                }
                self.original_read_attested = false;
                if self.rejects_reload_replacement(&result) {
                    let detail = match &result {
                        Err(error) => {
                            local_file_error_detail(&identity.worktree.join(&identity.path), error)
                        }
                        Ok(LoadedFile {
                            source,
                            content: FileContent::ReadOnly(reason),
                        }) => read_only_detail(source, reason),
                        Ok(_) => "The file no longer opens as editable text.".into(),
                    };
                    let DocumentState::Loading { predecessor } = &mut self.document else {
                        unreachable!("only a retained reload rejects its replacement");
                    };
                    let mut document = predecessor
                        .take()
                        .expect("the rejected reload retains its buffer");
                    document.error = Some(format!(
                        "Reload did not replace the editor buffer; your edits were kept. {detail}"
                    ));
                    document.error_from_document_watch = false;
                    self.document = DocumentState::Editable(document);
                    // A location requested for the rejected disk read must not
                    // move the retained buffer's original caret or selection.
                    self.pending_editor_navigation = None;
                    self.pending_line = None;
                    // The accepted read can finish while another surface or
                    // dialog owns the keyboard. Let the shell restore focus
                    // only when this editor is mounted and owns input again.
                    self.pending_editor_focus = Some(identity.clone());
                    self.pending_fragment = None;
                    self.push_lsp_open(&identity.worktree);
                    self.refresh_find_matches();
                    // The kept comparison is asked for again, as on any
                    // landing.
                    return Task::batch([
                        self.restore_visible_scroll(),
                        self.ensure_current_diff(identity.card),
                    ]);
                }
                // A Reload of the buffer it kept on screen takes the file's
                // text as an edit of that buffer, as a change on disk is
                // taken: the caret, selection and view stay on their text,
                // and Undo brings the reader's own text back.
                if let DocumentState::Loading { predecessor } = &mut self.document
                    && let Some(document) = predecessor.take_if(|document| {
                        matches!(&result, Ok(LoadedFile {
                            source,
                            content: FileContent::Editable { .. },
                        }) if *source == document.source)
                    })
                {
                    let Ok(LoadedFile {
                        content:
                            FileContent::Editable {
                                text, content_hash, ..
                            },
                        ..
                    }) = result
                    else {
                        unreachable!("only an editable read of the same file reloads in place");
                    };
                    let mut document = document;
                    document.error = None;
                    document.error_from_document_watch = false;
                    // The protocol was closed for the read; it reopens on
                    // the reloaded text, so the edits themselves go unsaid.
                    drop(document.reload_from_disk(text, content_hash));
                    self.document = DocumentState::Editable(document);
                    self.pending_editor_focus = Some(identity.clone());
                    self.push_lsp_open(&identity.worktree);
                    self.dismiss_editor_results();
                    self.refresh_find_matches();
                    // The buffer already shows its place; a place asked for
                    // during the read, such as a visit from history, moves it.
                    if self.apply_pending_editor_navigation()
                        && let DocumentState::Editable(document) = &mut self.document
                    {
                        document
                            .content
                            .restore_scroll_position(self.viewports.editor);
                    }
                    let line = match self.pending_line.take() {
                        Some((path, line, column)) if path == identity.path => {
                            self.set_surface_mode(SourceSurface::Editor, MarkdownMode::Edit);
                            self.go_to_line(identity.card, line, column)
                        }
                        _ => None,
                    };
                    let fragment = self
                        .pending_fragment
                        .take()
                        .map_or_else(Task::none, |fragment| {
                            self.preview_fragment(identity.card, &fragment)
                        });
                    // The open asked Git again for the comparison it kept on
                    // screen, as the reader asked for a fresh read.
                    return Task::batch([
                        line.unwrap_or_else(Task::none),
                        self.restore_visible_scroll(),
                        self.ensure_current_diff(identity.card),
                        self.markdown_task(identity.card),
                        self.diagram_task(identity.card),
                        fragment,
                    ]);
                }
                // A kept buffer this read does not continue goes the way any
                // replaced buffer goes; nothing typed into it is waiting.
                if matches!(
                    self.document,
                    DocumentState::Loading {
                        predecessor: Some(_)
                    }
                ) {
                    self.pending_diff_source = None;
                    self.clear_find();
                    // Nor is the comparison it kept on screen this file's.
                    self.stale_diff = None;
                }
                // Captured coordinates belong to the old buffer, even when
                // both documents have revision zero. Keep an active scope so
                // Find reports its existing stale-selection refusal until the
                // user deliberately captures a range in the replacement.
                self.find_selection_revision = None;
                self.find_selection_candidate = None;
                // Fresh navigation needs the same loading-to-editor handoff
                // as a restored caret. Background reads clear this request
                // before returning to the shell; they never claim input.
                let loaded_focus = (matches!(self.document, DocumentState::Loading { .. })
                    || self.restores_editor_navigation(&identity))
                .then(|| identity.clone());
                // The file the buffer this read replaces came from, when its
                // content read as Markdown. A fresh read of the same file
                // holds on to that the way an edit would.
                let read_as_markdown = match &self.document {
                    DocumentState::Editable(document)
                    | DocumentState::Loading {
                        predecessor: Some(document),
                    } if document.markdown
                        && matches!(document.language, LanguageSource::Content { .. }) =>
                    {
                        Some(document.source.clone())
                    }
                    _ => None,
                };
                self.document = match result {
                    Ok(LoadedFile {
                        source,
                        content:
                            FileContent::Editable {
                                text,
                                content_hash,
                                markdown,
                            },
                    }) => {
                        let mut document = EditorDocument::new(
                            identity.path,
                            source,
                            text,
                            content_hash,
                            markdown,
                        );
                        if let Some(language) = self.language_choice(&document.source) {
                            document.choose_language(Some(language));
                        } else if read_as_markdown.as_ref() == Some(&document.source) {
                            document.hold_markdown();
                        }
                        DocumentState::Editable(document)
                    }
                    Ok(LoadedFile {
                        source,
                        content:
                            FileContent::Image {
                                width,
                                height,
                                file_bytes,
                                has_transparency,
                                tiles,
                            },
                    }) => {
                        let zoom = match &self.document {
                            DocumentState::Image {
                                source: existing,
                                zoom,
                                ..
                            } if existing == &source => *zoom,
                            _ => crate::editor::ImageZoom::default_for(width, height),
                        };
                        DocumentState::Image {
                            source,
                            image: crate::image_surface::TiledImage::from_tiles(
                                width,
                                height,
                                has_transparency,
                                tiles,
                            ),
                            file_bytes,
                            zoom,
                        }
                    }
                    Ok(LoadedFile {
                        source,
                        content: FileContent::Pdf { pages, page, copy },
                    }) => DocumentState::Pdf {
                        handle: iced::widget::image::Handle::from_rgba(
                            page.width,
                            page.height,
                            page.rgba,
                        ),
                        width: page.width,
                        height: page.height,
                        points_wide: page.points_wide,
                        page: page.index,
                        // A freshly opened document is drawn at the pane's
                        // width, which is the zoom the load rendered it for.
                        zoom: crate::editor::PdfZoom::default(),
                        // The tone the load baked into these pixels, not the
                        // theme as it is now: the two differ when the reader
                        // changed their shell while the document rendered.
                        tone: self.document_tone,
                        // The same absolute path the load resolved, or the
                        // copy of a device's document, because every later
                        // page is read from the file again.
                        path: copy.unwrap_or_else(|| identity.worktree.join(&source)),
                        source,
                        pages,
                        rendering: None,
                        message: None,
                        // A freshly opened document follows the theme until
                        // the reader says otherwise.
                        chosen_tone: None,
                    },
                    // The notice is about the file that was classified: for
                    // a refused link the link that failed, which in a chain
                    // is not the row, and otherwise the file the row led to.
                    Ok(LoadedFile {
                        source,
                        content: FileContent::ReadOnly(reason),
                    }) => DocumentState::ReadOnly {
                        path: source,
                        reason,
                    },
                    Err(error) => {
                        let path = identity.worktree.join(&identity.path);
                        let message = local_file_error_detail(&path, &error);
                        DocumentState::Failed { path, message }
                    }
                };
                if matches!(self.document, DocumentState::Editable(_)) {
                    self.pending_editor_focus = loaded_focus;
                    self.apply_pending_editor_navigation();
                    if let DocumentState::Editable(document) = &mut self.document {
                        document
                            .content
                            .restore_scroll_position(self.viewports.editor);
                    }
                }
                let mut line_task = Task::none();
                if let Some((path, line, column)) = self.pending_line.take()
                    && self.selected.as_ref().is_some_and(|file| file.path == path)
                    && matches!(self.document, DocumentState::Editable(_))
                {
                    // The reader asked for a line of the source, which a
                    // Markdown preview or a diff doesn't show. Nothing is
                    // mounted yet, so there is no viewport for the mode
                    // actions to capture or align: the surface is simply
                    // chosen, and the restore below shows it.
                    self.set_surface_mode(SourceSurface::Editor, MarkdownMode::Edit);
                    line_task = self
                        .go_to_line(identity.card, line, column)
                        .unwrap_or_else(Task::none);
                }
                self.refresh_find_matches();
                // A read-only or unreadable file is not a document a language
                // server can serve, and `push_lsp_open` reports nothing for
                // either of them.
                self.push_lsp_open(&identity.worktree);
                // A theme change while the document was rendering had no page
                // to re-render, so the page reconciles with the shell as it is
                // now. Nothing to reconcile renders nothing.
                let retone = self.retone_document(identity.card, &cosmic::theme::active());
                // The row may already have asked Git about itself, which for a
                // symbolic link is the link. The buffer is the target, so that
                // comparison is discarded and read again from the target.
                if self.followed_source().is_some() {
                    self.drop_mutable_diffs();
                }
                // The comparison the shown buffer reads: Diff's rows, or the
                // index baseline Edit marks the uncommitted lines against.
                let reload = self.ensure_current_diff(identity.card);
                let fragment = self
                    .pending_fragment
                    .take()
                    .map_or_else(Task::none, |fragment| {
                        self.preview_fragment(identity.card, &fragment)
                    });
                Task::batch([
                    retone,
                    self.restore_visible_scroll(),
                    reload,
                    fragment,
                    line_task,
                ])
            }
            RepositoryAction::PdfTone { card, tone } => {
                let DocumentState::Pdf {
                    page,
                    zoom,
                    chosen_tone,
                    ..
                } = &mut self.document
                else {
                    return Task::none();
                };
                *chosen_tone = Some(tone);
                let (page, zoom) = (*page, *zoom);
                self.update(RepositoryAction::PdfPage {
                    card,
                    page,
                    tone,
                    zoom,
                })
            }
            RepositoryAction::PdfZoom { card, zoom } => {
                let DocumentState::Pdf { page, tone, .. } = &self.document else {
                    return Task::none();
                };
                let (page, tone) = (*page, *tone);
                self.update(RepositoryAction::PdfPage {
                    card,
                    page,
                    tone,
                    zoom,
                })
            }
            RepositoryAction::ImageZoom { card: _, zoom } => {
                if let DocumentState::Image { zoom: current, .. } = &mut self.document {
                    *current = zoom;
                }
                Task::none()
            }
            RepositoryAction::PdfPage {
                card,
                page,
                tone,
                zoom,
            } => {
                let DocumentState::Pdf {
                    path,
                    pages,
                    page: current,
                    tone: current_tone,
                    zoom: current_zoom,
                    rendering,
                    message,
                    ..
                } = &mut self.document
                else {
                    return Task::none();
                };
                if page >= *pages {
                    return Task::none();
                }
                let wanted = PdfView { page, tone, zoom };
                // What is drawn right now, which is what the display fields
                // hold whenever no render is in flight.
                let drawn = PdfView {
                    page: *current,
                    tone: *current_tone,
                    zoom: *current_zoom,
                };
                if wanted == drawn && rendering.is_none() {
                    return Task::none();
                }
                // The page, tone and zoom move now so the controls reflect
                // where the reader is going, while the image keeps showing the
                // page they can still read until its replacement arrives.
                *current = page;
                *current_tone = tone;
                *current_zoom = zoom;
                *message = None;
                if let Some(active) = rendering {
                    // A render is already running. Starting a second one would
                    // reparse the document and rasterize a page nobody will
                    // see, so this turn waits, and replaces whichever turn was
                    // waiting before it. Asking again for what is already
                    // being rendered queues nothing.
                    active.pending = (active.requested != wanted).then_some(wanted);
                    return Task::none();
                }
                self.pdf_request = self.pdf_request.wrapping_add(1);
                let request = self.pdf_request;
                let path = path.clone();
                *rendering = Some(PdfRender {
                    request,
                    requested: wanted,
                    drawn,
                    pending: None,
                });
                pdf_page_task(card, path, wanted, request)
            }
            RepositoryAction::PdfPageRendered {
                card,
                request,
                result,
            } => {
                // Read before the document is borrowed, because the intent
                // lives beside it rather than in it.
                let intended = self.document_tone;
                let DocumentState::Pdf {
                    source: _,
                    path,
                    pages,
                    page,
                    tone,
                    zoom,
                    handle,
                    width,
                    height,
                    points_wide,
                    rendering,
                    message,
                    chosen_tone,
                } = &mut self.document
                else {
                    return Task::none();
                };
                // One fence: a page the reader has already turned away from
                // must not replace the one they are looking at now.
                let Some(active) = rendering.take_if(|active| active.request == request) else {
                    return Task::none();
                };
                // What the next render, if the reader queued one, will have to
                // put back should it fail.
                let drawn = match result {
                    Ok(rendered) => {
                        // The child re-read the file, so its page count is
                        // newer than the one the open reported and the counter
                        // follows it rather than a count from before.
                        *pages = rendered.pages;
                        let raster = rendered.page;
                        *width = raster.width;
                        *height = raster.height;
                        // A page's printed width can differ from the last
                        // one's, because a document may mix page sizes, and
                        // every zoom step is a fraction of it.
                        *points_wide = raster.points_wide;
                        *handle = iced::widget::image::Handle::from_rgba(
                            raster.width,
                            raster.height,
                            raster.rgba,
                        );
                        PdfView {
                            // The index the child rendered, not the one it was
                            // asked for, because the drawn page is what the
                            // counter has to name.
                            page: raster.index,
                            ..active.requested
                        }
                    }
                    Err(reason) => {
                        // The previously rendered page stays on screen, so
                        // everything that describes it goes back too: a
                        // counter, a tooltip, a tone toggle or a zoom control
                        // naming a page nobody drew would also make the next
                        // turn skip one. The message is only worth showing
                        // while the reader is still on the page it is about; a
                        // turn they have already made replaces it.
                        if active.pending.is_none() {
                            *message = Some(reason);
                        }
                        active.drawn
                    }
                };
                // A theme change and the raster it invalidates do not arrive
                // in a defined order, so a page can land rendered for the
                // theme that was on its way out. Comparing what was drawn
                // against the tone the application last asked for converges
                // without assuming either order, and without consulting a
                // global whose own update is a separate command.
                let pending = active.pending.or_else(|| {
                    (chosen_tone.is_none() && drawn.tone != intended).then_some(PdfView {
                        tone: intended,
                        ..drawn
                    })
                });
                let Some(next) = pending else {
                    (*page, *tone, *zoom) = (drawn.page, drawn.tone, drawn.zoom);
                    return Task::none();
                };
                self.pdf_request = self.pdf_request.wrapping_add(1);
                let request = self.pdf_request;
                let path = path.clone();
                *rendering = Some(PdfRender {
                    request,
                    requested: next,
                    drawn,
                    pending: None,
                });
                pdf_page_task(card, path, next, request)
            }
            RepositoryAction::DiffLoaded {
                identity,
                basis,
                request,
                content,
            } => {
                let content = *content;
                // Three independent fences: the generation and path in the
                // identity, the per-basis slot the result is keyed by, and the
                // request counter within that slot. A result for a basis the
                // user has left lands in its own slot and is displayed by
                // nothing; a superseded result for the same basis is dropped.
                let current_request = matches!(
                    self.diff_state(&basis),
                    Some(DiffState::Loading { request: active, .. }) if *active == request
                );
                if self.accepts_selected(&identity) && current_request {
                    let current = basis == self.diff_basis;
                    self.set_diff_state(basis, DiffState::ready(content));
                    if current {
                        self.diff_change =
                            self.diff_change.min(self.change_count().saturating_sub(1));
                        // Edit reads the comparison only for its markers, so
                        // its buffer and scroll stay where the reader has them.
                        if self.source_surface == SourceSurface::Diff {
                            self.restore_native_viewport();
                            return self.restore_visible_scroll();
                        }
                    }
                }
                Task::none()
            }
            RepositoryAction::EditorAction { card, action } => {
                // While a Reload reads the file, the buffer it keeps on screen
                // still scrolls and takes the caret and selection, which the
                // read then carries through as it lands as an edit. It takes
                // no typing meanwhile, and says so on screen.
                if let DocumentState::Loading {
                    predecessor: Some(document),
                } = &mut self.document
                {
                    if self.source_surface != SourceSurface::Editor
                        || self.markdown_mode == MarkdownMode::Preview
                    {
                        return Task::none();
                    }
                    // The text is about to change under any edit, so the
                    // buffer reads as read-only until the read lands.
                    if matches!(action, text_editor::Action::Edit(_)) {
                        return Task::none();
                    }
                    let moved = !matches!(action, text_editor::Action::Scroll { .. });
                    let cleared = matches!(action, text_editor::Action::ClearSelection);
                    let _ = document.apply(action);
                    if moved {
                        if !cleared {
                            // The read restores the input it began with;
                            // the reader has since come back to the buffer.
                            self.last_editor_input = EditorInput::Source;
                            self.reload_input = Some(EditorInput::Source);
                        }
                        self.dismiss_editor_results();
                        if self.find_open {
                            self.find_selection_candidate = self.current_selection_scope();
                        }
                    }
                    return Task::none();
                }
                // No buffer is mounted outside Edit, so an action arriving
                // from any other surface is a stale message about a surface
                // that has already been replaced.
                if !self.editable_surface_visible() {
                    return Task::none();
                }
                if !matches!(
                    action,
                    text_editor::Action::Scroll { .. } | text_editor::Action::ClearSelection
                ) {
                    self.last_editor_input = EditorInput::Source;
                }
                if !matches!(action, text_editor::Action::Scroll { .. }) {
                    self.dismiss_editor_results();
                }
                let moved = !matches!(
                    action,
                    text_editor::Action::Edit(_) | text_editor::Action::Scroll { .. }
                );
                let applied = match &mut self.document {
                    DocumentState::Editable(document) => document.apply(action),
                    _ => Applied::Unchanged,
                };
                // A caret movement is not a document change, and neither is
                // an edit that found nothing to change. Bumping the version
                // for one would leave every request the user makes next
                // quoting a version the server has never been sent.
                match applied {
                    Applied::Changed(edit) => {
                        self.push_lsp_change(edit);
                        self.markdown_task(card)
                    }
                    Applied::Unchanged => {
                        if self.find_open && moved {
                            self.find_selection_candidate = self.current_selection_scope();
                        }
                        Task::none()
                    }
                }
            }
            RepositoryAction::Language { card, action } => {
                let diagnostic = matches!(action, EditorLspAction::Diagnostic(_));
                match action {
                    EditorLspAction::Next(forward) if !self.language.completions.is_empty() => {
                        let count = self.language.completions.len();
                        self.language.selected = if forward {
                            (self.language.selected + 1) % count
                        } else {
                            (self.language.selected + count - 1) % count
                        };
                    }
                    EditorLspAction::Diagnostic(forward) => self.navigate_diagnostic(forward),
                    EditorLspAction::Dismiss => self.dismiss_editor_results(),
                    _ => {}
                }
                if diagnostic {
                    self.focus_editor(card)
                } else {
                    Task::none()
                }
            }
            RepositoryAction::Save { card, overwrite } => self.request_save(card, overwrite),
            RepositoryAction::ReadingDue { identity } => {
                if self.accepts_selected(&identity) && self.retains_reload_buffer() {
                    self.reading_shown = true;
                }
                Task::none()
            }
            RepositoryAction::AutoSaveDue {
                identity,
                revision,
                ticket,
            } => {
                if ticket != self.next_auto_save_ticket
                    || !self.accepts_selected(&identity)
                    || self.auto_save_pending != Some((identity.generation, revision))
                    || self.auto_save_revision() != Some(revision)
                {
                    return Task::none();
                }
                self.auto_save_pending = None;
                self.request_save_inner(identity.card, false)
            }
            RepositoryAction::RetainedSaveFinished {
                identity,
                ticket,
                revision,
                saved_text,
                result,
            } => {
                let cleanup = result
                    .as_ref()
                    .ok()
                    .and_then(|outcome| outcome.recovery_authority())
                    .cloned();
                let owns_snapshot = matches!(&self.document, DocumentState::Editable(document)
                    if document.active_save.as_ref().is_some_and(|active| active.id == ticket && active.identity == identity && active.revision == revision && active.snapshot == saved_text));
                if owns_snapshot
                    && let Ok(outcome) = &result
                    && matches!(outcome.outcome(), SaveOutcome::Saved { .. })
                    && let DocumentState::Editable(document) = &mut self.document
                {
                    document.local_history_revision = outcome.published_revision;
                }
                let result = result
                    .map(|outcome| outcome.into_parts().0)
                    .map_err(|error| FileIoError::Io(error.to_string()));
                let task = self.update_inner(RepositoryAction::SaveFinished {
                    identity,
                    ticket,
                    revision,
                    saved_text,
                    result,
                });
                if owns_snapshot && let DocumentState::Editable(document) = &mut self.document {
                    document.cleanup_recovery = cleanup;
                }
                task
            }
            RepositoryAction::DeviceSaveFinished {
                identity,
                ticket,
                revision,
                saved_text,
                result,
                device_revision,
                earlier,
            } => {
                if let DocumentState::Editable(document) = &mut self.document
                    && document.active_save.as_ref().is_some_and(|active| {
                        active.id == ticket
                            && active.identity == identity
                            && active.revision == revision
                            && active.snapshot == saved_text
                    })
                {
                    match earlier {
                        EarlierSaves::Pending => {}
                        EarlierSaves::Settled { current } => document.settle_unconfirmed(current),
                        // Those held to versions the file has left can't
                        // land, but their texts still name versions this
                        // buffer wrote, until it reads or saves a newer one.
                        EarlierSaves::Joined { held_to } => {
                            let save = (held_to, blake3::hash(saved_text.as_bytes()));
                            if !document.device_unconfirmed.contains(&save) {
                                document.device_unconfirmed.push(save);
                            }
                        }
                    }
                    if matches!(result, Ok(SaveOutcome::Saved { .. })) {
                        document.device_revision = device_revision;
                    }
                }
                self.update_inner(RepositoryAction::SaveFinished {
                    identity,
                    ticket,
                    revision,
                    saved_text,
                    result,
                })
            }
            RepositoryAction::SaveFinished {
                identity,
                ticket,
                revision,
                saved_text,
                result,
            } => {
                let active_matches = matches!(
                    &self.document,
                    DocumentState::Editable(document)
                        if document.active_save.as_ref().is_some_and(|active| {
                            active.id == ticket
                                && active.identity == identity
                                && active.revision == revision
                                && active.snapshot == saved_text
                        })
                );
                if !active_matches {
                    if let DocumentState::Editable(document) = &mut self.document
                        && document.active_save.is_some()
                    {
                        document.active_save = None;
                        document.dirty = true;
                        document.conflict = true;
                        document.error = Some(
                            "The save result did not match the active document snapshot; the disk state is unknown. Reload or overwrite before leaving."
                                .into(),
                        );
                        document.error_from_document_watch = false;
                    }
                    return Task::none();
                }
                let mut saved = false;
                if let DocumentState::Editable(document) = &mut self.document {
                    let ticket = document.active_save.take().expect("matched save ticket");
                    document.error_from_document_watch = false;
                    match result {
                        Ok(SaveOutcome::Saved {
                            content_hash,
                            durability,
                        }) => {
                            document.saved_text = saved_text;
                            document.disk_hash = content_hash;
                            document.saved_history_revision = ticket.history_revision;
                            document.saved_snapshot = ticket.snapshot_source;
                            document.refresh_dirty();
                            let undone = document
                                .disk_version
                                .as_ref()
                                .is_some_and(|version| version.undone);
                            // The buffer now is the file, whichever version
                            // was waiting to be chosen.
                            document.resolve_disk_state();
                            self.disk_comparison = None;
                            if undone && document.dirty {
                                // Undone past this save while it was written:
                                // the buffer is still text the reader took
                                // back from the file, and must not be saved
                                // over it unasked.
                                document.conflict = true;
                                document.disk_version = Some(DiskVersion {
                                    text: document.saved_text.clone(),
                                    disk_hash: content_hash,
                                    device_revision: document.device_revision,
                                    undone: true,
                                });
                            }
                            document.durability_warning = match durability {
                                SaveDurability::Durable => None,
                                SaveDurability::Unconfirmed { error } => Some(format!(
                                    "The file was replaced on disk, but its durability could not be confirmed: {error}. Reload from disk or retry the save before leaving."
                                )),
                            };
                            saved = true;
                        }
                        Ok(SaveOutcome::Conflict { .. }) => {
                            document.conflict = true;
                            document.error = Some(
                                if self.host.is_local() {
                                    SAVE_CONFLICT
                                } else {
                                    DEVICE_SAVE_CONFLICT
                                }
                                .into(),
                            );
                            // Read the newer file, so the reader can compare
                            // it or keep their edits over it.
                            self.document_reload_pending =
                                self.document_watch.is_some() || !self.host.is_local();
                        }
                        Err(error) => {
                            let error = error.to_string();
                            document.error = Some(
                                document
                                    .durability_warning
                                    .as_ref()
                                    .map_or(error.clone(), |warning| format!("{error} {warning}")),
                            );
                        }
                    }
                }
                if self.save_error().is_some() {
                    self.set_surface_mode(SourceSurface::Editor, MarkdownMode::Edit);
                }
                if saved {
                    // Only here: not when the write was submitted, not on a
                    // conflict, and not on a failure — in none of those does
                    // the file on disk match this buffer.
                    self.push_lsp_save();
                    if self.mutation_refresh_pending || self.saves_elsewhere() {
                        // Status may have been read before this save reached
                        // disk. Supersede that read rather than let it erase the
                        // newly saved worktree change. A save through a
                        // symbolic link changed a different row from the
                        // selected one, and only Git knows which state that
                        // row is in now.
                        return self.refresh_after_mutation(identity.card);
                    }
                    let Some(selected) = self.selected.as_mut() else {
                        return Task::none();
                    };
                    selected.status = Some(status_with_unstaged_change(
                        selected.status.as_deref(),
                        selected.unstaged,
                    ));
                    selected.unstaged = true;
                    if !selected.has_basis(&self.diff_basis) && self.basis_resolution.is_none() {
                        self.diff_basis = DiffBasis::IndexToWorktree;
                    }
                    // A save changes the worktree, not its index baseline.
                    // Keep a live comparison and recompute from the buffer;
                    // a disk comparison is read again for whichever surface
                    // shows it, Edit's markers included.
                    if !self.editable_working_diff() {
                        self.diffs
                            .retain(|(basis, _)| *basis != DiffBasis::IndexToWorktree);
                    }
                    self.ensure_current_diff(identity.card)
                } else {
                    Task::none()
                }
            }
            RepositoryAction::Reload { card } => {
                if self.is_saving()
                    || matches!(
                        &self.document,
                        DocumentState::Loading {
                            predecessor: Some(_)
                        }
                    )
                {
                    return Task::none();
                }
                // The newer file is already read: taking it is an edit the
                // reader can undo to get their own text back.
                if !self.has_editor_recovery()
                    && let DocumentState::Editable(document) = &mut self.document
                    && let Some(DiskVersion {
                        text,
                        disk_hash,
                        device_revision,
                        ..
                    }) = document.disk_version.take()
                {
                    document.device_revision = device_revision;
                    document.settle_unconfirmed(device_revision);
                    let reload = self.reload_in_place(card, text, disk_hash);
                    // Find keeps the keyboard while it is open.
                    if self.search_mode {
                        return reload;
                    }
                    return Task::batch([reload, self.focus_editor(card)]);
                }
                let Some(path) = self.selected.as_ref().map(|file| file.path.clone()) else {
                    return Task::none();
                };
                self.open_file(card, path)
            }
            RepositoryAction::KeepBufferVersion { card } => {
                if self.is_saving() || self.has_editor_recovery() {
                    return Task::none();
                }
                let DocumentState::Editable(document) = &mut self.document else {
                    return Task::none();
                };
                if !document.keep_buffer() {
                    return Task::none();
                }
                self.disk_comparison = None;
                // Autosave, when on, writes the buffer from here; the shell
                // asks for it after every action.
                if self.search_mode {
                    return Task::none();
                }
                self.focus_editor(card)
            }
            RepositoryAction::CompareWithDisk { card } => {
                if self.current_disk_comparison().is_some() {
                    self.disk_comparison = None;
                    if self.search_mode {
                        return Task::none();
                    }
                    return self.focus_editor(card);
                }
                self.compare_with_disk(card)
            }
            RepositoryAction::DiskComparisonLoaded {
                identity,
                revision,
                disk_hash,
                result,
            } => {
                let row_height = self.diff_typography().line_height;
                let accepted = self.accepts_selected(&identity);
                let Some(comparison) = &mut self.disk_comparison else {
                    return Task::none();
                };
                if comparison.revision != revision || comparison.disk_hash != disk_hash || !accepted
                {
                    return Task::none();
                }
                comparison.state = DiffState::ready(match result {
                    Ok(Some(model)) => RenderedDiff::Text {
                        model: *model,
                        old_label: "On disk".into(),
                        new_label: "Your text".into(),
                    },
                    Ok(None) => return Task::none(),
                    Err(error) => RenderedDiff::Error(error),
                });
                if let DiffState::Ready(RenderedDiff::Text { model, .. }, layout) =
                    &mut comparison.state
                {
                    // The reader is deciding about every difference, so none
                    // is folded away.
                    layout.set_folding(model, false);
                    layout.set_row_height(row_height);
                }
                if comparison.viewport.offset > 0.0 || comparison.horizontal > 0.0 {
                    return iced::widget::scrollable::scroll_to(
                        comparison.scroll_id.clone(),
                        iced::widget::scrollable::AbsoluteOffset {
                            x: Some(comparison.horizontal),
                            y: Some(comparison.viewport.offset),
                        },
                    );
                }
                Task::none()
            }
            RepositoryAction::DiskComparisonViewport {
                offset,
                height,
                horizontal,
                ..
            } => {
                if let Some(comparison) = &mut self.disk_comparison {
                    comparison.viewport = ListViewport { offset, height };
                    comparison.horizontal = horizontal;
                    comparison.scroll_seen.set(None);
                }
                Task::none()
            }
            RepositoryAction::DiscardEdits { card } => {
                if !self.can_discard_edits() {
                    return Task::none();
                }
                let DocumentState::Editable(document) = &mut self.document else {
                    return Task::none();
                };
                // The file already holds a newer version than the one the
                // edits started from: discarding them means taking that, not
                // going back to text that is no longer on disk.
                if document.disk_version.is_some() {
                    return self.update_inner(RepositoryAction::Reload { card });
                }
                // `discard_edits` changes the buffer without going through
                // an editor action, so nothing else here would notice that
                // the server's copy just became wrong.
                let edits = document.discard_edits();
                self.push_lsp_edits(edits);
                // Find keeps the keyboard while it is open.
                if self.search_mode {
                    return self.markdown_task(card);
                }
                // The toolbar button took the keyboard; give it back so the
                // Ctrl+Z its tooltip promises reaches the buffer.
                Task::batch([self.markdown_task(card), self.focus_editor(card)])
            }
            RepositoryAction::Undo { card } => self.step_history(card, false),
            RepositoryAction::Redo { card } => self.step_history(card, true),
            RepositoryAction::BackToFiles { card } => {
                if self.descriptor.selected_file.is_some() || self.blocks_navigation() {
                    return Task::none();
                }
                self.retain_viewports();
                self.preview_scroll_seen.set(None);
                self.diff_scroll_seen.set(None);
                self.retain_current_file_history();
                self.push_lsp_close();
                self.selected = None;
                self.committed_selection = None;
                self.document = DocumentState::None;
                self.document_watch = None;
                self.document_reading = false;
                self.document_reload_pending = false;
                self.diffs.clear();
                self.basis_resolution = None;
                self.source_surface = SourceSurface::Editor;
                self.initial_load(card)
            }
            RepositoryAction::ApplySourceSurface { card, diff } => {
                let surface = if diff {
                    SourceSurface::Diff
                } else {
                    SourceSurface::Editor
                };
                if self.is_saving()
                    || self.selected.is_none()
                    || (surface == SourceSurface::Diff && !self.can_show_diff())
                {
                    return Task::none();
                }
                self.capture_native_viewport();
                if surface == SourceSurface::Editor {
                    self.align_editor_to_diff();
                } else {
                    self.align_diff_to_editor();
                }
                self.set_source_surface(surface);
                self.restore_native_viewport();
                Task::batch([
                    self.ensure_current_diff(card),
                    self.trigger_diff_surface_working_diff(card),
                    self.restore_visible_scroll(),
                ])
            }
            RepositoryAction::ApplyMarkdownMode { card, preview } => {
                if !self.can_apply_markdown_mode(preview) {
                    return Task::none();
                }
                self.capture_native_viewport();
                // Preview has its own retained viewport. Only an explicit
                // return to Edit follows the source line currently in Diff.
                if !preview {
                    self.align_editor_to_diff();
                }
                let next_mode = if preview {
                    MarkdownMode::Preview
                } else {
                    MarkdownMode::Edit
                };
                self.set_surface_mode(SourceSurface::Editor, next_mode);
                if preview && let DocumentState::Editable(document) = &mut self.document {
                    // The only reader of the parsed items is about to be
                    // mounted, so this is the deadline the debounce was
                    // deferring to — and the one tick a shell may have
                    // filtered away while a modal was open.
                    document.sync_markdown(self.syntax_theme);
                }
                if self.find_open {
                    if preview {
                        // Find stays open over the preview, on its matches,
                        // from where the restored viewport shows.
                        self.preview_find_reveal = preview_find::Reveal::FromView;
                    } else {
                        // Back in the buffer, Find picks up from the caret,
                        // also once a long file's search finishes.
                        self.select_find_from_caret();
                    }
                }
                self.restore_native_viewport();
                // The toolbar button that chose Preview keeps the keyboard
                // otherwise, and Page Down would scroll nothing.
                let focus = if preview {
                    self.focus_content(card)
                } else {
                    Task::none()
                };
                Task::batch([
                    self.ensure_current_diff(card),
                    self.restore_visible_scroll(),
                    self.diagram_task(card),
                    focus,
                ])
            }
            RepositoryAction::DiagramsRendered {
                identity,
                revision,
                tone_generation,
                result,
            } => {
                if !self.accepts_selected(&identity) {
                    return Task::none();
                }
                let DocumentState::Editable(document) = &mut self.document else {
                    return Task::none();
                };
                if document.diagram_pending != Some(revision)
                    || document.diagram_tone_generation != tone_generation
                {
                    return Task::none();
                }
                document.diagram_pending = None;
                document.diagram_cancel = None;
                if document.revision == revision {
                    document.diagrams.extend(result);
                    self.diagram_task(identity.card)
                } else {
                    // A superseded worker never bypasses the typing debounce.
                    self.markdown_task(identity.card)
                }
            }
            RepositoryAction::MarkdownDue { card, ticket } => self.finish_markdown(card, ticket),
            RepositoryAction::ChooseLanguage { card, language } => {
                let DocumentState::Editable(document) = &mut self.document else {
                    return Task::none();
                };
                if !document.choose_language(language) {
                    return Task::none();
                }
                let key = self.descriptor.worktree.join(&document.source);
                match language {
                    Some(language) => {
                        self.language_choices.insert(key, language);
                    }
                    None => {
                        self.language_choices.remove(&key);
                    }
                }
                if self.markdown_mode != MarkdownMode::Preview {
                    return Task::none();
                }
                document.sync_markdown(self.syntax_theme);
                self.diagram_task(card)
            }
            RepositoryAction::ApplyDiffMode { split, .. } => {
                if !self.can_change_diff_layout() {
                    return Task::none();
                }
                let mode = if split {
                    DiffMode::Split
                } else {
                    DiffMode::Inline
                };
                if mode == self.diff_mode {
                    return Task::none();
                }
                self.capture_native_viewport();
                self.capture_diff_viewport();
                let mut previous = self.current_diff_viewport();
                // On the first visit to the other layout, keep the same line
                // on screen: the layouts number their rows differently.
                // Subsequent visits restore that layout independently.
                if let Some(model) = self.diff_model()
                    && let Some(diff_layout::Anchor::Row { row, fraction }) = previous.row
                {
                    previous.row = Some(diff_layout::Anchor::Row {
                        row: corresponding_row((model, self.diff_mode), row, (model, mode)),
                        fraction,
                    });
                }
                self.diff_mode = mode;
                let anchor = self.viewports.diff[self.diff_mode_index()].unwrap_or(previous);
                self.apply_diff_viewport(anchor);
                self.restore_native_viewport();
                self.diff_change = self.diff_change.min(self.change_count().saturating_sub(1));
                self.restore_visible_scroll()
            }
            RepositoryAction::OpenWorkingDiff { card, file, basis } => {
                if self.blocks_navigation()
                    || file.directory
                    || self.directory_only
                    || !matches!(basis, DiffBasis::HeadToIndex | DiffBasis::IndexToWorktree)
                    || RepoPath::parse(&file.path).is_err()
                {
                    return Task::none();
                }
                let task = self.open_file_entry(card, file);
                self.set_source_surface(SourceSurface::Diff);
                self.diff_basis = basis;
                Task::batch([
                    task,
                    self.ensure_current_diff(card),
                    self.trigger_diff_surface_working_diff(card),
                ])
            }
            RepositoryAction::OpenCommittedFile {
                card,
                path,
                old_path,
                basis,
            } => self.open_committed_file(card, path, old_path, basis),
            RepositoryAction::SelectBranchBase { card, base_ref } => {
                let offered = matches!(&self.basis_resolution,
                    Some(BasisResolution::NeedsBase(candidates)) if candidates.contains(&base_ref));
                if !offered || self.is_saving() {
                    return Task::none();
                }
                let Some(selected) = &self.selected else {
                    return Task::none();
                };
                let identity = self.current_identity(card, selected.path.clone());
                self.basis_resolution = Some(BasisResolution::Resolving(CommittedChoice::Branch));
                let host = self.host.clone();
                cosmic::task::future(async move {
                    let worktree = identity.worktree.clone();
                    let result = tokio::task::spawn_blocking(move || {
                        host.resolved_branch_basis(&worktree, base_ref)
                    })
                    .await
                    .map_err(|error| format!("basis worker failed: {error}"))
                    .and_then(|result| result);
                    RepositoryAction::DiffBasisResolved {
                        identity,
                        choice: CommittedChoice::Branch,
                        result,
                    }
                })
            }
            RepositoryAction::SelectCommittedBasis { card, choice } => {
                if !self.can_select_committed_basis(choice) {
                    return Task::none();
                }
                let Some(selected) = self.selected.as_ref() else {
                    return Task::none();
                };
                let identity = self.current_identity(card, selected.path.clone());
                if self.is_saving() {
                    return Task::none();
                }
                self.capture_native_viewport();
                self.set_source_surface(SourceSurface::Diff);
                self.basis_resolution = Some(BasisResolution::Resolving(choice));
                self.diffs
                    .retain(|(_, state)| !matches!(state, DiffState::Loading { .. }));
                basis_task(self.host.clone(), identity, choice)
            }
            RepositoryAction::DiffBasisResolved {
                identity,
                choice,
                result,
            } => {
                // A resolution nobody is waiting for must not install a basis:
                // the selection, or the choice, has moved on since it started.
                if !self.accepts_selected(&identity)
                    || self.basis_resolution != Some(BasisResolution::Resolving(choice))
                {
                    return Task::none();
                }
                match result {
                    Ok(ResolvedBasis::Ready(basis)) => {
                        self.basis_resolution = None;
                        return cosmic::task::message(RepositoryAction::ApplyDiffBasis {
                            card: identity.card,
                            basis,
                        });
                    }
                    Ok(ResolvedBasis::NeedsBase { candidates }) => {
                        self.basis_resolution = Some(BasisResolution::NeedsBase(candidates));
                    }
                    Ok(ResolvedBasis::NoCommit) => {
                        self.basis_resolution = Some(BasisResolution::NoCommits);
                    }
                    Err(error) => {
                        self.basis_resolution = Some(BasisResolution::Unavailable(error));
                    }
                }
                Task::none()
            }
            RepositoryAction::DiffBasisRefreshed {
                identity,
                previous,
                result,
            } => {
                // A comparison that cannot be named for this `HEAD` is
                // remembered, so the next read does not ask again until
                // `HEAD` moves; one waiting only on the reader, who moved on
                // or started a save meanwhile, is forgotten so the next read
                // tries again.
                let unnamed = match &result {
                    Ok(ResolvedBasis::Ready(basis)) => !matches!(
                        self.diff_basis_refusal(basis),
                        None | Some(DiffBasisRefusal::Saving)
                    ),
                    _ => true,
                };
                if self
                    .head_refresh
                    .as_ref()
                    .is_some_and(|attempt| attempt.basis == previous)
                {
                    if unnamed {
                        if let Some(attempt) = &mut self.head_refresh {
                            attempt.running = false;
                        }
                    } else {
                        self.head_refresh = None;
                    }
                }
                // Only a comparison still on its old `HEAD`, with no choice
                // in progress, is replaced; anything else has moved on.
                if !self.accepts_selected(&identity)
                    || self.diff_basis != previous
                    || self.basis_resolution.is_some()
                {
                    return Task::none();
                }
                let Ok(ResolvedBasis::Ready(basis)) = result else {
                    // The old comparison stays readable; choosing again
                    // reports what went wrong.
                    return Task::none();
                };
                if basis == previous || !self.can_select_diff_basis(&basis) {
                    return Task::none();
                }
                self.capture_native_viewport();
                // The comparison it replaces names commits that no longer
                // describe the branch.
                self.diffs.retain(|(candidate, _)| *candidate != previous);
                self.diff_basis = basis;
                let load = self.ensure_current_diff(identity.card);
                self.restore_native_viewport();
                load
            }
            RepositoryAction::ApplyDiffBasis { card, basis } => {
                if !self.can_select_diff_basis(&basis) {
                    return Task::none();
                }
                self.capture_native_viewport();
                self.basis_resolution = None;
                self.set_source_surface(SourceSurface::Diff);
                self.diff_basis = basis;
                self.reset_diff_viewports();
                let load = self.ensure_current_diff(card);
                let working = self.trigger_diff_surface_working_diff(card);
                self.restore_native_viewport();
                Task::batch([load, working, self.restore_visible_scroll()])
            }
            RepositoryAction::RetryDiff { card } => {
                if !self.can_retry_diff() {
                    return Task::none();
                }
                if self.editable_working_diff() && self.working_diff.error.is_some() {
                    self.working_diff.applied = None;
                    self.working_diff.gutter_applied = None;
                    self.working_diff.error = None;
                    return self.working_diff_task(card);
                }
                let Some(selected) = self.selected.as_ref() else {
                    return Task::none();
                };
                let Some(subject) = self.subject_file() else {
                    return Task::none();
                };
                if !self.file_has_basis(&subject, &self.diff_basis) {
                    return Task::none();
                }
                let previous_path = self.comparison_old_path();
                let identity = self.current_identity(card, selected.path.clone());
                let basis = self.diff_basis.clone();
                self.request_diff(identity, basis, previous_path)
            }
            RepositoryAction::Review { .. } => Task::none(),
            RepositoryAction::ReviewLine {
                identity,
                basis,
                action,
                extend,
            } => {
                let mut action = *action;
                if !self.accepts_selected(&identity) || self.diff_basis != basis {
                    return Task::none();
                }
                if let Some(anchor) = review_begin_anchor(&mut action) {
                    if extend
                        && let Some((previous_identity, previous_basis, previous)) =
                            &self.review_line_anchor
                        && previous_identity == &identity
                        && previous_basis == &basis
                        && previous.path == anchor.path
                        && previous.side == anchor.side
                    {
                        let origin = previous.start_line;
                        anchor.start_line = origin.min(anchor.line);
                        anchor.line = origin.max(anchor.line);
                    } else {
                        self.review_line_anchor = Some((identity.clone(), basis, anchor.clone()));
                    }
                }
                Task::done(RepositoryAction::Review {
                    card: identity.card,
                    action,
                })
            }
            RepositoryAction::DiffAnnotations {
                identity,
                basis,
                mode,
                layout_revision,
                leading,
                rows,
                ..
            } => {
                if !self.accepts_selected(&identity)
                    || self.diff_basis != basis
                    || self.diff_mode != mode
                    || self.diff_layout_revision != layout_revision
                {
                    return Task::none();
                }
                self.set_diff_annotation_heights(mode, leading, &rows)
            }
            RepositoryAction::DiffViewport {
                offset,
                height,
                horizontal,
                user_initiated,
                ..
            } => {
                if user_initiated {
                    self.pending_diff_anchor = None;
                    self.pending_diff_source = None;
                }
                self.diff_viewport = ListViewport { offset, height };
                self.diff_horizontal = horizontal;
                self.diff_scroll_seen.set(None);
                if user_initiated
                    && let (Some(model), Some(layout)) = (self.diff_model(), self.diff_layout())
                {
                    let rows = layout.rows(self.diff_mode);
                    self.diff_change = model
                        .change_starts(self.diff_mode)
                        .partition_point(|row| {
                            rows.offset(layout.folded(self.diff_mode).display(*row)) <= offset + 0.5
                        })
                        .saturating_sub(1);
                }
                Task::none()
            }
            RepositoryAction::PreviousChange { .. } => {
                self.pending_diff_source = None;
                if !self.can_navigate_diff() {
                    return Task::none();
                }
                if !self.navigate_change(false) {
                    return Task::none();
                }
                self.realize_current_change();
                self.scroll_to_change()
            }
            RepositoryAction::NextChange { .. } => {
                self.pending_diff_source = None;
                if !self.can_navigate_diff() {
                    return Task::none();
                }
                if !self.navigate_change(true) {
                    return Task::none();
                }
                self.realize_current_change();
                self.scroll_to_change()
            }
            RepositoryAction::RevealDiffTop { card } => {
                if self.is_saving() || self.selected.is_none() || !self.can_show_diff() {
                    return Task::none();
                }
                // File discussions exist only above a diff, so a reader in
                // the source view is taken to it.
                let surface = if self.source_surface == SourceSurface::Diff {
                    Task::none()
                } else {
                    self.capture_native_viewport();
                    self.set_source_surface(SourceSurface::Diff);
                    self.restore_native_viewport();
                    Task::batch([
                        self.ensure_current_diff(card),
                        self.trigger_diff_surface_working_diff(card),
                    ])
                };
                // The block being revealed is usually not measured yet. An
                // anchor at the top of the leading block holds the viewport
                // there when its height arrives, rather than preserving the
                // first code row and scrolling the new block out of view.
                self.apply_diff_viewport(DiffViewportAnchor {
                    offset: 0.0,
                    row: Some(diff_layout::Anchor::Leading(0.0)),
                    first_change: false,
                    horizontal: self.live_diff_horizontal(),
                    change: self.diff_change,
                });
                self.capture_diff_viewport();
                Task::batch([surface, self.restore_visible_scroll()])
            }
            RepositoryAction::ExpandDiffFold {
                identity,
                basis,
                mode,
                fold,
                run,
                expansion,
            } => {
                if !self.accepts_selected(&identity)
                    || self.diff_basis != basis
                    || !self.can_change_diff_layout()
                    || self
                        .diff_model()
                        .is_none_or(|model| model.unchanged_runs(mode).get(fold) != Some(&run))
                {
                    return Task::none();
                }
                self.expand_diff_fold(fold, expansion)
            }
            RepositoryAction::CopyDiagnostic { diagnostic, .. } => {
                iced::clipboard::write(diagnostic.copy_text())
            }
            RepositoryAction::MarkdownLink { .. } | RepositoryAction::OpenExternal { .. } => {
                Task::none()
            }
            RepositoryAction::WorkingDiffDue { card, ticket } => {
                self.start_working_diff(card, ticket)
            }
            RepositoryAction::WorkingDiffLoaded {
                identity,
                revision,
                ticket,
                before,
                result,
            } => self.finish_working_diff(identity, revision, ticket, before, result),
            RepositoryAction::OpenFind { card } => self.open_find(card),
            RepositoryAction::OpenReplace { card } => self.open_replace(card),
            RepositoryAction::CloseFind { card } => self.close_find(card),
            RepositoryAction::FindQueryChanged { query, .. } => {
                self.last_editor_input = EditorInput::Find;
                self.find_query = query;
                self.find_origin = None;
                // A new query knows nothing of where the last one had got
                // to, so it starts at its own first occurrence.
                self.find_index = 0;
                // The preview is searched after the update; selecting in the
                // hidden buffer would move a caret the reader cannot see.
                if !self.preview_surface_visible() {
                    self.select_find_match(0);
                }
                Task::none()
            }
            RepositoryAction::FindOptionsChanged {
                option, enabled, ..
            } => {
                match option {
                    crate::ui_controls::FindOption::CaseSensitive => {
                        self.find_options.case_sensitive = enabled
                    }
                    crate::ui_controls::FindOption::Regex => self.find_options.regex = enabled,
                    crate::ui_controls::FindOption::WholeWord => {
                        self.find_options.whole_word = enabled
                    }
                }
                if !self.preview_surface_visible() {
                    self.select_find_match(0);
                }
                Task::none()
            }
            // Replace and the selection scope belong to the buffer, and the
            // preview hides both.
            RepositoryAction::ToggleReplace { .. }
            | RepositoryAction::FindSelectionChanged { .. }
                if self.preview_surface_visible() =>
            {
                Task::none()
            }
            RepositoryAction::FindSelectionChanged { enabled, .. } => {
                self.find_selection = enabled
                    .then(|| {
                        self.find_selection_candidate
                            .or_else(|| self.current_selection_scope())
                    })
                    .flatten();
                self.find_selection_revision = self.find_selection.and(match &self.document {
                    DocumentState::Editable(document) => Some(document.revision),
                    _ => None,
                });
                // Recapturing the same coordinates after a change must also
                // replace a cached stale-scope refusal for this revision.
                self.find_cache = None;
                self.select_find_match(0);
                Task::none()
            }
            RepositoryAction::PreserveCaseChanged { enabled, .. } => {
                self.replace_preserve_case = enabled;
                Task::none()
            }
            RepositoryAction::FindNext { .. } => {
                self.step_find(true);
                Task::none()
            }
            RepositoryAction::FindPrevious { .. } => {
                self.step_find(false);
                Task::none()
            }
            RepositoryAction::FindInputFocus { focused, .. } => {
                self.find_input_focused = focused;
                if focused {
                    self.last_editor_input = EditorInput::Find;
                }
                Task::none()
            }
            RepositoryAction::ReplaceInputFocus { .. } => {
                self.last_editor_input = EditorInput::Replace;
                Task::none()
            }
            RepositoryAction::PreviewFindAnchored {
                revision,
                occurrence,
                ..
            } => {
                // Landing on a match already in view scrolls nothing; one
                // further down, or the first after wrapping, comes into view.
                if self.find_open
                    && self.preview_surface_visible()
                    && let Some(occurrence) = occurrence
                    && self.preview_find.select(revision, occurrence)
                {
                    self.preview_find_reveal = preview_find::Reveal::Current;
                }
                Task::none()
            }
            RepositoryAction::FindLoaded { ticket, result, .. } => {
                self.finish_find(ticket, result);
                Task::none()
            }
            RepositoryAction::ReplaceQueryChanged { query, .. } => {
                self.last_editor_input = EditorInput::Replace;
                self.replace_query = query;
                Task::none()
            }
            RepositoryAction::ToggleReplace { .. } => {
                self.replace_open = !self.replace_open;
                Task::none()
            }
            // The preview has no source text to replace in.
            RepositoryAction::ReplaceMatch { .. } if self.preview_surface_visible() => Task::none(),
            RepositoryAction::ReplaceMatch { card, all } => {
                self.replace_find_matches(card, all, None)
            }
            RepositoryAction::FindReplacementLoaded {
                card,
                ticket,
                result,
            } => self.finish_find_replacement(card, ticket, result),
            RepositoryAction::ToggleToolbarOverflow { .. } => {
                self.toolbar_overflow_open = !self.toolbar_overflow_open;
                Task::none()
            }
            RepositoryAction::CloseToolbarOverflow { .. } => {
                self.toolbar_overflow_open = false;
                Task::none()
            }
            RepositoryAction::DismissToolbarOverflow { opener, .. } => {
                if !std::mem::take(&mut self.toolbar_overflow_open) {
                    return Task::none();
                }
                crate::ui_controls::return_focus(opener)
            }
            RepositoryAction::ZoomFont { .. } => Task::none(),
        }
    }

    /// The state of one comparison, or `None` when it has never been asked for.
    pub(super) fn diff_state(&self, basis: &DiffBasis) -> Option<&DiffState> {
        self.diffs
            .iter()
            .find(|(candidate, _)| candidate == basis)
            .map(|(_, state)| state)
    }

    pub(super) fn set_diff_state(&mut self, basis: DiffBasis, mut state: DiffState) {
        if let DiffState::Ready(_, layout) = &mut state {
            layout.set_row_height(self.diff_typography().line_height);
        }
        self.diff_layout_revision = self.diff_layout_revision.wrapping_add(1);
        let restores_current = basis == self.diff_basis && matches!(&state, DiffState::Ready(_, _));
        // The rows on screen before a rebuild, which a rebuild must not move:
        // display rows and pixel offsets both change meaning with the model.
        // They may be a stale comparison kept on screen while this one loaded.
        let mut rebuilt = None;
        if restores_current
            && let Some(DiffState::Ready(
                RenderedDiff::Text {
                    model: previous, ..
                },
                previous_layout,
            )) = self.displayed_diff_state()
            && let DiffState::Ready(RenderedDiff::Text { model, .. }, layout) = &mut state
        {
            // What the reader unfolded survives whatever the viewport awaits.
            layout.carry_reveals(model, (previous, previous_layout));
            // A pending anchor is logical and is applied below as it stands.
            if self.pending_diff_anchor.is_none() {
                let mut anchor = self.current_diff_viewport();
                if let Some(diff_layout::Anchor::Row { row, fraction }) = anchor.row {
                    anchor.row = Some(diff_layout::Anchor::Row {
                        row: corresponding_row(
                            (previous, self.diff_mode),
                            row,
                            (model, self.diff_mode),
                        ),
                        fraction,
                    });
                }
                rebuilt = Some(anchor);
            }
        }
        if let DiffState::Ready(RenderedDiff::Text { model, .. }, layout) = &mut state {
            layout.set_folding(model, self.diff_hide_unchanged);
        }
        if restores_current {
            self.stale_diff = None;
        }
        match self
            .diffs
            .iter_mut()
            .find(|(candidate, _)| *candidate == basis)
        {
            Some(entry) => entry.1 = state,
            None => {
                self.diffs.push((basis, state));
                self.prune_committed_diffs();
            }
        }
        if let Some(mut anchor) = rebuilt {
            anchor.change = anchor.change.min(self.change_count().saturating_sub(1));
            self.apply_diff_viewport(anchor);
        } else if restores_current && let Some(mut anchor) = self.pending_diff_anchor {
            anchor.change = anchor.change.min(self.change_count().saturating_sub(1));
            self.apply_diff_viewport(anchor);
            // Leading threads may not be measured yet; retain their logical
            // anchor until the first annotation projection or actual scroll.
            // A first visit resolves itself, and is only held while it sits
            // at the top, above which file-level threads may still appear.
            if !anchor.first_change {
                self.pending_diff_anchor = Some(anchor);
            }
        }
        if restores_current && self.source_surface == SourceSurface::Diff {
            self.settle_pending_diff_source();
        }
    }

    /// Drops the committed comparisons added longest ago, beyond the cap.
    ///
    /// Never the one on screen, and never a working basis. Dropping a loading
    /// slot cancels its worker; the completion fence also prevents an already
    /// queued answer from recreating that abandoned slot.
    pub(super) fn prune_committed_diffs(&mut self) {
        let committed = is_committed_choice;
        let mut excess = self
            .diffs
            .iter()
            .filter(|(basis, _)| committed(basis))
            .count()
            .saturating_sub(MAX_RETAINED_COMMITTED_DIFFS);
        if excess == 0 {
            return;
        }
        let current = self.diff_basis.clone();
        // `retain` visits in insertion order, so the oldest go first.
        self.diffs.retain(|(basis, _)| {
            if excess == 0 || *basis == current || !committed(basis) {
                return true;
            }
            excess -= 1;
            false
        });
    }

    /// Names the chosen Branch or Last commit comparison again after `HEAD`
    /// moved, off the update thread. Both were resolved against the old
    /// `HEAD` and would otherwise keep showing it: a commit made since would
    /// be missing from the branch, and Last commit would name the one
    /// before. A commit opened from History, or a pull request, names its
    /// own commits and stays as it is.
    ///
    /// Each comparison names the commit it was taken at, so this compares
    /// that with the `HEAD` the installed list last read rather than
    /// remembering moves: one skipped while a save or a choice was in
    /// progress is caught on the next read.
    pub(super) fn refresh_head_basis(&mut self, card: CardId) -> Task<RepositoryAction> {
        let previous = self.diff_basis.clone();
        let Some(Some(head)) = self.list_head.clone() else {
            return Task::none();
        };
        let named = match &previous {
            DiffBasis::MergeBaseToHead { head, .. }
            | DiffBasis::CommitToParent { oid: head, .. } => head.as_str(),
            _ => return Task::none(),
        };
        let opened_directly = self
            .committed_selection
            .as_ref()
            .is_some_and(|(basis, _)| *basis == previous);
        if named == head
            || opened_directly
            || self.basis_resolution.is_some()
            || self.is_saving()
            || self.head_refresh.as_ref().is_some_and(|attempt| {
                attempt.head == head && (attempt.running || attempt.basis == previous)
            })
        {
            return Task::none();
        }
        let Some(selected) = self.selected.as_ref() else {
            return Task::none();
        };
        let identity = self.current_identity(card, selected.path.clone());
        // Running, or failed for this `HEAD` and this comparison: either
        // way not asked again until one of them changes.
        self.head_refresh = Some(HeadRefresh {
            head,
            basis: previous.clone(),
            running: true,
        });
        let worktree = identity.worktree.clone();
        let host = self.host.clone();
        let resolve: Box<dyn FnOnce() -> Result<ResolvedBasis, String> + Send> = match &previous {
            // The base the reader chose, or the default one, stays the base.
            DiffBasis::MergeBaseToHead { base_ref, .. } => {
                let base_ref = base_ref.clone();
                Box::new(move || host.resolved_branch_basis(&worktree, base_ref))
            }
            DiffBasis::CommitToParent { .. } => {
                Box::new(move || host.resolve_basis(&worktree, CommittedChoice::LastCommit))
            }
            _ => return Task::none(),
        };
        cosmic::task::future(async move {
            let result = tokio::task::spawn_blocking(resolve)
                .await
                .unwrap_or_else(|error| Err(format!("basis worker failed: {error}")));
            RepositoryAction::DiffBasisRefreshed {
                identity,
                previous,
                result,
            }
        })
    }

    /// Whether the selected comparison is wanted now. Diff renders whichever
    /// comparison is selected. Edit marks an editable buffer's uncommitted
    /// lines against the working-tree comparison, however the pane appeared:
    /// from source control, the file tree, a link or a restored workspace.
    /// Markdown's Preview counts as Edit, so the comparison keeps loading and
    /// is there when the reader switches back.
    pub(super) fn wants_current_diff(&self) -> bool {
        match self.source_surface {
            SourceSurface::Diff => self.basis_resolution.is_none(),
            SourceSurface::Editor => self.editable_working_tree(),
        }
    }

    /// Only a comparison read on screen earns a worker. Completed comparisons
    /// remain cached, but navigating away cancels unfinished work rather than
    /// merely discarding its expensive result later.
    pub(super) fn ensure_current_diff(&mut self, card: CardId) -> Task<RepositoryAction> {
        let wanted = self.wants_current_diff();
        self.diffs.retain(|(basis, state)| {
            !matches!(state, DiffState::Loading { .. }) || (wanted && *basis == self.diff_basis)
        });
        if !wanted || self.diff_state(&self.diff_basis).is_some() {
            return Task::none();
        }
        // A comparison retained for a presentation change is rebuilt from
        // the live buffer. Git compares the file on disk instead, so its rows
        // could replace the retained ones before the buffer's arrive. A buffer
        // the live comparison could not cover still asks Git.
        if self
            .retained_diff()
            .is_some_and(|retained| retained.restyle)
            && self.wanted_working_diff().is_some()
            && self.working_diff.error.is_none()
        {
            return Task::none();
        }
        let Some(selected) = self.selected.as_ref() else {
            return Task::none();
        };
        let Some(subject) = self.subject_file() else {
            return Task::none();
        };
        if !self.file_has_basis(&subject, &self.diff_basis) {
            return Task::none();
        }
        let old_path = self.comparison_old_path();
        // The result is matched to the row. Git reads the file the buffer is.
        let identity = self.current_identity(card, selected.path.clone());
        self.request_diff(identity, self.diff_basis.clone(), old_path)
    }

    pub(super) fn request_diff(
        &mut self,
        identity: AsyncIdentity,
        basis: DiffBasis,
        old_path: Option<PathBuf>,
    ) -> Task<RepositoryAction> {
        if self.mutation_refresh_pending && !basis.is_immutable() {
            return Task::none();
        }
        self.next_diff_request = self.next_diff_request.wrapping_add(1).max(1);
        let request = self.next_diff_request;
        let cancellation = CancellationToken::new();
        let pathspec = self
            .diff_pathspec()
            .unwrap_or_else(|| identity.path.clone());
        self.set_diff_state(
            basis.clone(),
            DiffState::Loading {
                request,
                cancellation: cancellation.clone(),
            },
        );
        diff_task(
            self.host.clone(),
            self.git.clone(),
            identity,
            basis,
            request,
            old_path,
            pathspec,
            self.syntax_theme,
            self.editor_font,
            cancellation,
        )
    }

    /// The rename or copy source the old side of the visible comparison reads.
    pub fn comparison_old_path(&self) -> Option<PathBuf> {
        if let Some((basis, old_path)) = &self.committed_selection
            && *basis == self.diff_basis
        {
            return old_path.clone();
        }
        self.subject_file()?.previous_path(&self.diff_basis)
    }

    pub(super) fn open_committed_file(
        &mut self,
        card: CardId,
        path: RepoPath,
        old_path: Option<RepoPath>,
        basis: DiffBasis,
    ) -> Task<RepositoryAction> {
        if self.blocks_navigation() || self.directory_only || !basis.is_immutable() {
            return Task::none();
        }
        let path = path.as_path().to_path_buf();
        let old_path = old_path.map(|path| path.as_path().to_path_buf());
        let retained = self
            .retained_viewports
            .iter()
            .position(|(candidate, _)| *candidate == path)
            .and_then(|index| self.retained_viewports.remove(index))
            .map(|(_, anchors)| anchors);
        self.retain_viewports();
        self.retain_current_file_history();
        self.push_lsp_close();
        self.viewports = retained.unwrap_or_default();
        self.preview_scroll_seen.set(None);
        self.selected = Some(RepositoryFile {
            path: path.clone(),
            ..RepositoryFile::default()
        });
        self.document = DocumentState::None;
        self.document_watch = None;
        self.document_reading = false;
        self.document_reload_pending = false;
        self.diffs.clear();
        self.basis_resolution = None;
        self.source_surface = SourceSurface::Diff;
        self.diff_basis = basis.clone();
        self.committed_selection = Some((basis.clone(), old_path.clone()));
        self.apply_diff_viewport(
            self.viewports.diff[self.diff_mode_index()].unwrap_or(DiffViewportAnchor::FIRST_CHANGE),
        );
        let identity = self.next_identity(card, path);
        self.request_diff(identity, basis, old_path)
    }

    pub(super) fn open_file(&mut self, card: CardId, path: PathBuf) -> Task<RepositoryAction> {
        let file = match self.file(&path).cloned() {
            Some(file) => file,
            None if (self.standalone
                || self.directory_only
                || self.descriptor.selected_file.is_some())
                && crate::repository::RepoPath::parse(&path).is_ok() =>
            {
                RepositoryFile {
                    path: path.clone(),
                    staged_old_path: None,
                    unstaged_old_path: None,
                    staged: false,
                    unstaged: false,
                    status: None,
                    directory: false,
                    index_oid: None,
                }
            }
            None => return Task::none(),
        };
        self.open_file_entry(card, file)
    }

    pub(super) fn retain_current_file_history(&mut self) {
        // A clean buffer left while a Reload reads it is still the buffer
        // its first read attested.
        let (document, attested) = match &mut self.document {
            DocumentState::Editable(document) => (document, self.original_read_attested),
            DocumentState::Loading {
                predecessor: Some(document),
            } => (document, self.kept_read_attested),
            _ => return,
        };
        if !attested
            || document.dirty
            || document.conflict
            || document.active_save.is_some()
            || !document.device_unconfirmed.is_empty()
            || document.error.is_some()
            || document.durability_warning().is_some()
            || document
                .local_history_revision
                .or(document.device_revision)
                .is_none()
            || (!document.history.can_undo() && !document.history.can_redo())
        {
            return;
        }
        self.file_histories.insert(
            document.path.clone(),
            document.disk_revision(),
            FileHistory {
                history: std::mem::take(&mut document.history),
                reload_undo: document.reload_undo,
                line_layout: document.history_line_layout(),
            },
        );
    }

    pub(super) fn open_file_entry(
        &mut self,
        card: CardId,
        file: RepositoryFile,
    ) -> Task<RepositoryAction> {
        if let Err(error) = self.protect_editor_worktree(&self.descriptor.worktree.clone()) {
            self.fail_file_open(card, file.path, &error);
            return Task::none();
        }
        let path = file.path.clone();
        let reopening = self.selected.as_ref().is_some_and(|file| file.path == path);
        // Reading the open file again keeps the reader's place in it, the
        // way a change on disk does.
        let place = reopening
            .then(|| self.navigation())
            .flatten()
            .and_then(|navigation| navigation.editor)
            .map(|editor| (path.clone(), editor));
        self.pending_fragment = None;
        self.pending_editor_navigation = place;
        self.pending_line = None;
        self.pending_editor_focus = None;
        if self.descriptor.selected_file.is_some() {
            self.descriptor.selected_file = Some(file.path.clone());
        }
        // Take the destination before retaining the departing file, which may
        // evict the oldest anchor when the cache is full.
        let retained = self
            .retained_viewports
            .iter()
            .position(|(retained, _)| *retained == path)
            .and_then(|index| self.retained_viewports.remove(index))
            .map(|(_, anchors)| anchors);
        self.retain_viewports();
        if !reopening {
            self.viewports = retained.unwrap_or_default();
            self.file_histories.touch(&path);
            self.retain_current_file_history();
        }
        self.preview_scroll_seen.set(None);
        // Every Reload of an open buffer keeps it on screen while the file
        // is read, and takes the read as an edit of it, so the caret,
        // selection, view and history stay with their text. Only one that
        // holds edits also survives a read that cannot replace it.
        let retain_buffer = reopening
            && matches!(
                &self.document,
                DocumentState::Editable(_)
                    | DocumentState::Loading {
                        predecessor: Some(_)
                    }
            );
        if retain_buffer {
            // The kept buffer already shows the reader's place.
            self.pending_editor_navigation = None;
        }
        self.kept_read_attested = match &self.document {
            DocumentState::Editable(_) => retain_buffer && self.original_read_attested,
            // Read again while being read: the first read's attestation.
            _ => retain_buffer && self.kept_read_attested,
        };
        // A retained Reload proposes replacement; its Find state still belongs
        // to the predecessor if the disk read fails. Close only the protocol.
        if retain_buffer {
            self.push_lsp_close_notification();
        } else {
            self.push_lsp_close();
        }
        self.committed_selection = None;
        self.selected = Some(file.clone());
        self.original_read_attested = false;
        self.reload_input = retain_buffer.then_some(self.last_editor_input);
        let predecessor = match std::mem::replace(&mut self.document, DocumentState::None) {
            DocumentState::Loading {
                predecessor: Some(document),
            } if retain_buffer => Some(document),
            DocumentState::Editable(mut document) if retain_buffer => {
                // Its old-generation callback can never be admitted after
                // Reload. Retain finished previews, not a permanently busy slot.
                if let Some(cancel) = document.diagram_cancel.take() {
                    cancel.0.cancel();
                }
                document.diagram_pending = None;
                Some(document)
            }
            _ => None,
        };
        let retained_source = predecessor.as_ref().map(|document| document.source.clone());
        let kept = predecessor.is_some();
        // A kept buffer keeps the comparison it shows until Git answers again.
        if kept {
            self.retain_displayed_diff();
        }
        self.reading_shown = false;
        self.document = DocumentState::Loading { predecessor };
        self.disk_comparison = None;
        self.diffs.clear();
        self.expect_git_comparison();
        self.basis_resolution = None;
        self.apply_diff_viewport(
            self.viewports.diff[self.diff_mode_index()].unwrap_or(DiffViewportAnchor::FIRST_CHANGE),
        );
        self.diff_basis = if file.unstaged {
            DiffBasis::IndexToWorktree
        } else {
            DiffBasis::HeadToIndex
        };
        self.source_surface = SourceSurface::Editor;
        // A Reload keeps the reader in the mode they read the file in.
        if !retain_buffer {
            self.markdown_mode = MarkdownMode::Edit;
        }
        self.document_tone = pdf_tone(&cosmic::theme::active());
        let identity = self.next_identity(card, path);
        // A watch is on this computer's files; a device's are not here.
        let watch = self.host.is_local().then(DocumentWatch::new);
        self.document_watch = watch.clone();
        self.document_reading = true;
        self.document_reload_pending = false;
        let reading_due = if kept {
            let identity = identity.clone();
            cosmic::task::future(async move {
                tokio::time::sleep(READING_LABEL_DELAY).await;
                RepositoryAction::ReadingDue { identity }
            })
        } else {
            Task::none()
        };
        let read = file_task(
            self.host.clone(),
            identity,
            self.document_tone,
            self.original_editor_root.clone(),
            retained_source,
            watch,
            false,
        );
        Task::batch([read, reading_due])
    }

    /// A refused explicit read is a failure of that file, even when acquiring
    /// its directory lease failed before the read could start. Replace the
    /// departing pixels and fence their callbacks without releasing its lease.
    pub(super) fn fail_file_open(&mut self, card: CardId, path: PathBuf, error: &std::io::Error) {
        let absolute = self.descriptor.worktree.join(&path);
        let message = local_file_error_detail(&absolute, error);
        self.files = FileListState::Failed(message.clone());
        // A refresh must never abandon a dirty buffer, recovery, or an
        // outstanding save merely because its directory became unavailable.
        if self.blocks_navigation() {
            return;
        }
        // A refused destination owns no document watch. A queued event from
        // the departed buffer must not reopen it without the protection that
        // just failed (nor reuse its cleared original-root attestation).
        self.document_watch = None;
        self.document_reading = false;
        self.document_reload_pending = false;
        self.push_lsp_close();
        self.pending_fragment = None;
        self.pending_editor_navigation = None;
        self.pending_line = None;
        self.pending_editor_focus = None;
        self.restored_navigation = None;
        self.committed_selection = None;
        self.original_editor_root = None;
        self.original_read_attested = false;
        self.file_histories.clear();
        self.selected = Some(RepositoryFile {
            path: path.clone(),
            ..RepositoryFile::default()
        });
        if self.descriptor.selected_file.is_some() {
            self.descriptor.selected_file = Some(path.clone());
        }
        self.document = DocumentState::Failed {
            path: absolute,
            message,
        };
        self.diffs.clear();
        self.stale_diff = None;
        self.basis_resolution = None;
        self.source_surface = SourceSurface::Editor;
        self.markdown_mode = MarkdownMode::Edit;
        self.preview_scroll_seen.set(None);
        self.diff_scroll_seen.set(None);
        self.next_identity(card, path);
        self.file_list_generation = self.file_list_generation.wrapping_add(1).max(1);
        self.file_list_loading = false;
        self.file_list_started = None;
        self.file_list_refresh_queued = false;
        self.background_file_refresh = false;
        self.file_list_digest = None;
        self.file_list_read = None;
    }

    pub(super) fn diff_mode_index(&self) -> usize {
        match self.diff_mode {
            DiffMode::Inline => 0,
            DiffMode::Split => 1,
        }
    }

    pub(super) fn live_diff_viewport(&self) -> ListViewport {
        let fallback_height = {
            let observed = self.diff_viewport_height.get();
            if observed.is_finite() && observed > 0.0 {
                observed
            } else {
                self.diff_viewport.height
            }
        };
        self.diff_scroll_seen.get().map_or(
            ListViewport {
                offset: self.diff_viewport.offset,
                height: fallback_height,
            },
            |seen| ListViewport {
                offset: seen.offset,
                height: if seen.height.is_finite() && seen.height > 0.0 {
                    seen.height
                } else {
                    fallback_height
                },
            },
        )
    }

    pub(super) fn live_diff_horizontal(&self) -> f32 {
        self.diff_scroll_seen
            .get()
            .map_or(self.diff_horizontal, |seen| seen.horizontal)
    }

    pub(super) fn current_diff_viewport(&self) -> DiffViewportAnchor {
        if let Some(anchor) = self.pending_diff_anchor {
            return anchor;
        }
        let mode = self.diff_mode;
        let offset = self.live_diff_viewport().offset;
        DiffViewportAnchor {
            offset,
            row: self.diff_layout().map(|layout| {
                layout
                    .folded(mode)
                    .to_model(layout.rows(mode).anchor(offset))
            }),
            horizontal: self.live_diff_horizontal(),
            change: self.diff_change,
            first_change: false,
        }
    }

    pub(super) fn capture_diff_viewport(&mut self) {
        let index = self.diff_mode_index();
        self.viewports.diff[index] = Some(self.current_diff_viewport());
    }

    pub(super) fn apply_diff_viewport(&mut self, anchor: DiffViewportAnchor) {
        self.diff_viewport.height = self.live_diff_viewport().height;
        self.diff_scroll_seen.set(None);
        if anchor.first_change {
            self.diff_horizontal = anchor.horizontal;
            self.diff_change = 0;
            let offset = self.first_change_offset();
            // Until the comparison has rows, the first change has no place;
            // at the top, file-level threads measured later belong above it.
            self.pending_diff_anchor = offset.is_none_or(|offset| offset == 0.0).then_some(anchor);
            self.diff_viewport.offset = offset.unwrap_or(0.0);
            return;
        }
        let awaiting_geometry = anchor.row.is_some()
            && self.diff_rows().is_none_or(|rows| {
                matches!(anchor.row, Some(diff_layout::Anchor::Leading(_)))
                    && rows.leading_height() == 0.0
            });
        self.pending_diff_anchor = awaiting_geometry.then_some(anchor);
        let mode = self.diff_mode;
        self.diff_viewport.offset =
            anchor
                .row
                .zip(self.diff_layout())
                .map_or(anchor.offset, |(anchor, layout)| {
                    let offset = layout
                        .rows(mode)
                        .restore(layout.folded(mode).to_display(anchor));
                    self.reachable_diff_offset(layout.rows(mode), offset)
                });
        self.diff_horizontal = anchor.horizontal;
        self.diff_change = anchor.change;
    }

    /// Where a first visit to the current comparison starts: its first
    /// change, below its [`diff_layout::FOLD_CONTEXT`] rows of context and
    /// the row before them, which is the fold when one precedes the context,
    /// so the reader sees what was folded away. A change that close to the
    /// top starts at the top, which keeps any file-level review threads above
    /// the first row in view. `None` while the comparison is still loading.
    pub(super) fn first_change_offset(&self) -> Option<f32> {
        let (model, layout) = match self.diff_state(&self.diff_basis)? {
            DiffState::Ready(RenderedDiff::Text { model, .. }, layout) => (model, layout),
            DiffState::Ready(..) => return Some(0.0),
            DiffState::Loading { .. } => return None,
        };
        let Some(&first) = model.change_starts(self.diff_mode).first() else {
            return Some(0.0);
        };
        let row = layout
            .folded(self.diff_mode)
            .display(first)
            .saturating_sub(diff_layout::FOLD_CONTEXT + 1);
        let rows = layout.rows(self.diff_mode);
        Some(if row == 0 {
            0.0
        } else {
            self.reachable_diff_offset(rows, rows.offset(row))
        })
    }

    pub(super) fn reset_diff_viewports(&mut self) {
        self.pending_diff_source = None;
        self.viewports.diff = [None; 2];
        self.apply_diff_viewport(DiffViewportAnchor::FIRST_CHANGE);
    }

    /// The editable buffer's scroll position, retained while a surface that
    /// does not mount it is on screen.
    pub(super) fn capture_native_viewport(&mut self) {
        if !self.editable_surface_visible() {
            return;
        }
        if let DocumentState::Editable(document) = &self.document {
            let position = document.content.scroll_position();
            self.viewports.editor_moved |= position != self.viewports.editor;
            self.viewports.editor = position;
        }
    }

    pub(super) fn restore_native_viewport(&mut self) {
        if !self.editable_surface_visible() {
            return;
        }
        let position = self.viewports.editor;
        if let DocumentState::Editable(document) = &mut self.document {
            document.content.restore_scroll_position(position);
        }
    }

    /// The editor line `source` (one-based) starts on. The native buffer
    /// also breaks lines at a bare CR, which the comparison's rows do not.
    pub(super) fn editor_line_for_source(&self, source: u32) -> usize {
        let line = source.saturating_sub(1) as usize;
        let DocumentState::Editable(document) = &self.document else {
            return line;
        };
        if document.content.text_snapshot().protocol_compatible_lines() {
            return line;
        }
        document.content.source_line_ranges().get(line).map_or_else(
            || document.content.line_count().saturating_sub(1),
            |range| range.start,
        )
    }

    /// The one-based source line holding editor line `line`.
    pub(super) fn source_for_editor_line(&self, line: usize) -> u32 {
        let source = |line: usize| u32::try_from(line.saturating_add(1)).unwrap_or(u32::MAX);
        let DocumentState::Editable(document) = &self.document else {
            return source(line);
        };
        if document.content.text_snapshot().protocol_compatible_lines() {
            return source(line);
        }
        let ranges = document.content.source_line_ranges();
        source(
            ranges
                .partition_point(|range| range.end <= line)
                .min(ranges.len().saturating_sub(1)),
        )
    }

    pub(super) fn editor_line_height(&self) -> f32 {
        self.editor_font_size * self.line_height
    }

    pub(super) fn align_editor_to_diff(&mut self) {
        if self.source_surface != SourceSurface::Diff {
            return;
        }
        // Rows have not yet placed the line Diff was entered from: return
        // to exactly that line.
        let source = self.pending_diff_source.take().or_else(|| {
            let Some(diff_layout::Anchor::Row { row, fraction }) = self.current_diff_viewport().row
            else {
                return None;
            };
            let line = self.diff_model()?.new_line_at_row(self.diff_mode, row)?;
            Some(SourceLineAnchor {
                line,
                fraction,
                horizontal: self.live_diff_horizontal(),
            })
        });
        if let Some(source) = source {
            self.viewports.editor = text_editor::ScrollPosition {
                line: self.editor_line_for_source(source.line),
                vertical: source.fraction as f32 * self.editor_line_height(),
                horizontal: source.horizontal,
            };
            self.viewports.editor_moved = false;
        }
    }

    /// Entering Diff from the editor shows the line the reader was on.
    ///
    /// An editor nobody has moved since it was placed says nothing about
    /// where to read: a freshly opened file keeps the first change, and a
    /// return from Diff keeps the comparison where it was left.
    pub(super) fn align_diff_to_editor(&mut self) {
        if !self.editable_surface_visible() || !self.viewports.editor_moved {
            return;
        }
        let position = self.viewports.editor;
        self.pending_diff_source = Some(SourceLineAnchor {
            line: self.source_for_editor_line(position.line),
            fraction: f64::from((position.vertical / self.editor_line_height()).clamp(0.0, 1.0)),
            horizontal: position.horizontal,
        });
        self.settle_pending_diff_source();
    }

    /// Places the pending source line, and lets it go once the rows it was
    /// placed in describe the current buffer. A working comparison behind
    /// the buffer keeps it until the rebuild for the current revision.
    pub(super) fn settle_pending_diff_source(&mut self) {
        let current = self.diff_basis != DiffBasis::IndexToWorktree
            || !matches!(self.document, DocumentState::Editable(_))
            || self.working_model_current();
        if self.place_pending_diff_source() && current {
            self.pending_diff_source = None;
        }
    }

    /// Scrolls the comparison to the pending source line, unfolding it if
    /// it is hidden. False while there are no rows to place it in.
    pub(super) fn place_pending_diff_source(&mut self) -> bool {
        let Some(source) = self.pending_diff_source else {
            return false;
        };
        let Some(row) = self
            .diff_model()
            .and_then(|model| model.row_at_new_line(self.diff_mode, source.line))
        else {
            return false;
        };
        self.reveal_diff_row(row);
        // A deleted row shown above the line starts at its top; only the
        // line itself carries the editor's offset within it.
        let fraction = if self
            .diff_model()
            .is_some_and(|model| diff_row_lines(model, self.diff_mode, row).1 == Some(source.line))
        {
            source.fraction
        } else {
            Default::default()
        };
        // The other layout's saved place predates this line; switching
        // layouts now keeps the line on screen.
        self.viewports.diff = [None; 2];
        self.apply_diff_viewport(DiffViewportAnchor {
            row: Some(diff_layout::Anchor::Row { row, fraction }),
            horizontal: source.horizontal,
            first_change: false,
            ..self.current_diff_viewport()
        });
        true
    }

    pub(super) fn capture_preview_viewport(&mut self) {
        if self.source_surface == SourceSurface::Editor
            && self.markdown_mode == MarkdownMode::Preview
            && let Some(offset) = self.preview_scroll_seen.get()
        {
            self.viewports.preview = offset;
        }
    }

    pub(super) fn set_surface_mode(&mut self, surface: SourceSurface, mode: MarkdownMode) {
        let was_preview = self.source_surface == SourceSurface::Editor
            && self.markdown_mode == MarkdownMode::Preview;
        let will_be_preview = surface == SourceSurface::Editor && mode == MarkdownMode::Preview;
        if was_preview {
            self.capture_preview_viewport();
        }
        if was_preview != will_be_preview {
            self.preview_scroll_seen.set(None);
        }
        let was_diff = self.source_surface == SourceSurface::Diff;
        let will_be_diff = surface == SourceSurface::Diff;
        if was_diff {
            self.diff_viewport = self.live_diff_viewport();
            self.diff_horizontal = self.live_diff_horizontal();
        }
        if was_diff != will_be_diff {
            self.diff_viewport.height = self.live_diff_viewport().height;
            self.diff_scroll_seen.set(None);
        }
        self.source_surface = surface;
        self.markdown_mode = mode;
    }

    pub(super) fn set_source_surface(&mut self, surface: SourceSurface) {
        self.set_surface_mode(surface, self.markdown_mode);
    }

    pub(super) fn retain_viewports(&mut self) {
        if self.selected.is_none() {
            return;
        }
        self.capture_native_viewport();
        self.capture_preview_viewport();
        self.capture_diff_viewport();
        let path = self.selected.as_ref().expect("selected file").path.clone();
        if let Some(index) = self
            .retained_viewports
            .iter()
            .position(|(retained, _)| *retained == path)
        {
            self.retained_viewports.remove(index);
        }
        if self.retained_viewports.len() == MAX_RETAINED_FILE_VIEWPORTS {
            self.retained_viewports.pop_front();
        }
        self.retained_viewports.push_back((path, self.viewports));
    }

    /// Run after the new surface has been mounted. Restoring virtual diff
    /// rows also requires the runtime offset, set before building that surface.
    pub(super) fn restore_visible_scroll(&self) -> Task<RepositoryAction> {
        let (id, x, y) = match self.source_surface {
            SourceSurface::Diff if self.diff_model().is_some() => (
                &self.diff_scroll_id,
                self.live_diff_horizontal(),
                self.live_diff_viewport().offset,
            ),
            SourceSurface::Editor
                if self.markdown_mode == MarkdownMode::Preview
                    && matches!(&self.document, DocumentState::Editable(_)) =>
            {
                (
                    &self.preview_scroll_id,
                    0.0,
                    self.preview_scroll_seen
                        .get()
                        .unwrap_or(self.viewports.preview),
                )
            }
            _ => return Task::none(),
        };
        iced::widget::scrollable::scroll_to(
            id.clone(),
            iced::widget::scrollable::AbsoluteOffset {
                x: Some(x),
                y: Some(y),
            },
        )
    }

    pub(super) fn file(&self, path: &Path) -> Option<&RepositoryFile> {
        match &self.files {
            FileListState::Ready(files) => files.iter().find(|file| file.path == path),
            _ => None,
        }
    }

    pub(super) fn rejects_reload_replacement(
        &self,
        result: &Result<LoadedFile, FileIoError>,
    ) -> bool {
        self.reload_holds_edits()
            && !matches!(
                result,
                Ok(LoadedFile {
                    content: FileContent::Editable { .. },
                    ..
                })
            )
    }

    pub(super) fn next_identity(&mut self, card: CardId, path: PathBuf) -> AsyncIdentity {
        self.generation = self.generation.wrapping_add(1).max(1);
        AsyncIdentity {
            card,
            worktree: self.descriptor.worktree.clone(),
            path,
            generation: self.generation,
        }
    }

    pub(super) fn current_identity(&self, card: CardId, path: PathBuf) -> AsyncIdentity {
        AsyncIdentity {
            card,
            worktree: self.descriptor.worktree.clone(),
            path,
            generation: self.generation,
        }
    }

    pub(super) fn accepts(&self, identity: &AsyncIdentity) -> bool {
        identity.worktree == self.descriptor.worktree && identity.generation == self.generation
    }

    pub fn accepts_file_list(&self, identity: &AsyncIdentity) -> bool {
        identity.worktree == self.descriptor.worktree
            && identity.generation == self.file_list_generation
    }

    pub(super) fn accepts_selected(&self, identity: &AsyncIdentity) -> bool {
        self.accepts(identity)
            && self
                .selected
                .as_ref()
                .is_some_and(|file| file.path == identity.path)
    }

    pub(super) fn diff_model(&self) -> Option<&DiffModel> {
        match self.displayed_diff_state() {
            Some(DiffState::Ready(RenderedDiff::Text { model, .. }, _)) => Some(model),
            _ => None,
        }
    }

    pub(super) fn diff_layout(&self) -> Option<&DiffLayout> {
        match self.displayed_diff_state() {
            Some(DiffState::Ready(_, layout)) => Some(layout),
            _ => None,
        }
    }

    /// The retained comparison, while it belongs to the selected file and
    /// basis.
    pub(super) fn retained_diff(&self) -> Option<&RetainedDiff> {
        self.stale_diff.as_ref().filter(|retained| {
            retained.basis == self.diff_basis
                && self
                    .selected
                    .as_ref()
                    .is_some_and(|file| file.path == retained.path)
        })
    }

    pub(super) fn displayed_diff_state(&self) -> Option<&DiffState> {
        let current = self.diff_state(&self.diff_basis);
        if matches!(current, Some(DiffState::Ready(..))) {
            return current;
        }
        self.retained_diff()
            .map(|retained| &retained.state)
            .or(current)
    }

    pub(super) fn diff_rows(&self) -> Option<&RowOffsets> {
        self.diff_layout().map(|layout| layout.rows(self.diff_mode))
    }

    /// Installs measured review blocks for the active comparison. The caller
    /// fences document/request identity before applying asynchronous layout
    /// measurements. Heights exclude the code row itself; `leading` precedes
    /// the first row and holds discussions without a live line anchor.
    pub fn set_diff_annotation_heights(
        &mut self,
        mode: DiffMode,
        leading: f32,
        measurements: &[(usize, f32)],
    ) -> Task<RepositoryAction> {
        let anchor = self.current_diff_viewport();
        let Some((_, DiffState::Ready(_, layout))) = self
            .diffs
            .iter_mut()
            .find(|(basis, _)| *basis == self.diff_basis)
        else {
            return Task::none();
        };
        let changed = layout.rows_mut(mode).annotate(leading, measurements);
        if mode != self.diff_mode || (!changed && self.pending_diff_anchor.is_none()) {
            return Task::none();
        }
        self.apply_diff_viewport(anchor);
        self.pending_diff_anchor = None;
        self.capture_diff_viewport();
        self.restore_visible_scroll()
    }

    pub(super) fn change_count(&self) -> usize {
        self.diff_model()
            .map_or(0, |model| model.change_starts(self.diff_mode).len())
    }

    pub(super) fn change_target(&self, next: bool) -> Option<usize> {
        let (model, layout) = (self.diff_model()?, self.diff_layout()?);
        let rows = layout.rows(self.diff_mode);
        let starts = model.change_starts(self.diff_mode);
        let offset = self.live_diff_viewport().offset;
        // A short folded comparison may clamp multiple changes to the same
        // reachable scroll offset. Keep explicit stepping exact there.
        if self
            .current_change_offset()
            .is_some_and(|current| (current - offset).abs() < 0.5)
        {
            return if next {
                (self.diff_change + 1 < starts.len()).then_some(self.diff_change + 1)
            } else {
                self.diff_change.checked_sub(1)
            };
        }
        let position = |row: &usize| rows.offset(layout.folded(self.diff_mode).display(*row));
        if next {
            let target = starts.partition_point(|row| position(row) <= offset + 0.5);
            (target < starts.len()).then_some(target)
        } else {
            starts
                .partition_point(|row| position(row) < offset - 0.5)
                .checked_sub(1)
        }
    }

    pub(super) fn navigate_change(&mut self, next: bool) -> bool {
        let Some(target) = self.change_target(next) else {
            return false;
        };
        self.diff_change = target;
        true
    }

    /// The offset that puts the current change at the top of the viewport.
    /// Changes are never folded, so the change's own row is always drawn.
    pub(super) fn current_change_offset(&self) -> Option<f32> {
        let row = *self
            .diff_model()?
            .change_starts(self.diff_mode)
            .get(self.diff_change)?;
        let layout = self.diff_layout()?;
        let rows = layout.rows(self.diff_mode);
        Some(self.reachable_diff_offset(
            rows,
            rows.offset(layout.folded(self.diff_mode).display(row)),
        ))
    }

    /// `offset` limited to what the scrollable can actually reach. Folding
    /// makes comparisons short, so a change near the end is often less than
    /// a viewport from the bottom. The scrollable clamps a jump there on its
    /// own, but virtualization reads this runtime offset: left unclamped, it
    /// mounts rows below the ones on screen and the viewport draws blank.
    pub(super) fn reachable_diff_offset(&self, rows: &RowOffsets, offset: f32) -> f32 {
        let height = self.live_diff_viewport().height;
        if !(height.is_finite() && height > 0.0) {
            return offset;
        }
        // The column ends with the horizontal thumb's rail.
        let content = rows.total_height() + crate::design::SCROLLBAR_GUTTER;
        offset.min((content - height).max(0.0))
    }

    pub(super) fn realize_current_change(&mut self) {
        // An explicit step supersedes whatever position was still waiting for
        // geometry; measuring review threads later must not undo it.
        self.pending_diff_anchor = None;
        // Persist live viewport height and horizontal scroll before clearing
        // `diff_scroll_seen` so `scroll_to_change` (which keeps X unchanged)
        // and `reachable_diff_offset` retain accurate geometry.
        self.diff_viewport.height = self.live_diff_viewport().height;
        self.diff_horizontal = self.live_diff_horizontal();
        if let Some(offset) = self.current_change_offset() {
            self.diff_viewport.offset = offset;
            self.diff_scroll_seen.set(None);
        }
    }

    pub(super) fn scroll_to_change(&self) -> Task<RepositoryAction> {
        let Some(offset) = self.current_change_offset() else {
            return Task::none();
        };
        iced::widget::scrollable::scroll_to(
            self.diff_scroll_id.clone(),
            iced::widget::scrollable::AbsoluteOffset {
                x: None,
                y: Some(offset),
            },
        )
    }

    /// Opens just enough of the fold hiding model `row` to show it.
    pub(super) fn reveal_diff_row(&mut self, row: usize) {
        let (basis, mode) = (self.diff_basis.clone(), self.diff_mode);
        let Some((_, DiffState::Ready(RenderedDiff::Text { model, .. }, layout))) = self
            .diffs
            .iter_mut()
            .find(|(candidate, _)| *candidate == basis)
        else {
            return;
        };
        if layout.reveal_row(model, mode, row) {
            self.diff_layout_revision = self.diff_layout_revision.wrapping_add(1);
        }
    }

    /// Reveals rows of fold `fold` while keeping the rows on screen where
    /// they are: the viewport is anchored in model rows across the change.
    pub(super) fn expand_diff_fold(
        &mut self,
        fold: usize,
        expansion: FoldExpansion,
    ) -> Task<RepositoryAction> {
        // The reader is acting on what is on screen, not on a position that
        // was still waiting to be placed.
        self.pending_diff_anchor = None;
        let anchor = self.current_diff_viewport();
        let basis = self.diff_basis.clone();
        let Some((_, DiffState::Ready(RenderedDiff::Text { model, .. }, layout))) = self
            .diffs
            .iter_mut()
            .find(|(candidate, _)| *candidate == basis)
        else {
            return Task::none();
        };
        if !layout.expand(model, fold, expansion) {
            return Task::none();
        }
        // Display rows moved: annotation measurements taken against the old
        // rows no longer name the rows they measured.
        self.diff_layout_revision = self.diff_layout_revision.wrapping_add(1);
        self.apply_diff_viewport(anchor);
        self.capture_diff_viewport();
        self.restore_visible_scroll()
    }
}
