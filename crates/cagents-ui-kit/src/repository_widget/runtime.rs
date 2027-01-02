use super::*;

/// The side of a comparison that staging (`stage`) or unstaging part of it
/// changes: the one that shows the index.
fn patch_target(stage: bool) -> PatchTarget {
    if stage {
        PatchTarget::Before
    } else {
        PatchTarget::After
    }
}

/// Why nothing can be taken from a comparison that isn't the current one.
const STILL_READING: &str = "The changes are still being read";

/// A whole change, as what was reverted is named.
fn change_at(hunk: &crate::diff_view::DiffHunk) -> String {
    format!("the change at line {}", hunk.after.start + 1)
}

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
    /// device, so that what only this computer has (a language server,
    /// crash-recovery custody) does not apply to them.
    pub fn files_on_device(&self) -> bool {
        !self.host.is_local()
    }

    pub fn new(descriptor: RepositoryView) -> Self {
        let identity = descriptor.worktree.display().to_string();
        Self {
            directory_only: descriptor.selected_file.is_some(),
            descriptor,
            opened_from: None,
            asking_about: Vec::new(),
            review_origins: HashMap::new(),
            kept_comparison: None,
            departed: None,
            emptied: None,
            followed: None,
            host: FileHost::for_this_window(),
            original_editor_root: None,
            original_read_attested: false,
            save_recovery_window: None,
            known_checkout_paths: None,
            editor_recovery: None,
            worktree_protection: None,
            standalone: false,
            named: false,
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
            reverted: None,
            stale_diff: None,
            disk_comparison: None,
            diff_presentation: 0,
            diff_hide_unchanged: true,
            diff_ignore_whitespace: false,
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
            keyboard_focus: false,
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
            document_read_began: None,
            document_read_outrun: false,
            document_rests_until: None,
            document_rest: None,
            document_reload_pending: false,
            document_discards: 0,
            diffs: Vec::new(),
            working_diff: WorkingDiffRefresh::default(),
            next_diff_request: 0,
            source_surface: SourceSurface::Editor,
            markdown_mode: MarkdownMode::Edit,
            pending_fragment: None,
            committed_selection: None,
            diff_mode: DiffMode::Inline,
            diff_basis: DiffBasis::IndexToWorktree,
            last_commit: None,
            pending_basis_choice: None,
            stash_commits: Vec::new(),
            basis_resolution: None,
            auto_save: true,
            auto_close: true,
            wrap: crate::settings::EditorWrap::default(),
            wrap_diff: None,
            opened_diff_offset: None,
            measuring_wrap: None,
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
            pending_reviewed_line: None,
            opens_at: None,
            pending_start: None,
            diff_layout_revision: 0,
            annotation_measures: 0,
            diff_scrolls: Cell::new(0),
            review_line_anchor: None,
            diff_horizontal: 0.0,
            diff_scroll_seen: Cell::new(None),
            diff_viewport_height: Cell::new(0.0),
            discussed_files: DiscussedFiles::default(),
            kept_lines: None,
            diff_text: Default::default(),
            preview_scroll_id: widget::Id::new(format!("repository.preview.{identity}")),
            preview_scroll_seen: Cell::new(None),
            preview_user_scrolled: Cell::new(false),
            pending_preview_scroll: None,
            preview_block_bounds: std::cell::RefCell::new(Vec::new()),
            diff_find: Default::default(),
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
            pending_conflict_open: None,
            pending_match: None,
            trail: trail::Trail::default(),
            pending_editor_focus: None,
            next_save_ticket: 0,
            lsp_document: None,
            language: EditorLanguageState::default(),
            refactors: Refactors::default(),
            lsp_intents: Vec::new(),
            pending_lsp_change: None,
            lsp_edits: Vec::new(),
            lsp_edits_exact: true,
            buffer_edits: BufferEdits::None,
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
        if self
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

    /// Has the file named over it, for a [standalone](Self::set_standalone)
    /// shell whose tab says something else.
    pub fn set_named(&mut self, named: bool) {
        self.named = named;
    }

    pub(super) fn is_named(&self) -> bool {
        self.named || !self.standalone
    }

    /// Marks the pane as a note the shell autosaves to a scratch file, so the
    /// toolbar offers Save as instead of a Save that is never needed.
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
    /// A diff that no longer wraps scrolls to where the reader was.
    pub fn set_wrap(&mut self, wrap: crate::settings::EditorWrap) -> Task<RepositoryAction> {
        self.wrap = wrap;
        self.unwrap_diffs()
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

    /// Whether a comparison was asked for and is still being read, for the
    /// UI trace.
    pub fn comparison_opening(&self) -> bool {
        matches!(self.files, FileListState::Loading)
            || matches!(self.basis_resolution, Some(BasisResolution::Resolving(_)))
            || matches!(self.displayed_diff_state(), Some(DiffState::Loading { .. }))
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

    pub fn diff_ignore_whitespace(&self) -> bool {
        self.diff_ignore_whitespace
    }

    /// Sets the choice without asking for the comparisons it drops, which a
    /// pane that is still opening does itself.
    pub fn set_diff_ignore_whitespace(&mut self, ignore: bool) {
        if self.diff_ignore_whitespace == ignore {
            return;
        }
        self.diff_ignore_whitespace = ignore;
        if ignore {
            // Asked for again, the changes are hidden again.
            self.kept_lines = None;
        }
        // A saved place names a row that is about to be another.
        let other = 1 - self.diff_mode_index();
        self.viewports.diff[other] = None;
        if self.viewports.diff.iter().all(Option::is_none) {
            self.viewports.diff_basis = None;
        }
        for (_, anchors) in &mut self.retained_viewports {
            anchors.clear_diff();
        }
        // So does one still waiting, unless it is above the rows. The rows on
        // screen are at it, and are followed to the next ones.
        if self.pending_diff_anchor.is_some_and(|anchor| {
            !anchor.first_change && !matches!(anchor.row, Some(diff_layout::Anchor::Leading(_)))
        }) {
            if self.diff_model().is_some() {
                self.pending_diff_anchor = None;
            } else {
                self.apply_diff_viewport(DiffViewportAnchor::FIRST_CHANGE);
            }
        }
        self.discard_rendered_diffs();
    }

    pub fn update_diff_ignore_whitespace(
        &mut self,
        card: CardId,
        ignore: bool,
    ) -> Task<RepositoryAction> {
        if self.diff_ignore_whitespace == ignore {
            return Task::none();
        }
        self.set_diff_ignore_whitespace(ignore);
        self.refresh_diff_presentation(card)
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
            ClipboardOp::SelectAll => {
                let selected = self.update(RepositoryAction::EditorAction {
                    card,
                    action: text_editor::Action::SelectAll,
                });
                // As a selection made with the mouse or the keyboard is.
                match self.selected_text().filter(|text| !text.is_empty()) {
                    Some(text) => Task::batch([selected, iced::clipboard::write_primary(text)]),
                    None => selected,
                }
            }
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
        Self::unconfirmed_save_fixture(card, "A\n")
    }

    /// An editor holding `text`, and the end of its save of `B`, which may not
    /// have reached the disk.
    #[cfg(any(test, feature = "test-support"))]
    fn unconfirmed_save_fixture(card: CardId, text: &str) -> (Self, RepositoryAction) {
        let path = PathBuf::from("notes.txt");
        let descriptor = RepositoryView {
            selected_file: None,
            project: crate::model::ProjectId::new(),
            repository: PathBuf::from("/repo/.git"),
            worktree: PathBuf::from("/repo"),
            reveal: None,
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
            conflicted: false,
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
        document.content = text_editor::Content::with_text(text);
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
            basis: None,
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

    /// As [`Self::post_persist_warning_fixture`], with no edit since the save.
    #[cfg(any(test, feature = "test-support"))]
    pub fn clean_post_persist_warning_fixture(card: CardId) -> Self {
        let (mut runtime, completion) = Self::unconfirmed_save_fixture(card, "B\n");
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
                    conflicted: false,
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
            reveal: None,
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
                    conflicted: false,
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
                model: crate::diff_view::build_diff("removed\nkept\n", "added\nkept\n").into(),
                old_label: "Index".into(),
                new_label: "Working tree".into(),
            }),
        );
        runtime
    }

    /// The same file in conflict: changed in `main`, deleted in `topic`.
    #[cfg(any(test, feature = "test-support"))]
    pub fn shown_conflict_fixture(card: CardId) -> (Self, ShownConflict) {
        let mut runtime = Self::shown_diff_fixture(card);
        let shown = ShownConflict {
            base: None,
            ours: None,
            theirs: None,
            file: "absent".into(),
            head: None,
            operation: None,
            progress: None,
            applying: None,
        };
        let text = |text: &str| DiffSide::Text {
            text: text.into(),
            bytes: text.len() as u64,
            executable: false,
        };
        runtime.set_diff_state(
            DiffBasis::IndexToWorktree,
            DiffState::ready(RenderedDiff::NoText(DiffContent::Unmerged {
                base: text("removed\nkept\n"),
                ours: text("added\nkept\n"),
                theirs: DiffSide::Absent,
                worktree: text("added\nkept\n"),
                conflict: Some(Box::new(Conflict {
                    shown: shown.clone(),
                    ours: "main (this branch)".into(),
                    theirs: "topic (being merged)".into(),
                })),
            })),
        );
        (runtime, shown)
    }

    /// The change at `index` of the comparison on screen, as its controls
    /// name it.
    #[cfg(any(test, feature = "test-support"))]
    pub fn shown_hunk(&self, index: usize) -> Option<HunkRef> {
        self.current_diff_model()?.hunk_ref(index)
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
                    markdown: language::markdown_by_name(Path::new(name)).unwrap_or(false),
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
        let elsewhere = self.descriptor.worktree != view.worktree;
        if elsewhere {
            self.leave_place();
        }
        let protection = self.protect_editor_worktree(&view.worktree);
        if elsewhere {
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
            self.leave_diff_text();
            self.pending_preview_scroll = None;
            self.preview_user_scrolled.set(false);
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

    /// The checkout is known to have changed. A watched file reads itself
    /// again; one on a device that can't watch it is only read here.
    pub fn refresh_changed(&mut self, card: CardId) -> Task<RepositoryAction> {
        if !self.host.is_local()
            && matches!(self.document, DocumentState::Editable(_))
            && !self.document_watch.as_ref().is_some_and(FileWatch::live)
        {
            self.document_reload_pending = true;
        }
        Task::batch([
            self.reload_changed_document(card),
            self.refresh_visible(card),
        ])
    }

    /// Whether a file-list read is genuinely still in flight.
    ///
    /// A read whose result the shell dropped would otherwise wedge this card
    /// on `file_list_loading` for the rest of the session, and a card that
    /// silently stops refreshing is a far worse failure than one redundant
    /// Git read a minute.
    pub fn file_list_read_outstanding(&self) -> bool {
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
        self.file_list_read = Some(CancelOnDrop(cancellation.clone()));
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
                self.end_document_rest();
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
        // Git names no rename for a change that has left its list.
        let old_path = match self.departed_change() {
            Some(departed) => departed.old_path.clone(),
            None => self.comparison_old_path(),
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
        let emptied =
            !self.file_has_basis(&subject, &self.diff_basis) && self.basis_resolution.is_none();
        if self.departed.is_none()
            && self.followed_commit_is_gone()
            && subject.holds_change()
            && let Some(search) = self.find_committed_change(card, old_path.clone())
        {
            // What the file has now may be the commit's change, undone.
            return search;
        }
        if !emptied {
            // The search for a commit doesn't depend on the file's status.
            if !self.diff_basis.is_immutable() {
                self.departed = None;
            }
        } else if self.keeps_comparison() {
            // The rows it had aren't changes any more.
            self.stale_diff = None;
            self.departed = None;
        } else if self
            .departed_change()
            .is_some_and(|departed| match departed.search {
                Search::Running(_) => true,
                Search::Failed { .. } => false,
                Search::Nothing => !subject.changed(),
            })
        {
            // Being looked for, or known to be gone.
        } else if self.shows_diff() && self.kept_comparison_is_shown() {
            // The person staged it, and it has been committed since.
            self.kept_comparison = None;
            self.lose_change(None);
        } else if old_path.is_none() && !subject.changed() && self.shows_change_taken_back() {
            // It isn't committed, though the last commit left the file so.
            self.lose_change(None);
        } else if (self.diff_basis == DiffBasis::HeadToIndex || !subject.staged)
            && let Some(search) = self.find_committed_change(card, old_path)
        {
            return search;
        } else {
            self.leave_emptied_comparison(&subject);
        }
        self.ensure_current_diff(card)
    }

    /// Goes on from a comparison that has nothing left in it to the file's
    /// other changes, on the line being read, or to the file without any.
    fn leave_emptied_comparison(&mut self, subject: &RepositoryFile) {
        self.departed = None;
        let basis = if subject.unstaged {
            DiffBasis::IndexToWorktree
        } else {
            DiffBasis::HeadToIndex
        };
        if self.shows_diff() && subject.changed() {
            self.go_over_to(basis, None);
            return;
        }
        if self.shows_diff() && matches!(self.displayed_diff_state(), Some(DiffState::Ready(..))) {
            self.lose_change(None);
            return;
        }
        self.diff_basis = basis;
        if !subject.changed() {
            self.set_source_surface(SourceSurface::Editor);
        }
        self.reset_diff_viewports();
    }

    /// Shows `basis` in place of the comparison on screen, whose change went
    /// there. The reader keeps their line, and the list the file was opened
    /// from.
    fn go_over_to(&mut self, basis: DiffBasis, old_path: Option<PathBuf>) {
        let Some(path) = self.selected_path().map(Path::to_path_buf) else {
            return;
        };
        let reviewed = self.reviewed_basis().clone();
        let commit = self.commit_with_change(&basis);
        self.capture_native_viewport();
        self.diffs.retain(|(candidate, _)| *candidate != basis);
        let follows = self.hand_over_rows(&basis);
        self.diff_basis = basis.clone();
        if !follows {
            self.reset_diff_viewports();
        }
        self.followed = Some(Followed {
            path,
            basis,
            reviewed,
            old_path,
            commit,
            head: None,
            failures: 0,
            gone: false,
        });
        self.restore_native_viewport();
    }

    /// Looks for the change on screen in what is committed: one Git no longer
    /// lists in the last commit that changed the file, and a commit's in the
    /// history `HEAD` has now, or undone in the worktree. Its rows stay on
    /// screen meanwhile. `None` when no comparison's text is on screen, or it
    /// never had a change.
    pub(super) fn find_committed_change(
        &mut self,
        card: CardId,
        old_path: Option<PathBuf>,
    ) -> Option<Task<RepositoryAction>> {
        if !self.shows_diff() {
            return None;
        }
        self.retain_displayed_diff();
        let unchecked = self.search_failed();
        let mut shown = Arc::clone(self.shared_diff_model()?);
        if shown.sides_match() {
            // It was read after the change had gone, so it can't tell a commit
            // of the change from one before it.
            shown = Arc::clone(self.emptied_model()?);
        }
        let path = self.selected_path()?.to_path_buf();
        let pathspec = self.diff_pathspec()?;
        let identity = self.current_identity(card, path.clone());
        let previous = self.diff_basis.clone();
        let job = CancelOnDrop(CancellationToken::new());
        let search = ChangeSearch {
            host: self.host.clone(),
            git: Arc::clone(&self.git),
            worktree: identity.worktree.clone(),
            path: pathspec,
            old_path: old_path.clone(),
            shown,
            commit: self.commit_with_change(&previous),
            basis: previous.clone(),
            cancellation: job.0.clone(),
        };
        let basis = previous.clone();
        let (task, running) = cosmic::task::future(async move {
            // Letting go of the search drops this, which stops Git.
            let _job = job;
            let result = tokio::task::spawn_blocking(move || search.run())
                .await
                .unwrap_or_else(|error| Err(format!("basis worker failed: {error}")));
            RepositoryAction::DiffBasisRefreshed {
                identity,
                previous,
                result,
            }
        })
        .abortable();
        self.departed = Some(Departed {
            path,
            basis,
            old_path,
            search: Search::Running(running.abort_on_drop()),
            head: self.list_head.clone().flatten(),
            unchecked,
        });
        Some(task)
    }

    /// Records that `oid` is where Git keeps a stash, not a commit anyone
    /// made, so the pane says that what it compares there is from a stash.
    pub fn note_stash(&mut self, oid: Oid) {
        if !self.stash_commits.contains(&oid) {
            self.stash_commits.push(oid);
        }
    }

    /// Whether the comparison on screen is of a stash's file.
    pub(super) fn shows_stash(&self) -> bool {
        matches!(&self.diff_basis, DiffBasis::CommitToParent { oid, .. }
            if self.stash_commits.contains(oid))
    }

    /// The comparison on screen, in words.
    pub(super) fn comparison_label(&self) -> String {
        if self.shows_stash() {
            "Stash".into()
        } else {
            basis_label(&self.diff_basis)
        }
    }

    /// What the header calls the commit on screen, unless it is the last one,
    /// which is a choice there by that name.
    pub fn opened_commit_label(&self) -> Option<String> {
        let DiffBasis::CommitToParent { oid, .. } = &self.diff_basis else {
            return None;
        };
        if self.shows_stash() {
            return Some("Stash".into());
        }
        let last = self.last_commit.as_ref() == Some(&self.diff_basis)
            || matches!(&self.list_head, Some(Some(head)) if head == oid.as_str());
        (!last).then(|| format!("Commit {}", oid.short()))
    }

    /// The commit that `basis` is of, or that the change on screen was in
    /// before it went to the comparison it is in now.
    fn commit_with_change(&self, basis: &DiffBasis) -> Option<Oid> {
        match basis {
            DiffBasis::CommitToParent { oid, .. } => Some(oid.clone()),
            _ => self.followed().and_then(|followed| followed.commit.clone()),
        }
    }

    /// Takes the answer to [`Self::find_committed_change`].
    pub(super) fn settle_departed_change(
        &mut self,
        identity: &AsyncIdentity,
        previous: &DiffBasis,
        result: Result<ResolvedBasis, String>,
    ) -> Task<RepositoryAction> {
        // Whatever else was read of the file meanwhile, the answer holds.
        if identity.worktree != self.descriptor.worktree
            || self.selected_path() != Some(identity.path.as_path())
            || self.departed.as_ref().is_none_or(|departed| {
                !matches!(departed.search, Search::Running(_)) || departed.path != identity.path
            })
            || self.diff_basis != *previous
        {
            return Task::none();
        }
        // A followed commit is still what the pane compares while the file is
        // open to edit.
        let stays = self.shows_diff() || previous.is_immutable();
        if result.is_err() && stays {
            // That says nothing about the change, so its rows stay.
            if previous.is_immutable()
                && let Some(followed) = &mut self.followed
            {
                followed.head = None;
                if followed.failures < MAX_SEARCH_RETRIES {
                    // The next lists try again before the pane says so.
                    followed.failures += 1;
                    self.departed = None;
                    return Task::none();
                }
            }
            if let Some(departed) = &mut self.departed {
                departed.search = Search::Failed {
                    retry_at: Instant::now() + SEARCH_RETRY,
                };
            }
            return Task::none();
        }
        let Some(Departed { old_path, head, .. }) = self.departed.take() else {
            return Task::none();
        };
        let Some(subject) = self.subject_file() else {
            return Task::none();
        };
        let found = match &result {
            // The list says when the file has other changes than were read.
            Ok(ResolvedBasis::Ready(basis)) if self.file_has_basis(&subject, basis) => Some(basis),
            _ => None,
        };
        // Nothing holds the change now, but `HEAD` may only be passing by, as
        // in a rebase. The rows stay, and the next `HEAD` is searched too.
        let gone = previous.is_immutable() && found.is_none();
        if gone || found == Some(previous) {
            if let Some(followed) = &mut self.followed {
                followed.head = head;
                followed.failures = 0;
                followed.gone = gone;
            }
            // `HEAD` may have moved on while it was searched.
            return self.refresh_head_basis(identity.card);
        }
        if found.is_none()
            && head != self.list_head.clone().flatten()
            && let Some(search) = self.find_committed_change(identity.card, old_path.clone())
        {
            // The change may be in what `HEAD` has moved to meanwhile.
            return search;
        }
        match result {
            Ok(ResolvedBasis::Ready(basis)) if stays => {
                self.go_over_to(basis, old_path);
                if let Some(followed) = &mut self.followed {
                    followed.head = head;
                }
            }
            _ if self.shows_diff() && !subject.changed() => self.lose_change(old_path),
            _ => self.leave_emptied_comparison(&subject),
        }
        let load = self.ensure_current_diff(identity.card);
        Task::batch([load, self.restore_visible_scroll()])
    }

    /// Says that the change on screen is gone rather than showing it as if it
    /// were still there.
    fn lose_change(&mut self, old_path: Option<PathBuf>) {
        let Some(path) = self.selected_path().map(Path::to_path_buf) else {
            return;
        };
        self.stale_diff = None;
        self.departed = Some(Departed {
            path,
            basis: self.diff_basis.clone(),
            old_path,
            search: Search::Nothing,
            head: None,
            unchecked: false,
        });
    }

    /// What the comparison on screen was before it had no change left.
    fn emptied_model(&self) -> Option<&Arc<DiffModel>> {
        self.emptied
            .as_ref()
            .filter(|emptied| {
                emptied.basis == self.diff_basis
                    && self.selected_path() == Some(emptied.path.as_path())
            })
            .map(|emptied| &emptied.model)
    }

    /// Whether the rows are of the open buffer and have no change left, since
    /// it was reverted or undone there. The text it was compared with is still
    /// the same then, where a commit of the change puts the change in it.
    fn shows_change_taken_back(&self) -> bool {
        self.shows_diff()
            && self.editable_working_tree()
            && self.diff_model().is_some_and(|model| {
                model.before == model.after
                    && model.absent == [false; 2]
                    && model.executable[0] == model.executable[1]
                    && self
                        .emptied_model()
                        .is_none_or(|emptied| emptied.before == model.before)
                    && self.editor_text().is_some_and(|text| *text == *model.after)
            })
    }

    /// The change on screen, once Git no longer lists it.
    fn departed_change(&self) -> Option<&Departed> {
        self.departed.as_ref().filter(|departed| {
            self.shows_diff()
                && departed.basis == self.diff_basis
                && self.selected_path() == Some(departed.path.as_path())
        })
    }

    /// Whether the change on screen is being looked for in what is committed.
    pub(super) fn finds_change(&self) -> bool {
        self.departed_change()
            .is_some_and(|departed| matches!(departed.search, Search::Running(_)))
    }

    /// Whether the change that was on screen is neither in the worktree nor
    /// committed.
    pub(super) fn lost_change(&self) -> bool {
        self.departed_change()
            .is_some_and(|departed| matches!(departed.search, Search::Nothing))
    }

    /// Whether the change that was on screen is gone, and a step in the open
    /// buffer's history would show there again.
    fn lost_working_change(&self) -> bool {
        self.lost_change() && self.editable_working_tree()
    }

    /// Whether Git couldn't be asked where the change on screen went, also
    /// while it is asked again.
    pub fn search_failed(&self) -> bool {
        self.departed_change()
            .is_some_and(|departed| match departed.search {
                Search::Failed { .. } => true,
                Search::Running(_) => departed.unchecked,
                Search::Nothing => false,
            })
    }

    /// How long until the change on screen may be looked for again after Git
    /// couldn't be asked. `None` when that isn't owed.
    pub fn search_wait(&self) -> Option<Duration> {
        // A commit is only looked for in the history of a `HEAD`.
        if self.diff_basis.is_immutable() && !matches!(self.list_head, Some(Some(_))) {
            return None;
        }
        match self.departed_change() {
            Some(departed) => match departed.search {
                Search::Failed { retry_at } => {
                    Some(retry_at.saturating_duration_since(Instant::now()))
                }
                Search::Running(_) | Search::Nothing => None,
            },
            None => self
                .followed()
                .filter(|followed| {
                    self.shows_diff() && followed.failures > 0 && followed.head.is_none()
                })
                .map(|_| Duration::ZERO),
        }
    }

    /// Whether to look again for the change on screen though nothing moved
    /// since Git couldn't be asked.
    pub(super) fn search_due(&self) -> bool {
        self.departed_change().is_some_and(|departed| {
            matches!(departed.search, Search::Failed { retry_at } if Instant::now() >= retry_at)
        })
    }

    /// Looks for the change on screen where `HEAD` is now, or again after Git
    /// couldn't be asked. Does nothing while neither is owed.
    pub fn recheck_change(&mut self, card: CardId) -> Task<RepositoryAction> {
        let rebase = self.refresh_head_basis(card);
        if self.search_due() {
            Task::batch([rebase, self.refresh_selected_status(card)])
        } else {
            rebase
        }
    }

    /// The comparison this pane went over to by itself, while it shows it.
    pub(super) fn followed(&self) -> Option<&Followed> {
        self.followed.as_ref().filter(|followed| {
            followed.basis == self.diff_basis
                && self.selected_path() == Some(followed.path.as_path())
        })
    }

    /// Whether the commit the pane followed the change to is no longer in
    /// `HEAD`'s history, and nothing else holds the change.
    pub fn followed_commit_is_gone(&self) -> bool {
        self.followed().is_some_and(|followed| followed.gone)
    }

    /// The comparison the file was opened as. The pane shows another once an
    /// agent has staged or committed the change being read; stepping goes on
    /// through the list it came from.
    pub fn reviewed_basis(&self) -> &DiffBasis {
        self.followed()
            .map_or(&self.diff_basis, |followed| &followed.reviewed)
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

    /// Drains buffer edits made since the last call, independent of whether
    /// an LSP document is currently attached.
    ///
    /// Returns `None` when the buffer was not edited, `Some(edits)` (non-empty)
    /// when every edit was tracked as exact scalar ranges, and `Some(Vec::new())`
    /// when an edit could not be described as exact ranges.
    #[must_use]
    pub fn take_buffer_edits(&mut self) -> Option<Vec<LspTextEdit>> {
        match std::mem::take(&mut self.buffer_edits) {
            BufferEdits::None => None,
            BufferEdits::Exact(edits) => Some(edits),
            BufferEdits::Inexact => Some(Vec::new()),
        }
    }

    pub(super) fn record_buffer_edit(&mut self, edit: Option<LspTextEdit>) {
        match (&mut self.buffer_edits, edit) {
            (BufferEdits::Inexact, _) => {}
            (slot, None) => *slot = BufferEdits::Inexact,
            (BufferEdits::None, Some(edit)) => self.buffer_edits = BufferEdits::Exact(vec![edit]),
            (BufferEdits::Exact(edits), Some(edit)) => edits.push(edit),
        }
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

    /// The text of 0-based `line` in the open editable buffer, without its
    /// trailing line ending.
    #[must_use]
    pub fn line_text(&self, line: usize) -> Option<String> {
        let DocumentState::Editable(document) = &self.document else {
            return None;
        };
        document.content.with_line(line, |text, _| text.to_owned())
    }

    /// Whether the editor is currently showing a transient language-server
    /// popup (completions, symbol hover, or diagnostic hover).
    #[must_use]
    pub fn has_editor_results(&self) -> bool {
        !self.language.completions.is_empty()
            || self.language.refactor.is_some()
            || !self.language.hover_items().is_empty()
            || self.language.hover_diagnostic.is_some()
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
        self.language.completion_epoch = CompletionEpoch::new();
        self.language.completions = items.into_iter().map(Arc::new).collect();
        self.language.close_refactor();
        self.language.hide_hover();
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
        self.language.context_menu_at = None;
    }

    /// Clears any recorded right-click anchor for the editor context menu.
    pub fn clear_context_menu_at(&mut self) {
        self.language.context_menu_at = None;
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
        self.language.context_menu_at = None;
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
        let from = self.place();
        let task = self.place_on_line(card, line, column)?;
        self.left(from);
        Some(task)
    }

    /// [`Self::go_to_line`], where opening the file was the jump.
    pub(super) fn place_on_line(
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
        let from = self.place();
        let task = self.arrive_at(card, at)?;
        self.left(from);
        Ok(task)
    }

    /// [`Self::reveal_position`], where opening the file was the jump and
    /// this is only its landing.
    pub fn arrive_at(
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

    /// Whether showing a line of the buffer has to wait for a save or for a
    /// comparison with the file on disk.
    pub fn jump_waits(&self) -> bool {
        self.current_disk_comparison().is_some()
            || (!self.editable_surface_visible() && self.is_saving())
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
        if self.jump_waits() {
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
        self.language.context_menu_at = None;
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
    /// buffer in Edit, the rendered document in Preview, the comparison's
    /// text in Diff.
    #[must_use]
    pub fn content_focus_target(&self, card: CardId) -> Option<widget::Id> {
        self.editor_focus_target(card)
            .or_else(|| self.preview_arrival_target(card))
            .or_else(|| {
                let diff = self.diff_focus_target(card)?;
                Some(if self.find_open {
                    find_focus_id(card)
                } else {
                    diff
                })
            })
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

    /// Whether an editable text document is currently loaded, without copying
    /// the buffer text.
    pub fn has_editable_document(&self) -> bool {
        matches!(self.document, DocumentState::Editable(_))
    }

    /// Whether an editable document's rendered preview is on screen, which
    /// Find then searches in place of the buffer. A diagram file's preview
    /// is a picture, with no text to search.
    pub fn preview_surface_visible(&self) -> bool {
        let DocumentState::Editable(document) = &self.document else {
            return false;
        };
        self.source_surface == SourceSurface::Editor
            && self.markdown_mode == MarkdownMode::Preview
            && self.current_disk_comparison().is_none()
            && !preview::standalone(&document.path)
    }

    /// Whether Find has text on screen to search: the buffer, its rendered
    /// preview, or a comparison. A shell disables its Find command otherwise.
    #[must_use]
    pub fn find_available(&self) -> bool {
        self.editable_surface_visible()
            || self.preview_surface_visible()
            || self.diff_text_visible()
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

    /// Whether the find strip is on screen: open over text it can search, or
    /// over a review's next file while that is read. Over a binary file it is
    /// open but not shown, for the file after it.
    pub fn find_is_shown(&self) -> bool {
        self.find_open && (self.committed_diff_loading() || self.find_available())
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
        if !self.find_available() && !self.find_is_shown() {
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
        if self.diff_text_visible() {
            self.open_diff_find();
            self.find_open = true;
            self.set_search_mode(true);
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
        self.diff_find = Default::default();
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
        // Over the preview or a comparison, the buffer is not what Find
        // searches; Edit searches it again on the way back.
        if self.preview_surface_visible() || self.diff_text_visible() {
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
            self.find_index = if self.find_total == 0 {
                0
            } else {
                occurrence % self.find_total
            };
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
        self.language.context_menu_at = None;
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
            let track_lsp = self.pending_lsp_change.is_some();
            for protocol in protocols {
                self.record_buffer_edit(protocol.clone());
                if track_lsp {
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
        if self.diff_text_visible() {
            self.step_diff_find(forward);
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
    /// [`crate::lsp::LspCompletionEdit::new_text`], so the text is right — and its tab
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
            // Servers write LF whatever the file does.
            let new_text =
                document.with_buffer_endings(edit.range.start.line as usize, &edit.new_text);
            edits.push((span, new_text, edit.range));
        }
        let (primary, chosen_len) = (edits[0].0.clone(), edits[0].1.len());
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
        let caret = primary.start + chosen_len + inserted - removed;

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
                .map(|(span, new_text, _)| (span.clone(), new_text.as_ref())),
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
                    new_text: new_text.as_ref().to_owned(),
                }));
            self.lsp_intents.push(LspIntent::Change {
                version,
                text: LspChangeText::Snapshot(document.content.text_snapshot()),
            });
        }
        for (_, new_text, range) in edits.iter().rev() {
            self.record_buffer_edit(Some(LspTextEdit {
                range: *range,
                new_text: new_text.as_ref().to_owned(),
            }));
        }
        // The one buffer mutation that does not pass through
        // `push_lsp_change`, because it owns its own version bookkeeping —
        // and therefore the one that has to renew the find count by hand.
        self.refresh_find_matches();
        true
    }

    /// One level of the open buffer's indentation, while it can be edited.
    pub fn editor_indentation(&mut self) -> Option<crate::editor_indent::Indentation> {
        if !self.editable_surface_visible() {
            return None;
        }
        match &mut self.document {
            DocumentState::Editable(document) => Some(document.indentation()),
            _ => None,
        }
    }

    /// Lays the buffer out as its language server answered, as one undo step
    /// that leaves the caret on the text it was on. Reports whether anything
    /// changed.
    pub fn apply_formatting(&mut self, edits: &[LspTextEdit]) -> bool {
        if !self.editable_surface_visible() {
            return false;
        }
        // A keystroke recorded but not yet materialised describes the buffer
        // as it was before this; it has to be said first.
        self.flush_lsp_change();
        let DocumentState::Editable(document) = &mut self.document else {
            return false;
        };
        let text = document.content.text();
        let Some(updated) = with_edits(&text, edits, |line, new_text| {
            // Servers write LF whatever the file does.
            document.with_buffer_endings(line, new_text)
        }) else {
            return false;
        };
        if updated == text {
            return false;
        }
        // Only the lines that differ are edited, however the server put it:
        // some answer with the whole file, others with a change per space.
        let edits = document.carry_text(&updated);
        self.push_lsp_edits(edits);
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
        self.buffer_edits = BufferEdits::None;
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

    /// The listed files, or why they couldn't be listed. `None` until a
    /// first read answers.
    pub fn file_list(&self) -> Option<Result<&[RepositoryFile], &str>> {
        match &self.files {
            FileListState::Loading => None,
            FileListState::Ready(files) => Some(Ok(files.as_slice())),
            FileListState::Failed(error) => Some(Err(error.as_str())),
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
        matches!(
            self.diff_basis,
            DiffBasis::PullRequest { .. } | DiffBasis::PullRequestSince { .. }
        )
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

    /// The image the pane shows, every pixel of it as decoded for display;
    /// not one whose diff is shown instead.
    #[must_use]
    pub fn shown_image(&self) -> Option<&crate::image_surface::TiledImage> {
        match &self.document {
            DocumentState::Image { image, .. } if self.source_surface == SourceSurface::Editor => {
                Some(image)
            }
            _ => None,
        }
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

    /// The fragment, such as `L12`, the document still loading will show.
    #[cfg(any(test, feature = "test-support"))]
    pub fn pending_fragment(&self) -> Option<&str> {
        self.pending_fragment.as_deref()
    }

    /// The current rendered preview vertical scroll offset in logical pixels
    /// when a Markdown document is showing its Preview surface.
    pub fn preview_scroll(&self) -> Option<f32> {
        if !self.preview_surface_visible() {
            return None;
        }
        let offset = self
            .preview_scroll_seen
            .get()
            .unwrap_or(self.viewports.preview);
        (offset.is_finite() && offset > 0.0).then_some(offset)
    }

    /// The current Find query when the Find bar is open, or `None` when closed.
    pub fn find_query(&self) -> Option<&str> {
        self.find_open.then_some(self.find_query.as_str())
    }

    /// Restores an open Find bar with `query` without moving the caret,
    /// selection, editor scroll, or preview scroll, and without stealing
    /// keyboard focus from the document.
    pub fn restore_find(&mut self, card: CardId, query: String) -> Task<RepositoryAction> {
        if !self.find_available() {
            return Task::none();
        }
        self.find_open = true;
        self.replace_open = false;
        self.find_query = query;
        self.find_error = None;
        self.find_index = 0;
        self.find_selection = None;
        self.find_selection_revision = None;
        self.set_search_mode(true);
        self.find_origin = None;
        self.find_origin_past_empty = false;
        self.find_select_on_finish = false;
        self.find_selection_candidate = self.current_selection_scope();
        if self.preview_surface_visible() {
            if let DocumentState::Editable(document) = &self.document {
                let style = crate::design::markdown_settings(
                    &cosmic::theme::active(),
                    self.editor_font_size,
                )
                .style;
                let _ = self.preview_find.sync(
                    document.preview_generation,
                    &document.markdown_items,
                    style,
                    &self.find_query,
                    self.find_options,
                );
            }
            self.preview_find_reveal = preview_find::Reveal::Nothing;
            return Task::none();
        }
        self.count_find_from_caret();
        self.find_task(card)
    }

    /// Counts the matches in the buffer and says which the caret is at,
    /// without moving it.
    pub(super) fn count_find_from_caret(&mut self) {
        if let Some((start, _)) = self.caret_range() {
            self.find_origin = Some((start.line, start.column));
        }
        self.refresh_find_matches();
        if self.find_cache.as_ref() == self.wanted_find().as_ref() {
            if !self.find_matches.is_empty() {
                self.find_index = self.occurrence_from_caret() % self.find_matches.len();
            }
            self.find_origin = None;
        }
    }

    /// Opens Markdown Preview for the current document scrolled to `scroll`
    /// logical pixels (clamped to finite non-negative values). If async
    /// Mermaid diagrams are still rendering, remembers `scroll` so layout
    /// growth does not leave the viewport clamped short.
    pub fn preview_at(&mut self, card: CardId, scroll: f32) -> Task<RepositoryAction> {
        let DocumentState::Editable(document) = &mut self.document else {
            return Task::none();
        };
        document.sync_language();
        if !document.has_preview() {
            return Task::none();
        }
        document.sync_markdown(self.syntax_theme);
        let target = if scroll.is_finite() && scroll > 0.0 {
            scroll
        } else {
            0.0
        };
        self.set_surface_mode(SourceSurface::Editor, MarkdownMode::Preview);
        self.viewports.preview = target;
        self.preview_scroll_seen.set(None);
        self.preview_user_scrolled.set(false);
        let diagrams = self.diagram_task(card);
        let has_pending_diagrams = matches!(
            &self.document,
            DocumentState::Editable(document) if document.diagram_pending.is_some()
        );
        self.pending_preview_scroll = (target > 0.0 && has_pending_diagrams).then_some(target);
        Task::batch([
            diagrams,
            iced::widget::scrollable::scroll_to(
                self.preview_scroll_id.clone(),
                iced::widget::scrollable::AbsoluteOffset {
                    x: None,
                    y: Some(target),
                },
            ),
        ])
    }

    pub fn preview_fragment(&mut self, card: CardId, fragment: &str) -> Task<RepositoryAction> {
        if matches!(self.document, DocumentState::Loading { .. }) {
            self.pending_fragment = Some(fragment.to_owned());
            return Task::none();
        }
        let from = self.place();
        let task = self.show_fragment(card, fragment);
        self.left(from);
        task
    }

    /// Shows the line or heading `fragment` names in the open file.
    pub(super) fn show_fragment(&mut self, card: CardId, fragment: &str) -> Task<RepositoryAction> {
        if let Some((line, column)) = crate::document_link::line_fragment(fragment) {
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
        if fragment.is_empty() {
            return self.preview_at(card, 0.0);
        }
        let DocumentState::Editable(document) = &mut self.document else {
            return Task::none();
        };
        document.sync_language();
        if !document.has_preview() {
            return Task::none();
        }
        document.sync_markdown(self.syntax_theme);
        let was_preview = self.source_surface == SourceSurface::Editor
            && self.markdown_mode == MarkdownMode::Preview;
        let target_heading =
            crate::markdown_links::heading_index(&document.markdown_items, fragment);
        self.set_surface_mode(SourceSurface::Editor, MarkdownMode::Preview);
        let scroll = match target_heading {
            Some(index) => {
                if !was_preview {
                    // Coming from Edit or Diff mounts Preview at y = 0; clear
                    // any stale retained offset so jumping to a heading at y = 0
                    // reports 0 while TrackScroll::operate records non-zero jumps.
                    self.viewports.preview = 0.0;
                    self.preview_scroll_seen.set(None);
                }
                self.preview_user_scrolled.set(false);
                self.pending_preview_scroll = None;
                crate::markdown_links::scroll_to_heading(
                    self.preview_scroll_id.clone(),
                    crate::markdown_links::heading_id(card, index),
                )
            }
            None if !was_preview => self.restore_visible_scroll(),
            None => Task::none(),
        };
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
        if self.mutation_refresh_pending
            || self.blocks_navigation()
            || !self.subject_has_changes(!stage)
        {
            return None;
        }
        self.subject_selection(stage)
    }

    /// Whether the open file's comparison is on screen as the file is now, or
    /// why there is none: not one on its way, one kept on screen until its
    /// successor is read, or one that has yet to be chosen. Behind what is
    /// being typed it lags for a moment, which the person wrote themselves.
    pub fn shows_comparison(&self) -> bool {
        // The file has changed on disk, and is being read.
        let behind = self.document_reading
            || self.document_reload_pending
                && (self.document_watch.is_some() || !self.host.is_local());
        self.shows_diff()
            && !behind
            && self.basis_resolution.is_none()
            && (self.working_diff_failure().is_some()
                || matches!(
                    self.diff_state(&self.diff_basis),
                    Some(DiffState::Ready(..))
                ) && (!self.editable_working_diff()
                    || self.is_dirty()
                    || self.working_model_current()))
    }

    /// Whether the person has yet to choose what to compare with, or that
    /// comparison is not to be had.
    pub fn resolves_comparison(&self) -> bool {
        self.basis_resolution.is_some()
    }

    /// Keeps the open file on the comparison it shows once staging leaves
    /// nothing in it. Going over to the other one would put the opposite
    /// action where the person has just pressed.
    pub fn keep_comparison(&mut self) {
        self.kept_comparison = self
            .selected
            .as_ref()
            .map(|file| (file.path.clone(), self.diff_basis.clone()));
    }

    /// Whether the comparison on screen is the one kept for this file, which
    /// still has changes on the other side of the index.
    fn keeps_comparison(&self) -> bool {
        self.subject_file().is_some_and(|file| file.changed()) && self.kept_comparison_is_shown()
    }

    fn kept_comparison_is_shown(&self) -> bool {
        self.kept_comparison
            .as_ref()
            .zip(self.selected.as_ref())
            .is_some_and(|((path, basis), file)| *path == file.path && *basis == self.diff_basis)
    }

    /// How many other files have changes that aren't staged.
    pub(super) fn others_unstaged(&self) -> usize {
        let FileListState::Ready(files) = &self.files else {
            return 0;
        };
        let open = self.selected.as_ref().map(|file| &file.path);
        files
            .iter()
            .filter(|file| file.unstaged && Some(&file.path) != open)
            .count()
    }

    /// Whether the file the buffer is has staged (`staged`) or unstaged
    /// changes, whatever is keeping them from being staged just now.
    pub fn subject_has_changes(&self, staged: bool) -> bool {
        self.subject_file()
            .is_some_and(|file| if staged { file.staged } else { file.unstaged })
    }

    /// What staging (`stage`) or unstaging the file the buffer is names,
    /// whether or not it can be staged just now: for a save that is about to
    /// give the file the changes it stages.
    pub fn subject_selection(&self, stage: bool) -> Option<crate::repository::PathSelection> {
        use crate::repository::{PathSelection, RepoPath};
        let file = self.subject_file()?;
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
                // Reverting edits the buffer, so it needs one. While the
                // comparison is read again it is offered as staging is, and
                // refused for the same reason.
                revert: matches!(self.document, DocumentState::Editable(_))
                    && self
                        .diff_model()
                        .is_some_and(|model| !model.changes_existence()),
            },
            DiffBasis::HeadToIndex => HunkOffers {
                stage: Some(false),
                revert: false,
            },
            _ => HunkOffers::default(),
        }
    }

    /// Records that a Git mutation of this worktree was admitted. Hunk
    /// actions stand down until the host reports it finished and the refresh
    /// after it lands: reverting a hunk the mutation is staging would
    /// otherwise leave the index and the file disagreeing.
    pub fn index_mutation_started(&mut self) {
        self.index_mutation_in_flight = true;
        self.expect_index_change();
    }

    /// Records that the admitted Git mutation finished, whatever it did. The
    /// host follows this with [`Self::refresh_after_mutation`].
    pub fn index_mutation_finished(&mut self) {
        self.index_mutation_in_flight = false;
    }

    /// Whether the comparison on screen describes the buffer as it is now.
    /// A live comparison lags typing by its debounce; a hunk taken from a
    /// superseded one would name lines that have since moved.
    pub(super) fn hunks_current(&self) -> bool {
        !self.index_mutation_in_flight
            && !self.mutation_refresh_pending
            && self.current_diff_model().is_some()
            && (!self.editable_working_diff() || self.working_model_current())
    }

    /// Whether no single change can be taken from the comparison on screen,
    /// because it ignores whitespace and an exact one has other hunks.
    pub(super) fn hunks_withheld(&self) -> bool {
        self.diff_model()
            .is_some_and(|model| !model.has_exact_hunks())
    }

    /// Why the changes on screen can't be staged or unstaged from here, and
    /// how to go on: the pane went over to them once those being read were
    /// staged or unstaged, and a press meant to do that must not undo it.
    pub fn followed_refusal(&self) -> Option<&'static str> {
        if self.reviewed_basis() == &self.diff_basis {
            return None;
        }
        let file = self.subject_file();
        match self.diff_basis {
            DiffBasis::HeadToIndex | DiffBasis::IndexToWorktree
                if file.as_ref().is_some_and(|file| file.conflicted) =>
            {
                Some("This file has conflicts now. To mark it resolved, open it from Conflicts")
            }
            DiffBasis::HeadToIndex => {
                Some("These changes are staged now. To unstage them, open the file from Staged")
            }
            DiffBasis::IndexToWorktree
                if file
                    .as_ref()
                    .is_some_and(|file| file.status.as_deref() == Some("??")) =>
            {
                Some("This file isn’t staged now. To stage it, open it from Untracked")
            }
            DiffBasis::IndexToWorktree => {
                Some("These changes aren’t staged now. To stage them, open the file from Unstaged")
            }
            _ => None,
        }
    }

    /// Why a single change or some of its lines can't be staged, or unstaged
    /// when `stage` is false, from the comparison on screen just now.
    pub(super) fn hunk_stage_refusal(&self, stage: bool) -> Option<&'static str> {
        self.followed_refusal()
            .or(self.hunks_withheld().then_some(if stage {
                "Show whitespace to stage part of the file"
            } else {
                "Show whitespace to unstage part of the file"
            }))
            .or_else(|| {
                if self.is_saving() {
                    Some("The file is being saved")
                } else if self.is_dirty() {
                    Some("Save the file first")
                } else if self.blocks_navigation() {
                    Some("Resolve the file’s save problem first")
                } else {
                    self.hunks_behind()
                }
            })
    }

    /// Why a single change or some of its lines can't be reverted from the
    /// comparison on screen just now.
    pub(super) fn hunk_revert_refusal(&self) -> Option<&'static str> {
        if self.hunks_withheld() {
            Some("Show whitespace to revert part of the file")
        } else if self.is_saving() {
            Some("The file is being saved")
        } else {
            self.hunks_behind()
        }
    }

    /// What the comparison on screen waits for before its hunks can be used.
    fn hunks_behind(&self) -> Option<&'static str> {
        if self.index_mutation_in_flight {
            Some("Waiting for Git to finish the last change")
        } else {
            (!self.hunks_current()).then_some(STILL_READING)
        }
    }

    pub(super) fn can_revert_hunks(&self) -> bool {
        self.hunk_offers().revert && self.hunk_revert_refusal().is_none()
    }

    pub(super) fn can_stage_hunks(&self) -> bool {
        self.hunk_offers()
            .stage
            .is_some_and(|stage| self.hunk_stage_refusal(stage).is_none())
    }

    /// What staging (`stage`) or unstaging `hunk` of the comparison on
    /// screen asks Git to do, or `None` when it cannot be done now.
    ///
    /// A file that one side lacks is a single hunk that creates or deletes
    /// it, which the whole-file action already records with the right mode
    /// and filters; every other hunk is a patch applied to the index alone.
    pub fn hunk_staging(&self, hunk: &HunkRef, stage: bool) -> Option<HunkStaging> {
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
        let hunks = model.hunk_patch(index, patch_target(stage))?;
        self.index_patch(model, hunks, stage)
    }

    /// What staging (`stage`) or unstaging only the changes among `lines` asks
    /// Git to do, or `None` when it cannot be done now.
    pub fn line_staging(&self, lines: &LinesRef, stage: bool) -> Option<HunkStaging> {
        if self.hunk_offers().stage != Some(stage) {
            return None;
        }
        self.staged_lines(&lines.of(self.current_diff_model()?)?, stage)
            .ok()
    }

    /// [`Self::line_staging`] of lines of the comparison on screen, or why
    /// they can't be staged.
    pub(super) fn staged_lines(
        &self,
        lines: &super::diff_quote::Lines<'_>,
        stage: bool,
    ) -> Result<HunkStaging, &'static str> {
        if let Some(refusal) = self.hunk_stage_refusal(stage) {
            return Err(refusal);
        }
        let model = self.current_diff_model().ok_or(STILL_READING)?;
        if model.changes_existence() {
            if lines.takes_every_change() {
                return self
                    .selected_staging_selection(stage)
                    .map(HunkStaging::File)
                    .ok_or(STILL_READING);
            }
            // Only a new file that is in the index has lines to give back.
            if stage || model.absent[1] {
                return Err(if model.absent[1] {
                    "A deleted file can only be staged or unstaged whole"
                } else {
                    "A new file can only be staged whole"
                });
            }
        }
        let hunks = lines.hunks(patch_target(stage))?;
        self.index_patch(model, hunks, stage).ok_or(STILL_READING)
    }

    /// `hunks` for the index `model` shows: as its old side when staging, and
    /// as its new side when unstaging. Staged lines come from the working file.
    fn index_patch(&self, model: &DiffModel, hunks: String, stage: bool) -> Option<HunkStaging> {
        use crate::repository::{IndexPatchRequest, RepoPath};
        let index = if stage { &model.before } else { &model.after };
        Some(HunkStaging::Patch(IndexPatchRequest {
            worktree: self.descriptor.worktree.clone(),
            path: RepoPath::parse(self.diff_pathspec()?.as_os_str()).ok()?,
            index: index.to_string(),
            hunks,
            worktree_text: stage.then(|| model.after.to_string()),
        }))
    }

    /// The conflict on screen, once it is the open file's as last read and
    /// not one that is being read again.
    fn shown_conflict(&self) -> Option<&Conflict> {
        match self.diff_state(&self.diff_basis)? {
            DiffState::Ready(
                RenderedDiff::NoText(DiffContent::Unmerged {
                    conflict: Some(conflict),
                    ..
                }),
                _,
            ) if !self.index_mutation_in_flight
                && !self.mutation_refresh_pending
                && !self.blocks_navigation() =>
            {
                Some(conflict)
            }
            _ => None,
        }
    }

    pub(super) fn can_resolve_conflict(&self) -> bool {
        self.shown_conflict().is_some()
    }

    /// What keeping one side of the conflict that was `shown` asks Git to do,
    /// or `None` when that is no longer the conflict on screen.
    pub fn conflict_resolution(
        &self,
        shown: &ShownConflict,
        keep: ConflictSide,
    ) -> Option<ResolveConflictRequest> {
        let conflict = self.shown_conflict()?;
        if conflict.shown != *shown {
            return None;
        }
        Some(ResolveConflictRequest {
            worktree: self.descriptor.worktree.clone(),
            path: RepoPath::parse(self.diff_pathspec()?.as_os_str()).ok()?,
            shown: shown.clone(),
            keep,
        })
    }

    pub(super) fn revert_hunk(&mut self, card: CardId, hunk: &HunkRef) -> Task<RepositoryAction> {
        if !self.can_revert_hunks() {
            return Task::none();
        }
        let reversal = self.current_diff_model().and_then(|model| {
            let (span, restored) = model.hunk_reversal(model.hunk_index(hunk)?)?;
            Some((span, restored.to_owned()))
        });
        reversal.map_or_else(Task::none, |(span, restored)| {
            let what = change_at(&hunk.hunk);
            self.revert(card, span, &restored, what, None)
        })
    }

    /// Takes only the changes among `lines` out of the buffer, as one edit.
    pub(super) fn revert_lines(
        &mut self,
        card: CardId,
        lines: &LinesRef,
    ) -> Task<RepositoryAction> {
        if !self.can_revert_hunks() {
            return Task::none();
        }
        let reversal = self.current_diff_model().and_then(|model| {
            let lines = lines.of(model)?;
            // Named as the menu names them.
            let what = match lines.change() {
                Some((index, true)) => change_at(&model.hunks[index]),
                _ => lines.count()?,
            };
            Some((self.reverted_lines(&lines).ok()?, what))
        });
        reversal.map_or_else(Task::none, |((span, restored), what)| {
            self.revert(card, span, &restored, what, Some(lines.clone()))
        })
    }

    /// The edit that takes the changes among `lines` out of the buffer, or why
    /// there is none.
    pub(super) fn reverted_lines(
        &self,
        lines: &super::diff_quote::Lines<'_>,
    ) -> Result<(Range<usize>, String), &'static str> {
        match self.hunk_revert_refusal() {
            Some(refusal) => Err(refusal),
            None => lines.reversal(),
        }
    }

    /// Replaces `span` of the comparison's new side, which is the buffer's
    /// text while the comparison is current. `what` names what that reverts.
    fn revert(
        &mut self,
        card: CardId,
        span: Range<usize>,
        restored: &str,
        what: String,
        lines: Option<LinesRef>,
    ) -> Task<RepositoryAction> {
        // Git may store a file with other line endings than it checks it out
        // with, so where all of them differ, a revert keeps the buffer's. It
        // takes the old ones where they are all there is to revert.
        let replaced = self
            .current_diff_model()
            .filter(|model| model.converts_endings())
            .and_then(|model| model.after.get(span.clone()))
            .map(str::to_owned);
        let DocumentState::Editable(document) = &mut self.document else {
            return Task::none();
        };
        let start = caret_for_offset(&document.content, span.start);
        let end = caret_for_offset(&document.content, span.end);
        let kept = replaced.and_then(|replaced| {
            Some(document.with_buffer_endings(start.line, restored))
                .filter(|kept| **kept != *replaced)
        });
        self.language
            .retire_completions(&mut self.completion_intent);
        let restored = kept.as_deref().unwrap_or(restored);
        if let Applied::Changed(protocol) = document.restore(start, end, restored) {
            self.push_lsp_change(protocol);
            self.reverted = Some(what);
            self.expect_revert(lines);
        }
        Task::batch([self.markdown_task(card), self.working_diff_task(card)])
    }

    /// What was reverted since this was last asked, as in "the change at line
    /// 3" or "2 added lines", for the host to say that it was.
    pub fn take_reverted(&mut self) -> Option<String> {
        self.reverted.take()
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
        self.record_buffer_edit(edit.clone());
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

    /// Whether the comparison on screen is of the open buffer, whose history
    /// has a step for Undo, or for Redo (`redo`), to take there. Any other
    /// comparison would not show what the step changed.
    pub fn steps_history_in_diff(&self, redo: bool) -> bool {
        let DocumentState::Editable(document) = &self.document else {
            return false;
        };
        let has_step = if redo {
            document.history.can_redo()
        } else {
            document.history.can_undo()
        };
        has_step
            && self.shows_diff()
            && (self.editable_working_diff() || self.lost_working_change())
            && self.current_disk_comparison().is_none()
    }

    /// Undoes or redoes one step in the open buffer.
    pub(super) fn step_history(&mut self, card: CardId, redo: bool) -> Task<RepositoryAction> {
        // A history step edits the mounted source buffer, including while Find is open.
        if self.source_surface != SourceSurface::Editor && !self.steps_history_in_diff(redo) {
            return Task::none();
        }
        let DocumentState::Editable(document) = &mut self.document else {
            return Task::none();
        };
        let Some(edits) = document.step_history(redo) else {
            return Task::none();
        };
        self.language.context_menu_at = None;
        self.push_lsp_edits(edits);
        let markdown = self.markdown_task(card);
        if self.shows_diff() {
            return Task::batch([markdown, self.working_diff_task(card)]);
        }
        // Undo from the context menu leaves the keyboard on the menu; the
        // restored caret is only visible in a focused buffer.
        Task::batch([markdown, self.focus_editor(card)])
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
        self.buffer_edits = BufferEdits::None;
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
        self.pending_reviewed_line = None;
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
        if self.mutation_refresh_pending {
            return None;
        }
        let DocumentState::Editable(document) = &self.document else {
            return None;
        };
        let baseline = if self.editable_working_diff() {
            self.working_baseline()?
        } else {
            self.clean_baseline()?
        };
        Some((self.generation, document.revision, Arc::clone(baseline)))
    }

    /// The text a clean file's typed lines are marked against, while Git has
    /// given no comparison of it.
    fn clean_baseline(&self) -> Option<&Arc<str>> {
        let (path, text) = self.working_diff.clean_baseline.as_ref()?;
        let DocumentState::Editable(document) = &self.document else {
            return None;
        };
        (*path == document.path
            && (self.source_surface == SourceSurface::Editor || self.lost_working_change())
            && self.basis_resolution.is_none()
            && !self.diff_basis.is_immutable())
        .then_some(text)
    }

    /// Keeps what the index holds of a clean file from its first unsaved edit
    /// until Git compares the file, which it does once a save has changed it.
    /// The buffer's saved text is that only until the save.
    fn track_clean_baseline(&mut self) {
        let kept = self.working_diff.clean_baseline.is_some();
        let DocumentState::Editable(document) = &self.document else {
            self.working_diff.clean_baseline = None;
            return;
        };
        if !kept && !document.dirty {
            return;
        }
        let compared = matches!(
            self.diff_state(&DiffBasis::IndexToWorktree),
            Some(DiffState::Ready(..))
        );
        let clean = self
            .subject_file()
            .is_some_and(|file| !file.changed() && !file.directory);
        if compared || self.directory_only || (clean && !document.dirty) {
            self.working_diff.clean_baseline = None;
            return;
        }
        if !clean
            || self
                .working_diff
                .clean_baseline
                .as_ref()
                .is_some_and(|(path, _)| *path == document.path)
        {
            return;
        }
        self.working_diff.clean_baseline = None;
        let generations = (self.generation, self.file_list_generation);
        if self.working_diff.without_clean_baseline == Some(generations) {
            return;
        }
        // Git lists every file it tracks. One it ignores, or a pane that
        // reads no list, has no index text to compare with.
        if self
            .file(&document.source)
            .is_some_and(|file| !file.changed() && !file.directory)
        {
            self.working_diff.clean_baseline =
                Some((document.path.clone(), document.saved_text.as_str().into()));
        } else if matches!(self.files, FileListState::Ready(_)) {
            self.working_diff.without_clean_baseline = Some(generations);
        }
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

    /// Takes the comparison Git read for the live one when the buffer holds
    /// what Git read, as it does when a file has just been opened: comparing
    /// it again would give the same rows.
    fn adopt_saved_comparison(&mut self) {
        let Some(wanted) = self.wanted_working_diff() else {
            return;
        };
        let (
            DocumentState::Editable(document),
            Some(DiffState::Ready(RenderedDiff::Text { model, .. }, _)),
        ) = (&self.document, self.diff_state(&DiffBasis::IndexToWorktree))
        else {
            return;
        };
        if document.dirty || *model.after != *document.saved_text {
            return;
        }
        self.working_diff.additions = self.editor_lines(added_source_lines(model));
        self.working_diff.applied = Some(wanted.clone());
        self.working_diff.gutter_applied = Some(wanted);
        self.working_diff.presentation = self.diff_presentation;
        if self.source_surface == SourceSurface::Diff {
            self.settle_pending_diff_source();
        }
    }

    /// The buffer's own lines for `source` ones, which a bare carriage return
    /// splits.
    fn editor_lines(&self, source: Vec<usize>) -> Vec<usize> {
        let DocumentState::Editable(document) = &self.document else {
            return source;
        };
        let lines = document.content.source_line_ranges();
        source
            .into_iter()
            .filter_map(|line| lines.get(line))
            .cloned()
            .flatten()
            .collect()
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
        wanted.is_some()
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
        self.track_clean_baseline();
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
            self.adopt_saved_comparison();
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
        let ignore_whitespace = self.diff_ignore_whitespace;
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
                    build_working_diff(
                        baseline,
                        after,
                        &source,
                        syntax_theme,
                        font,
                        ignore_whitespace,
                        &cancellation,
                    )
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
                    self.working_diff.additions = self.editor_lines(additions);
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
                    // Saving the buffer keeps the file's mode.
                    model.executable = self
                        .diff_model()
                        .map_or([false; 2], |baseline| baseline.executable);
                    self.working_diff.additions = self.editor_lines(added_source_lines(&model));
                    self.working_diff.applied = completed.clone();
                    self.working_diff.gutter_applied = completed;
                    self.working_diff.presentation = self.diff_presentation;
                    self.working_diff.error = None;
                    self.set_diff_state(
                        DiffBasis::IndexToWorktree,
                        DiffState::ready(RenderedDiff::Text {
                            model: Arc::new(model),
                            old_label: "Index".into(),
                            new_label: "Working buffer".into(),
                        }),
                    );
                    if self.lost_change() {
                        // Undo brought it back.
                        self.departed = None;
                    }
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
                self.file_has_basis(&file, &self.diff_basis)
                    || self.basis_resolution.is_some()
                    || self.keeps_comparison()
                    || self.departed_change().is_some()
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

    /// Whether a comment that shows above every file shows above this one.
    pub fn comment_room(&self) -> CommentRoom {
        if self.selected.is_none() {
            return CommentRoom::Elsewhere;
        }
        if self.source_surface != SourceSurface::Diff {
            return CommentRoom::Covered;
        }
        if self.working_diff_failure().is_some() {
            return CommentRoom::Failed;
        }
        match &self.basis_resolution {
            Some(BasisResolution::Resolving(_)) => return CommentRoom::Shown,
            Some(
                BasisResolution::NeedsBase(_)
                | BasisResolution::NoCommits
                | BasisResolution::Unavailable(_),
            ) => return CommentRoom::Failed,
            None => {}
        }
        match self.displayed_diff_state() {
            Some(
                DiffState::Loading { .. }
                | DiffState::Ready(RenderedDiff::Text { .. } | RenderedDiff::NoText(_), _),
            ) => CommentRoom::Shown,
            // Nothing is left to compare, or nothing could be.
            None | Some(DiffState::Ready(RenderedDiff::Error(_), _)) => CommentRoom::Failed,
        }
    }

    pub(super) fn can_apply_markdown_mode(&self, preview: bool) -> bool {
        !self.is_saving() && self.offers_markdown_mode(preview)
    }

    /// Whether the open file has the mode at all, which a save or a Reload
    /// of the buffer on screen only holds still rather than takes away: the
    /// toolbar keeps showing the mode the reader is in meanwhile.
    pub(super) fn offers_markdown_mode(&self, preview: bool) -> bool {
        match &self.document {
            DocumentState::Editable(document)
            | DocumentState::Loading {
                predecessor: Some(document),
            } => !preview || document.has_preview(),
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

    /// Why the open file cannot show a comparison with the path it was
    /// renamed from. None can sit beside its buffer, but one being saved is
    /// about to have nothing left to hold it.
    pub fn renamed_comparison_refusal(&self) -> DiffBasisRefusal {
        if self.is_saving() {
            DiffBasisRefusal::Saving
        } else {
            DiffBasisRefusal::Renamed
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

    /// Whether the comparison on screen is read and has no change to step to
    /// after the reader's place, or with `forward` false before it. One that
    /// is still loading may have some.
    pub fn ends_changes(&self, forward: bool) -> bool {
        if !self.shows_diff() || self.is_saving() || self.basis_resolution.is_some() {
            return false;
        }
        match self.diff_state(&self.diff_basis) {
            Some(DiffState::Ready(..)) => {
                self.change_count() == 0
                    || (self.can_navigate_diff() && self.change_target(forward).is_none())
            }
            Some(DiffState::Loading { .. }) => false,
            None if self.search_failed() => {
                !self.can_navigate_diff() || self.change_target(forward).is_none()
            }
            None => self.lost_change() || self.keeps_comparison(),
        }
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

    /// The version of the file its editor last read or saved.
    pub fn saved_version(&self) -> Option<blake3::Hash> {
        match &self.document {
            DocumentState::Editable(document)
            | DocumentState::Loading {
                predecessor: Some(document),
            } => Some(document.disk_hash),
            _ => None,
        }
    }

    /// The text of a buffer with unsaved changes, which the disk lacks.
    pub fn unsaved_text(&self) -> Option<String> {
        match &self.document {
            DocumentState::Editable(document)
            | DocumentState::Loading {
                predecessor: Some(document),
            } if document.dirty => Some(document.content.text()),
            _ => None,
        }
    }

    pub fn can_save(&self) -> bool {
        matches!(&self.document, DocumentState::Editable(document)
            if (document.dirty
                || document.durability_warning().is_some()
                || document.deleted_on_disk()
                || !document.device_unconfirmed.is_empty())
                && document.active_save.is_none())
    }

    pub(super) fn can_discard_edits(&self) -> bool {
        matches!(&self.document, DocumentState::Editable(document) if document.dirty)
            && !self.is_saving()
            && !self.has_editor_recovery()
    }

    pub fn can_open_external(&self) -> bool {
        !self.standalone && self.selected.is_some() && !self.is_saving()
    }

    /// Whether the pane's selected file can be copied from its device and
    /// opened in this computer's default app.
    pub fn can_open_in_system_app(&self) -> bool {
        if !self.files_on_device() || self.selected_path().is_none() || self.is_saving() {
            return false;
        }
        match &self.document {
            DocumentState::Editable(_)
            | DocumentState::Image { .. }
            | DocumentState::Pdf { .. } => true,
            DocumentState::ReadOnly { reason, .. } => !matches!(
                reason,
                ReadOnlyReason::NotRegularFile | ReadOnlyReason::Symlink { .. }
            ),
            DocumentState::None | DocumentState::Loading { .. } | DocumentState::Failed { .. } => {
                false
            }
        }
    }

    /// Whether the open buffer reads as Markdown, by its name, its content or
    /// the reader's choice.
    pub fn reads_as_markdown(&self) -> bool {
        matches!(&self.document, DocumentState::Editable(document) if document.markdown)
    }

    pub fn is_saving(&self) -> bool {
        self.refactor_running()
            || matches!(&self.document, DocumentState::Editable(document) if document.active_save.is_some())
    }

    pub fn blocks_navigation(&self) -> bool {
        self.has_editor_recovery()
            || self.is_dirty()
            || self.is_saving()
            || self.reload_holds_edits()
            || matches!(&self.document, DocumentState::Editable(document) if document.durability_warning().is_some())
    }

    /// What this editor has to finish before the window's process can be
    /// replaced by another. Unsaved text is no reason where its copy brings it
    /// back.
    pub fn restart_blocker(&self) -> Option<&'static str> {
        if self.is_saving() || self.reload_holds_edits() {
            Some("Wait for the open file to be saved or read before updating.")
        } else if self.has_editor_recovery() {
            Some(
                "A file change didn't finish. Wait for it, or choose Retry file recovery, before updating this window.",
            )
        } else if self.has_durability_warning() {
            Some(
                "The disk didn't confirm the last save of the open file. Save it again before updating.",
            )
        } else if self.edits_end_with_process() {
            Some("Save or discard open editor changes before updating.")
        } else {
            None
        }
    }

    /// Whether abandoning the editor buffer is sufficient to release every
    /// repository navigation fence.
    ///
    /// A post-persist durability warning describes unresolved disk state, not
    /// merely unsaved editor contents. Discarding the buffer cannot resolve it.
    /// While files are written for a change made here, discarding this one
    /// would leave the others changed without it.
    pub fn can_abandon_unsaved_changes(&self) -> bool {
        !self.has_editor_recovery()
            && !self.is_saving()
            && matches!(
                &self.document,
                DocumentState::Editable(document)
                    if document.dirty && document.durability_warning().is_none()
            )
    }

    /// Whether the open file is gone from disk, so that saving creates it.
    pub fn deleted_on_disk(&self) -> bool {
        matches!(&self.document, DocumentState::Editable(document) if document.deleted_on_disk())
    }

    pub fn has_durability_warning(&self) -> bool {
        self.unconfirmed_save_cause().is_some()
    }

    /// Why the disk didn't confirm the last save, as it reported it, which
    /// is a technical line beneath [`Self::save_error`].
    pub fn unconfirmed_save_cause(&self) -> Option<&str> {
        match &self.document {
            DocumentState::Editable(document) => document.durability_warning(),
            _ => None,
        }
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
            DocumentState::Editable(document) if document.disk_problem.is_some() => document
                .disk_problem
                .as_ref()
                .map_or("Unavailable", DiskProblem::heading),
            DocumentState::Editable(document) if document.conflict => "Save conflict",
            DocumentState::Editable(document) if document.durability_warning().is_some() => {
                "Save not confirmed"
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
            DocumentState::Editable(document) => {
                (self.save_error().map(str::to_owned), document.conflict)
            }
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

    /// Takes the unsaved text out of the buffer, for
    /// [`RepositoryRuntime::carry_unsaved_text`] to put back once the file
    /// is open again.
    pub fn take_unsaved_text(&mut self) -> Option<UnsavedText> {
        let DocumentState::Editable(document) = &self.document else {
            return None;
        };
        if !document.dirty {
            return None;
        }
        let unsaved = UnsavedText {
            text: document.content.text(),
            base: document.edited_version(),
            recovered: document.older_than_file() == Some(DiskVersionOrigin::Recovered),
        };
        self.abandon_unsaved_changes().then_some(unsaved)
    }

    /// Puts `unsaved` over the file just opened at `path`, as unsaved edits:
    /// the buffer a file held before it was renamed, carried to the name it
    /// was renamed to. Undo takes it back to the file's saved text. The
    /// caret and scroll stay on the same text where the lines allow. If the
    /// file has changed since the text was made, the reader is asked which
    /// to keep.
    ///
    /// Refused, answering `false`, unless `path` is open, editable and
    /// clean, so nothing typed since it opened is replaced.
    pub fn carry_unsaved_text(&mut self, path: &Path, unsaved: &UnsavedText) -> bool {
        let DocumentState::Editable(document) = &mut self.document else {
            return false;
        };
        if document.path != path || document.dirty || document.active_save.is_some() {
            return false;
        }
        let edits = document.carry_unsaved(unsaved);
        self.push_lsp_edits(edits);
        true
    }

    pub fn save_error(&self) -> Option<&str> {
        match &self.document {
            DocumentState::Editable(document) => document.error.as_deref().or(document
                .durability_warning
                .is_some()
                .then_some(UNCONFIRMED_SAVE)),
            _ => None,
        }
    }

    pub fn has_save_conflict(&self) -> bool {
        matches!(&self.document, DocumentState::Editable(document) if document.conflict)
    }

    /// Whether the buffer can only be saved over something it was not read
    /// from. A file that is gone, or one a link merely stopped leading to,
    /// holds nothing newer than the buffer knows of.
    pub fn save_replaces_disk(&self) -> bool {
        let DocumentState::Editable(document) = &self.document else {
            return false;
        };
        document.conflict
            && match document.disk_problem {
                Some(DiskProblem::Deleted) => false,
                Some(DiskProblem::Relinked { .. }) => {
                    document.error.as_deref() == Some(SAVE_CONFLICT)
                }
                _ => true,
            }
    }

    /// What saving would do for a reader who is closing the file.
    pub fn closing_save(&self) -> ClosingSave {
        if self.save_replaces_disk() {
            ClosingSave::Overwrite
        } else if self.has_durability_warning() {
            ClosingSave::Retry
        } else {
            ClosingSave::Save
        }
    }

    /// That the file on disk is another version than the text
    /// [`Self::closing_save`] writes over it, mostly a newer one, unless
    /// [`Self::save_error`] says so already.
    pub fn newer_on_disk(&self) -> Option<&'static str> {
        let DocumentState::Editable(document) = &self.document else {
            return None;
        };
        let version = document.disk_version.as_ref()?;
        (self.save_replaces_disk() && !document.save_was_refused_for_newer()).then_some(
            match version.origin {
                DiskVersionOrigin::Recovered => OTHER_ON_DISK,
                DiskVersionOrigin::Changed | DiskVersionOrigin::Undone => NEWER_ON_DISK,
            },
        )
    }
}

/// The save offered to a reader who closes a file with unsaved text.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ClosingSave {
    Save,
    /// The file holds something the text was not read from, which only this
    /// replaces: an ordinary save would be refused each time.
    Overwrite,
    /// The last save is in the file, but the disk didn't confirm it.
    Retry,
}

impl ClosingSave {
    pub const fn label(self) -> &'static str {
        match self {
            Self::Save => "Save and close",
            Self::Overwrite => "Overwrite and close",
            Self::Retry => "Retry save and close",
        }
    }
}
