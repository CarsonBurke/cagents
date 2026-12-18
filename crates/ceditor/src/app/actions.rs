use super::*;

impl Editor {
    pub(super) fn pending_discard(&self) -> Option<&sidebar::DiscardConfirmation> {
        self.current()?.navigation.pending_discard()
    }

    pub(super) fn pending_git_confirmation(&self) -> Option<&sidebar::GitConfirmation> {
        self.current()?.navigation.pending_git_confirmation()
    }

    pub(super) fn modal_open(&self) -> bool {
        self.settings_open
            || self.quick_open.is_some()
            || self.closing.is_some()
            || self.file_dialog.is_some()
            || self.checkout_dialog.is_some()
            || self.checkout_history_open
            || self.notices_open
            || self.pending_discard().is_some()
            || self.pending_git_confirmation().is_some()
    }

    /// What an empty window offers: a new note first, then opening what
    /// already exists, each beside the shortcut that does the same.
    pub(super) fn empty_actions(&self) -> Element<'_, Message> {
        let enabled = !self.modal_open();
        let actions = [
            ("New note", EditorShortcut::NewTab, Message::NewTab, true),
            (
                "Open file…",
                EditorShortcut::OpenFile,
                Message::Choose(false),
                false,
            ),
            (
                "Open folder…",
                EditorShortcut::OpenFolder,
                Message::Choose(true),
                false,
            ),
        ];
        widget::column::with_children(
            actions
                .into_iter()
                .map(|(label, shortcut, message, primary)| {
                    let button = if primary {
                        widget::button::suggested(label)
                    } else {
                        widget::button::standard(label)
                    };
                    let mut row = vec![
                        button
                            .width(Length::Fixed(160.0))
                            .on_press_maybe(enabled.then_some(message))
                            .into(),
                    ];
                    if let Some(chord) = self.shortcuts.chord(shortcut) {
                        row.push(design::caption(chord).into());
                    }
                    widget::row::with_children(row)
                        .spacing(12)
                        .align_y(iced::Alignment::Center)
                        .into()
                })
                .collect::<Vec<_>>(),
        )
        .spacing(8)
        .into()
    }

    /// Whether the footer offers the worktree history: with a Git tab
    /// active, where a worktree can be made, or once there is a history to
    /// show. A note or a plain folder has nothing to say about worktrees.
    pub(super) fn worktrees_relevant(&self) -> bool {
        self.checkout_history_open
            || !self.checkout_history.is_empty()
            || self.current().is_some_and(|tab| tab.git)
    }

    pub(super) fn settings_footer(&self) -> Element<'_, Message> {
        // Settings leads, so it stays in place whether Worktrees shows.
        let mut controls = vec![
            icon_button(Icon::Settings, "Settings")
                .selected(self.settings_open)
                .on_press_maybe((!self.modal_open()).then_some(Message::Settings))
                .into(),
        ];
        if self.worktrees_relevant() {
            controls.push(
                icon_button(Icon::Branch, "Worktrees")
                    .selected(self.checkout_history_open)
                    .on_press_maybe(
                        (!self.modal_open())
                            .then_some(Message::Checkout(checkout::Action::History)),
                    )
                    .into(),
            );
        }
        widget::row::with_children(controls)
            .padding(cosmic::theme::spacing().space_xxxs)
            .width(Length::Fill)
            .into()
    }

    pub(super) fn rename_blocked(&self, absolute: &Path) -> bool {
        self.tabs.iter().any(|tab| {
            if !absolute.starts_with(&tab.runtime.descriptor.worktree) {
                return false;
            }
            tab.mutation.is_some()
                || tab.pending_file.is_some()
                || (tab.owned_file.as_deref() == Some(absolute) && tab.runtime.blocks_navigation())
        })
    }

    pub(super) fn begin_file_operation(
        &mut self,
        id: CardId,
        source: PathBuf,
        duplicate: bool,
    ) -> Task<Message> {
        let Some(tab) = self.tab(id) else {
            return Task::none();
        };
        let root = tab.runtime.descriptor.worktree.clone();
        if !duplicate && self.rename_blocked(&root.join(&source)) {
            self.notice = Some(
                "Save this file and wait for pending file or Git operations before renaming it."
                    .into(),
            );
            return Task::none();
        }
        let name = source
            .file_name()
            .unwrap_or_default()
            .to_string_lossy()
            .into_owned();
        self.file_dialog = Some(FileOperationDialog {
            root,
            source,
            name,
            duplicate,
            busy: false,
            error: None,
        });
        self.selection_epoch = self.selection_epoch.wrapping_add(1);
        iced::widget::operation::focus(widget::Id::new("ceditor.file.name"))
            .map(cosmic::Action::App)
    }

    pub(super) fn submit_file_operation(&mut self) -> Task<Message> {
        let Some(dialog) = self.file_dialog.as_ref().filter(|dialog| !dialog.busy) else {
            return Task::none();
        };
        let destination = match file_operation_destination(&dialog.source, &dialog.name) {
            Ok(destination) => destination,
            Err(error) => {
                self.file_dialog.as_mut().unwrap().error = Some(error);
                return Task::none();
            }
        };
        if !dialog.duplicate && self.rename_blocked(&dialog.root.join(&dialog.source)) {
            self.file_dialog.as_mut().unwrap().error = Some(
                "Save this file and wait for pending file or Git operations before renaming it."
                    .into(),
            );
            return Task::none();
        }
        let dialog = self.file_dialog.as_mut().unwrap();
        dialog.busy = true;
        dialog.error = None;
        let root = dialog.root.clone();
        let source = dialog.source.clone();
        let duplicate = dialog.duplicate;
        cosmic::task::future(async move {
            let result = tokio::task::spawn_blocking(move || {
                let operation = if duplicate {
                    cagents_ui_kit::editor::copy_file
                } else {
                    cagents_ui_kit::editor::rename_file
                };
                operation(&root, &source, &destination)
                    .map(|()| destination)
                    .map_err(|error| error.to_string())
            })
            .await
            .map_err(|error| error.to_string())
            .and_then(|result| result);
            Message::FileOperationFinished(result)
        })
    }

    pub(super) fn finish_file_operation(
        &mut self,
        result: Result<PathBuf, String>,
    ) -> Task<Message> {
        if !self.file_dialog.as_ref().is_some_and(|dialog| dialog.busy) {
            return Task::none();
        }
        let Some(mut dialog) = self.file_dialog.take() else {
            return Task::none();
        };
        let destination = match result {
            Ok(destination) => destination,
            Err(error) => {
                dialog.busy = false;
                dialog.error = Some(error);
                self.file_dialog = Some(dialog);
                self.exiting = false;
                return Task::none();
            }
        };
        let source = dialog.root.join(&dialog.source);
        let destination = dialog.root.join(destination);
        let mut tasks = Vec::new();
        let mut refresh = Vec::new();
        for tab in &mut self.tabs {
            let root = &tab.runtime.descriptor.worktree;
            let Ok(relative_source) = source.strip_prefix(root) else {
                continue;
            };
            let relative_destination = destination
                .strip_prefix(root)
                .expect("a same-directory rename stays in every containing root");
            let pending_source = tab.pending_file.as_ref().is_some_and(|pending| {
                pending.canonical.as_deref() == Some(source.as_path())
                    || root.join(&pending.path) == source
            });
            let reopen =
                !dialog.duplicate && (tab.owned_file.as_ref() == Some(&source) || pending_source);
            if !dialog.duplicate {
                tab.runtime.invalidate_file_history(relative_source);
            }
            tab.runtime.invalidate_file_history(relative_destination);
            refresh.push((tab.id, reopen));
            if reopen {
                tasks.push(repository_task(
                    tab.runtime
                        .update(RepositoryAction::BackToFiles { card: tab.id }),
                ));
                tab.owned_file = None;
                let path = relative_destination.to_path_buf();
                tab.title = path
                    .file_name()
                    .unwrap_or_default()
                    .to_string_lossy()
                    .into_owned();
                tab.pending_file = Some(PendingFile {
                    origin: OpenOrigin::Initial(None),
                    path,
                    canonical: Some(destination.clone()),
                    request: tab.next_open,
                    line: None,
                    change: None,
                    awaits_save: false,
                });
                tab.next_open = tab.next_open.wrapping_add(1);
                tab.files_loaded = false;
            }
        }
        for (id, reopened) in refresh {
            tasks.push(self.drain(id));
            tasks.push(if reopened {
                self.refresh_snapshot(id, true)
            } else {
                self.refresh(id)
            });
        }
        if self.exiting {
            tasks.push(self.continue_exit());
        } else {
            tasks.push(self.resume_pending_files());
        }
        Task::batch(tasks)
    }

    pub(super) fn tab(&self, id: CardId) -> Option<&Tab> {
        self.tabs.iter().find(|tab| tab.id == id)
    }
    pub(super) fn tab_mut(&mut self, id: CardId) -> Option<&mut Tab> {
        self.tabs.iter_mut().find(|tab| tab.id == id)
    }
    pub(super) fn current(&self) -> Option<&Tab> {
        self.active.and_then(|id| self.tab(id))
    }

    pub(super) fn resolve_open(path: PathBuf) -> Result<Opened, String> {
        OpenBatch::new(RepositoryService::system("git")).resolve(path)
    }

    pub(super) fn open(path: PathBuf, selection_epoch: u64) -> Task<Message> {
        Self::open_as(path, None, selection_epoch)
    }

    /// Opens `path` already set to the `language` the reader chose for it.
    pub(super) fn open_as(
        path: PathBuf,
        language: Option<DocumentLanguage>,
        selection_epoch: u64,
    ) -> Task<Message> {
        cosmic::task::future(async move {
            let result = tokio::task::spawn_blocking(move || Self::resolve_open(path))
                .await
                .map_err(|error| error.to_string())
                .and_then(|result| result)
                .map(|opened| Opened { language, ..opened });
            Message::Opened(selection_epoch, result)
        })
    }

    pub(super) fn resolve_startup(
        paths: Vec<crate::preferences::StartupPath>,
    ) -> Vec<(bool, Result<Opened, String>)> {
        OpenBatch::new(RepositoryService::system("git")).restore(paths)
    }

    pub(super) fn restore_session(paths: Vec<crate::preferences::StartupPath>) -> Task<Message> {
        cosmic::task::future(async move {
            // Resolve in durable order, not background-task completion order.
            // An unavailable entry never prevents the remaining files opening.
            let opened = tokio::task::spawn_blocking(move || Self::resolve_startup(paths))
                .await
                .unwrap_or_else(|error| vec![(false, Err(error.to_string()))]);
            Message::SessionOpened(0, opened)
        })
    }

    pub(super) fn session(&self) -> crate::preferences::Session {
        // Overlay live expansion over the saved map so reopening a folder
        // restores its open tree, including folders whose tabs are closed.
        // Tabs sharing one root union their folders: a fresh tab must not
        // wipe what another tab on the same tree opened.
        let mut live: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
        for tab in &self.tabs {
            if let Some(key) = tab.navigation.active_worktree() {
                live.entry(key.canonical_path.display().to_string())
                    .or_default()
                    .extend(tab.navigation.expanded_display_paths());
            }
        }
        let mut expanded_directories = self.saved_session.expanded_directories.clone();
        for (root, paths) in live {
            if paths.is_empty() {
                expanded_directories.remove(&root);
            } else {
                expanded_directories.insert(root, paths.into_iter().collect());
            }
        }
        let mut languages: Vec<_> = self.tabs.iter().map(Self::tab_language).collect();
        // A session that chose nothing records nothing, and compares equal to
        // one saved before languages could be chosen.
        while languages.last() == Some(&None) {
            languages.pop();
        }
        crate::preferences::Session {
            paths: self
                .tabs
                .iter()
                .map(|tab| {
                    tab.pending_file
                        .as_ref()
                        .map(|pending| tab.runtime.descriptor.worktree.join(&pending.path))
                        .or_else(|| tab.owned_file.clone())
                        .unwrap_or_else(|| tab.runtime.descriptor.worktree.clone())
                })
                .collect(),
            active: self.tabs.iter().position(|tab| Some(tab.id) == self.active),
            sidebar_open: self.sidebar_open,
            expanded_directories,
            languages,
        }
    }

    /// The language the reader chose for the file `tab` holds, which is the
    /// file the session reopens it on. Files the tab showed before carry
    /// nothing forward: only what is on screen can be seen to be chosen.
    pub(super) fn tab_language(tab: &Tab) -> Option<DocumentLanguage> {
        match &tab.pending_file {
            Some(pending) => tab.runtime.language_choice(&pending.path),
            None => tab
                .owned_file
                .as_ref()
                .and_then(|_| tab.runtime.shown_language_choice()),
        }
    }

    pub(super) fn sidebar_width(&self) -> f32 {
        sidebar::clamp_expanded_width(self.settings.sidebar_width)
    }

    /// Whether the view draws the sidebar. An opening sidebar is mounted
    /// from its first frame, so a control in it, such as the files filter,
    /// can take focus at once.
    pub(super) fn sidebar_mounted(&self) -> bool {
        self.sidebar_open || self.sidebar_progress() > 0.0
    }

    pub(super) fn sidebar_progress(&self) -> f32 {
        self.sidebar_transition
            .map_or(if self.sidebar_open { 1.0 } else { 0.0 }, |transition| {
                transition.progress(Instant::now())
            })
    }

    pub(super) fn capture_preference(&mut self, write: PreferenceWrite) -> PreferenceSave {
        self.preference_generation += 1;
        PreferenceSave {
            path: self.settings_path.clone(),
            generation: self.preference_generation,
            lane: Arc::clone(&self.preference_lane),
            write,
        }
    }

    /// Captures the navigation state worth writing, or nothing when it has not
    /// changed since the last capture.
    ///
    /// The private configuration directory is created once, when `init` loads
    /// the settings file. Re-validating it here used to go through the shared
    /// settings writer, which read and *migrated* settings.toml on the way —
    /// so expanding a folder silently rewrote the user's preferences file.
    pub(super) fn capture_session_save(&mut self) -> Option<PreferenceSave> {
        if self.exiting || self.restoring_session || !self.settings_writable {
            return None;
        }
        let session = self.session();
        if session == self.saved_session {
            return None;
        }
        // Recorded at capture time so a burst of navigation changes queues one
        // write per distinct state; the lane drops whichever loses the race.
        self.saved_session = session.clone();
        Some(self.capture_preference(PreferenceWrite::Session(session)))
    }

    pub(super) fn save_session(&mut self) -> Task<Message> {
        self.capture_session_save()
            .map_or_else(Task::none, preference_task)
    }

    /// Shutdown has no later frame to deliver an acknowledgment on, so the
    /// final navigation write is the one place this blocks.
    pub(super) fn save_session_now(&mut self) {
        if self.exiting || self.restoring_session || !self.settings_writable {
            return;
        }
        // A matching captured snapshot may still be waiting in the blocking
        // pool, or its write may have failed. A fresh generation fences both.
        let session = self.session();
        self.saved_session = session.clone();
        let save = self.capture_preference(PreferenceWrite::Session(session));
        if let Err(error) = save.run() {
            self.notice = Some(error);
        }
    }

    pub(super) fn add(&mut self, opened: Opened, focus: bool) -> Task<Message> {
        self.add_at(opened, focus, None)
    }

    /// Adds a tab for `opened`, its file opening at `editor` when given.
    pub(super) fn add_at(
        &mut self,
        opened: Opened,
        focus: bool,
        editor: Option<EditorNavigation>,
    ) -> Task<Message> {
        if let Some(file) = &opened.file
            && let Some(owner) = self.file_owner(&opened.root.join(file))
        {
            if focus && !self.modal_open() {
                self.activate(owner);
            }
            return self.resume_pending_files();
        }
        let id = CardId::new();
        let project = ProjectId::new();
        let worktree = WorktreeId::new();
        let key = ActiveWorktreeKey {
            project_id: project,
            worktree_id: worktree,
            canonical_path: opened.root.clone(),
        };
        let untitled = self.is_untitled_root(&opened.root);
        let title = opened
            .file
            .as_deref()
            .unwrap_or(&opened.root)
            .file_name()
            .unwrap_or(opened.root.as_os_str())
            .to_string_lossy()
            .into_owned();
        let descriptor_root = opened.root.clone();
        let descriptor = RepositoryView {
            selected_file: None,
            project,
            repository: opened.root.clone(),
            worktree: opened.root.clone(),
        };
        let git = opened.snapshot.is_some();
        let mut runtime = if git {
            RepositoryRuntime::new(descriptor)
        } else {
            RepositoryRuntime::new_directory(descriptor)
        };
        runtime.set_standalone(true);
        runtime.set_note(untitled);
        runtime.set_auto_save(self.settings.editor_auto_save);
        runtime.set_wrap(self.settings.editor_wrap());
        runtime.set_line_height(self.settings.terminal_line_height);
        runtime.set_syntax_theme(self.settings.syntax_theme());
        runtime.set_find_preferences(
            self.settings.editor_find_options,
            self.settings.editor_replace_preserve_case,
        );
        // Only the file this tab opens: an untitled tab shares its root with
        // every other note, and a note's choice must not reach its siblings.
        if let (Some(file), Some(language)) = (&opened.file, opened.language) {
            runtime.restore_language_choice(file, language);
        }
        let mut sidebar = SidebarModel::ready(
            SidebarMode::Expanded,
            vec![SidebarProject::new(
                project,
                RepositoryId::new(),
                title.clone(),
                opened.root.clone(),
                vec![checkout_row(
                    worktree,
                    opened.root.clone(),
                    opened.snapshot.as_deref(),
                )],
                Vec::new(),
            )],
        );
        sidebar.file_management = true;
        sidebar.source_control = Some(match &opened.snapshot {
            Some(snapshot) => SourceControlModel::ready(key, snapshot),
            None => self.folder_title(SourceControlModel::loading_folder(key)),
        });
        let mutation = self
            .tabs
            .iter()
            .filter(|tab| tab.runtime.descriptor.worktree == opened.root)
            .find_map(|tab| tab.mutation);
        if let Some(source) = sidebar.source_control.as_mut() {
            source.set_mutation(mutation);
        }
        let mut navigation = SidebarState::default();
        let pending_file = opened.file.map(|path| PendingFile {
            origin: OpenOrigin::Initial(editor),
            canonical: Some(opened.root.join(&path)),
            path,
            request: 0,
            line: None,
            change: None,
            awaits_save: false,
        });
        navigation.sync_active_worktree(
            &sidebar,
            &SidebarFocus::Repository {
                worktree: opened.root,
            },
        );
        if let Some(key) = navigation.active_worktree().cloned()
            && let Some(paths) = self
                .saved_session
                .expanded_directories
                .get(&key.canonical_path.display().to_string())
        {
            navigation.restore_expanded_display_paths(paths);
        }
        if mutation.is_some() {
            runtime.index_mutation_started();
        }
        let task = repository_task(runtime.initial_load(id));
        let mut review = pull_request_review::State::new(
            Arc::new(GitHubService::system("gh")),
            RepositoryService::system("git"),
        )
        .with_cache(Some(Arc::new(pull_request_review::cache::JsonStore::new(
            self.settings_path.with_file_name("review.json"),
        ))));
        review.set_syntax_theme(self.settings.syntax_theme());
        let review_task = review
            .set_source(review_source(&descriptor_root, opened.snapshot.as_deref()))
            .map(move |action| Message::PullRequestReview(id, action))
            .map(cosmic::Action::App);
        self.tabs.push(Tab {
            id,
            title,
            runtime,
            sidebar,
            navigation,
            pending_file,
            pending_fragment: None,
            owned_file: None,
            next_open: 1,
            files_loaded: false,
            git,
            note: untitled,
            attachment: AttachmentState::default(),
            lsp_error: None,
            problems_shown: false,
            lsp_path: None,
            mutation,
            snapshot_loading: false,
            snapshot_refresh_pending: false,
            close_when_saved: false,
            review,
        });
        self.renew_tab_hold();
        if self.active.is_none() || (focus && !self.modal_open()) {
            self.activate(id);
        }
        let effects = self.apply_review_effects(id);
        Task::batch([task, review_task, effects])
    }

    // Pending canonical paths reserve ownership too: CLI/picker opens can
    // arrive before their file lists or file contents finish loading.
    pub(super) fn file_owner(&self, canonical: &Path) -> Option<CardId> {
        self.tabs
            .iter()
            .find(|tab| tab.owned_file.as_deref() == Some(canonical))
            .or_else(|| {
                self.tabs.iter().find(|tab| {
                    tab.pending_file
                        .as_ref()
                        .and_then(|pending| pending.canonical.as_deref())
                        == Some(canonical)
                })
            })
            .map(|tab| tab.id)
    }

    pub(super) fn untitled_root(&self) -> Option<PathBuf> {
        untitled_directory(&self.settings_path)
    }

    /// `source` named for what its folder is to the person editing: the
    /// directory that keeps untitled notes is not a place they chose.
    pub(super) fn folder_title(&self, source: SourceControlModel) -> SourceControlModel {
        let untitled = self.is_untitled_root(&source.key.canonical_path);
        untitled_title(source, untitled)
    }

    pub(super) fn is_untitled_root(&self, root: &Path) -> bool {
        self.untitled_root()
            .is_some_and(|directory| paths_equal(root, &directory))
    }

    pub(super) fn tab_is_untitled(&self, tab: &Tab) -> bool {
        tab.note
    }

    pub(super) fn untitled_scratch_path(&self, id: CardId) -> Option<PathBuf> {
        let tab = self.tab(id).filter(|tab| self.tab_is_untitled(tab))?;
        tab.owned_file.clone().or_else(|| {
            tab.pending_file.as_ref().map(|pending| {
                pending
                    .canonical
                    .clone()
                    .unwrap_or_else(|| tab.runtime.descriptor.worktree.join(&pending.path))
            })
        })
    }

    pub(super) fn untitled_text(&self, id: CardId) -> String {
        if let Some(text) = self.tab(id).and_then(|tab| tab.runtime.editor_text()) {
            return text;
        }
        self.untitled_scratch_path(id)
            .and_then(|path| std::fs::read_to_string(path).ok())
            .unwrap_or_default()
    }

    pub(super) fn untitled_has_content(&self, id: CardId) -> bool {
        !self.untitled_text(id).trim().is_empty()
    }

    pub(super) fn new_tab(&mut self) -> Task<Message> {
        if self.modal_open() {
            return Task::none();
        }
        let Some(directory) = self.untitled_root() else {
            self.notice = Some("ceditor configuration directory is unavailable".into());
            return Task::none();
        };
        let path = match allocate_untitled_path(&directory) {
            Ok(path) => path,
            Err(error) => {
                self.notice = Some(error);
                return Task::none();
            }
        };
        let file = path
            .file_name()
            .map(PathBuf::from)
            .expect("allocated untitled path has a file name");
        self.selection_epoch = self.selection_epoch.wrapping_add(1);
        self.add(
            Opened {
                root: directory,
                file: Some(file),
                snapshot: None,
                language: None,
            },
            true,
        )
    }

    /// Copy image in tab `id`: the pixels it decoded to show the file,
    /// encoded as PNG off the UI thread, with the image's menus closed.
    pub(super) fn copy_image(&mut self, id: CardId) -> Task<Message> {
        use cagents_ui_kit::image_clipboard;
        let Some(tab) = self.tab_mut(id) else {
            return Task::none();
        };
        let image = tab.runtime.shown_image().cloned();
        let close = repository_task(
            tab.runtime
                .update(RepositoryAction::CloseToolbarOverflow { card: id }),
        );
        let Some(image) = image else {
            self.notice = Some("That image is no longer shown. Open it again to copy it.".into());
            return close;
        };
        if !image_clipboard::supported() {
            self.notice = Some(image_clipboard::UNSUPPORTED.into());
            return close;
        }
        self.clipboard_copy += 1;
        let copy = self.clipboard_copy;
        let encode = cosmic::task::future(async move {
            let result = tokio::task::spawn_blocking(move || image_clipboard::encode_tiles(&image))
                .await
                .unwrap_or_else(|error| Err(error.to_string()));
            Message::ImageEncoded(copy, result)
        });
        Task::batch([close, encode])
    }

    /// Ctrl+C over a tab showing an image copies it, when no control took
    /// the key.
    pub(super) fn handle_image_copy_key(
        &mut self,
        event: &keyboard::Event,
        captured: bool,
    ) -> Option<Task<Message>> {
        if captured || self.modal_open() {
            return None;
        }
        let id = self.current()?.id;
        self.current()?.runtime.shown_image()?;
        let repeat = cagents_ui_kit::image_clipboard::copy_press(event)?;
        Some(if repeat {
            Task::none()
        } else {
            self.update(Message::Repository(RepositoryAction::CopyImage {
                card: id,
            }))
        })
    }

    pub(super) fn save_as(&mut self, id: CardId) -> Task<Message> {
        let Some(tab) = self.tab(id).filter(|tab| self.tab_is_untitled(tab)) else {
            return Task::none();
        };
        let file_name = tab
            .pending_file
            .as_ref()
            .map(|pending| pending.path.as_path())
            .or(tab.owned_file.as_deref())
            .and_then(|path| path.file_name())
            .map(|name| name.to_string_lossy().into_owned())
            .unwrap_or_else(|| "Untitled".into());
        let file_name = suggested_note_name(
            file_name,
            Self::tab_language(tab),
            tab.runtime.reads_as_markdown(),
        );
        if self.pending_save_as.contains_key(&id) || self.opening_saved_notes.contains_key(&id) {
            return Task::none();
        }
        let pending = PendingSaveAs {
            scratch: self.untitled_scratch_path(id),
            text: self.untitled_text(id),
            language: self.tab(id).and_then(Self::tab_language),
            close: false,
        };
        self.pending_save_as.insert(id, pending);
        cosmic::task::future(async move {
            let dialog = cosmic::dialog::file_chooser::save::Dialog::new()
                .title("Save note".to_owned())
                .file_name(file_name);
            Message::SavedAs(id, chosen_save_path(dialog.save_file().await))
        })
    }

    pub(super) fn finish_save_as(
        &mut self,
        id: CardId,
        result: Result<Option<PathBuf>, String>,
    ) -> Task<Message> {
        let Some(pending) = self.pending_save_as.remove(&id) else {
            return Task::none();
        };
        let path = match result {
            Ok(Some(path)) => path,
            Ok(None) => return Task::none(),
            Err(error) => {
                self.notice = Some(error);
                return Task::none();
            }
        };
        if self.untitled_root().is_some_and(|directory| {
            path.parent()
                .is_some_and(|parent| paths_equal(parent, &directory))
        }) {
            self.notice = Some("Choose a location outside Untitled notes.".into());
            return Task::none();
        }
        // Edits made while the chooser was open belong to the saved note: its
        // tab is about to close, so anything left out of the file would be lost.
        let open = self.tab(id).is_some_and(|tab| self.tab_is_untitled(tab))
            && match (self.untitled_scratch_path(id), &pending.scratch) {
                (Some(current), Some(chosen)) => paths_equal(&current, chosen),
                (current, chosen) => current == *chosen,
            };
        let (text, language) = if open {
            (
                self.untitled_text(id),
                self.tab(id).and_then(Self::tab_language),
            )
        } else {
            (pending.text, pending.language)
        };
        if let Err(error) = create_new_file(&path, &text) {
            self.notice = Some(error);
            return Task::none();
        }
        if self.exiting {
            if open {
                self.remove_tab(id);
            }
            return self.continue_exit();
        }
        let (editor, preview) = self.tab(id).filter(|_| open).map_or((None, false), |tab| {
            let runtime = &tab.runtime;
            (
                runtime
                    .navigation()
                    .and_then(|navigation| navigation.editor),
                runtime.editor_text().is_some()
                    && !runtime.shows_diff()
                    && !runtime.editable_surface_visible(),
            )
        });
        self.selection_epoch = self.selection_epoch.wrapping_add(1);
        if open {
            // Saved from the close prompt, the tab closes once the note's
            // writes settle rather than reopening as the file.
            self.opening_saved_notes
                .insert(id, pending.close && self.closing == Some(id));
        }
        let note = SavedNote {
            card: id,
            selection_epoch: self.selection_epoch,
            scratch: pending.scratch,
            path: path.clone(),
            text,
            editor,
            preview,
            waits: 0,
        };
        cosmic::task::future(async move {
            // The saved note reads as the reader chose, unless its new name
            // now decides its language.
            let result = tokio::task::spawn_blocking(move || Self::resolve_open(path))
                .await
                .map_err(|error| error.to_string())
                .and_then(|result| result)
                .map(|opened| Opened { language, ..opened });
            Message::NoteSaved(Box::new(note), result)
        })
    }

    /// Opens a note's new file in the tab that showed the note, where the
    /// note was: its place in the tab strip, its caret and scroll, and
    /// whether it was previewed. A tab that has since moved on to another
    /// note, or closed, leaves the file to open in a tab of its own.
    pub(super) fn open_saved_note(
        &mut self,
        note: SavedNote,
        result: Result<Opened, String>,
    ) -> Task<Message> {
        if self.exiting {
            self.opening_saved_notes.remove(&note.card);
            return Task::none();
        }
        // A write of the note still under way could put its scratch file
        // back after the tab closes it; open the file once it has settled.
        if note.waits < 100
            && self
                .tab(note.card)
                .is_some_and(|tab| tab.runtime.is_saving())
        {
            let note = SavedNote {
                waits: note.waits + 1,
                ..note
            };
            return cosmic::task::future(async move {
                tokio::time::sleep(Duration::from_millis(50)).await;
                Message::NoteSaved(Box::new(note), result)
            });
        }
        let close = self.opening_saved_notes.remove(&note.card).unwrap_or(false);
        let focus = note.selection_epoch == self.selection_epoch;
        let shown = self
            .tab(note.card)
            .is_some_and(|tab| self.tab_is_untitled(tab))
            && match (self.untitled_scratch_path(note.card), &note.scratch) {
                (Some(current), Some(saved)) => paths_equal(&current, saved),
                (current, saved) => current == *saved,
            };
        let Some(index) = self
            .tabs
            .iter()
            .position(|tab| tab.id == note.card)
            .filter(|_| shown)
        else {
            if close {
                return Task::none();
            }
            let opened = match result {
                Ok(opened) => opened,
                Err(error) => {
                    self.notice = Some(error);
                    return Task::none();
                }
            };
            // The tab moved on to another note while the file opened. The
            // saved note's scratch file goes unless it changed since.
            if let Some(scratch) = &note.scratch
                && self
                    .file_owner(&scratch.canonicalize().unwrap_or_else(|_| scratch.clone()))
                    .is_none()
                && std::fs::read_to_string(scratch).is_ok_and(|text| text == note.text)
            {
                let _ = std::fs::remove_file(scratch);
            }
            return self.add(opened, focus);
        };
        // Anything typed while the file was being opened belongs in it too:
        // the note is about to close.
        let text = self.untitled_text(note.card);
        if text != note.text
            && let Err(error) = std::fs::write(&note.path, &text)
        {
            self.notice = Some(format!("{}: {error}", note.path.display()));
            return Task::none();
        }
        let active = self.active == Some(note.card);
        if close && self.closing == Some(note.card) {
            self.remove_tab(note.card);
            let resume = self.resume_pending_files();
            return if active {
                Task::batch([resume, self.focus_active_editor()])
            } else {
                resume
            };
        }
        let opened = match result {
            Ok(opened) => opened,
            Err(error) => {
                self.notice = Some(error);
                return Task::none();
            }
        };
        self.remove_tab(note.card);
        let fallback = self.active;
        if active {
            // The file takes the note's place rather than being a visit
            // from whichever tab closing it would have selected.
            self.active = None;
        }
        let count = self.tabs.len();
        let task = self.add_at(opened, active, note.editor);
        if self.active.is_none() {
            self.active = fallback;
        }
        if self.tabs.len() > count {
            let mut tab = self.tabs.pop().expect("a tab was just added");
            if note.preview {
                // An empty fragment previews the file from its top once it
                // loads, as Markdown or not at all.
                tab.pending_fragment = Some(String::new());
            }
            self.tabs.insert(index.min(self.tabs.len()), tab);
        }
        task
    }

    pub(super) fn remove_tab(&mut self, id: CardId) {
        let scratch = (!self.exiting)
            .then(|| self.untitled_scratch_path(id))
            .flatten();
        self.close_document(id);
        if let Some(index) = self.tabs.iter().position(|tab| tab.id == id) {
            self.tabs.remove(index);
            self.tab_removed(id, index);
        }
        self.history.forget(id);
        if self.active == Some(id) {
            self.active = self
                .tab_history
                .recent()
                .iter()
                .copied()
                .find(|&candidate| self.tab(candidate).is_some())
                .or_else(|| self.tabs.last().map(|tab| tab.id));
        }
        if let Some(tab) = self.tabs.iter().find(|tab| Some(tab.id) == self.active) {
            self.history.prune_current(tab);
        }
        if self.closing == Some(id) {
            self.closing = None;
            self.close_confirmed = false;
        }
        if let Some(path) = scratch {
            let _ = std::fs::remove_file(path);
        }
    }

    pub(super) fn request_file(&mut self, id: CardId, path: PathBuf) -> Task<Message> {
        self.request_file_at(id, path, None)
    }

    /// [`Self::request_file`], putting the caret at `line` once it opens.
    pub(super) fn request_file_at(
        &mut self,
        id: CardId,
        path: PathBuf,
        line: Option<LineTarget>,
    ) -> Task<Message> {
        self.selection_epoch = self.selection_epoch.wrapping_add(1);
        let Some(tab) = self.tab_mut(id) else {
            return Task::none();
        };
        tab.pending_file = None;
        tab.pending_fragment = None;
        if RepoPath::parse(&path).is_err() {
            return Task::none();
        }
        // Leaving waits for a save already owed; edits that need the reader
        // stay where they are, and the file opens beside them.
        let Some(save) = self.leave_file(id) else {
            return self.open_beside(id, path, None, line);
        };
        let awaits_save = self
            .tab(id)
            .is_some_and(|tab| tab.runtime.blocks_navigation());
        let tab = self.tab_mut(id).unwrap();
        let request = tab.next_open;
        tab.next_open = tab.next_open.wrapping_add(1);
        let absolute = tab.runtime.descriptor.worktree.join(&path);
        tab.pending_file = Some(PendingFile {
            origin: OpenOrigin::Visit,
            path,
            request,
            canonical: None,
            line,
            change: None,
            awaits_save,
        });
        let resolve = cosmic::task::future(async move {
            let result = tokio::task::spawn_blocking(move || {
                absolute
                    .canonicalize()
                    .map_err(|error| format!("{}: {error}", absolute.display()))
            })
            .await
            .map_err(|error| error.to_string())
            .and_then(|result| result);
            Message::FileResolved(id, request, result)
        });
        Task::batch([save, resolve])
    }

    /// Opens the change Git already named, including a path that is no longer
    /// on disk. Canonicalizing that path fails, and the file never reaches
    /// the diff.
    pub(super) fn open_working_change(
        &mut self,
        id: CardId,
        path: &RepoPath,
        area: cagents::repository::ChangeArea,
        origin: OpenOrigin,
    ) -> Task<Message> {
        use cagents::repository::ChangeArea;
        // An open that was already in flight belongs to the previous
        // selection. The same fence `request_file` raises. A tab opening
        // in the background selects nothing.
        if !matches!(origin, OpenOrigin::Initial(_)) {
            self.selection_epoch = self.selection_epoch.wrapping_add(1);
        }
        let travel = match origin {
            OpenOrigin::History(direction, _) => Some(direction),
            OpenOrigin::Initial(_) | OpenOrigin::Visit => None,
        };
        if self
            .tab(id)
            .is_some_and(|tab| tab.runtime.blocks_navigation())
        {
            // As `request_file` does: wait for a save already owed, or open
            // the change beside edits that need the reader.
            let Some(save) = self.leave_file(id) else {
                if travel.is_some() {
                    self.notice = Some(
                        "Save or discard the current file before opening another file.".into(),
                    );
                    return Task::none();
                }
                return self.open_beside(id, path.as_path().to_owned(), Some(area), None);
            };
            let epoch = self.selection_epoch;
            let tab = self.tab_mut(id).unwrap();
            tab.pending_file = Some(PendingFile {
                origin: match origin {
                    OpenOrigin::History(direction, _) => OpenOrigin::History(direction, epoch),
                    origin => origin,
                },
                path: path.as_path().to_owned(),
                request: tab.next_open,
                canonical: Some(tab.runtime.descriptor.worktree.join(path.as_path())),
                line: None,
                change: Some(area),
                awaits_save: true,
            });
            tab.next_open = tab.next_open.wrapping_add(1);
            tab.pending_fragment = None;
            return save;
        }
        let previous = self.current().map(Tab::location);
        let Some(tab) = self.tab_mut(id) else {
            return Task::none();
        };
        let file = {
            let Some(source) = tab.sidebar.source_control.as_ref() else {
                return Task::none();
            };
            let find = |area| {
                source
                    .group(area)
                    .and_then(|group| group.rows().iter().find(|row| &row.entry.path == path))
            };
            if find(area).is_none() {
                return Task::none();
            }
            let staged = find(ChangeArea::Staged);
            let unstaged = find(ChangeArea::Unstaged)
                .or_else(|| find(ChangeArea::Untracked))
                .or_else(|| find(ChangeArea::Conflict));
            RepositoryFile {
                path: path.as_path().to_owned(),
                staged: staged.is_some(),
                unstaged: unstaged.is_some(),
                staged_old_path: staged.and_then(|row| OldPath::from_changed_path(&row.entry)),
                unstaged_old_path: unstaged.and_then(|row| OldPath::from_changed_path(&row.entry)),
                ..Default::default()
            }
        };
        let basis = if area == ChangeArea::Staged {
            DiffBasis::HeadToIndex
        } else {
            DiffBasis::IndexToWorktree
        };
        let file_name = path
            .as_path()
            .file_name()
            .unwrap_or(path.as_path().as_os_str())
            .to_string_lossy()
            .into_owned();
        let changed = tab.runtime.selected_path() != Some(path.as_path());
        tab.title = file_name;
        // The row may not exist on disk. Record it anyway, so the session and
        // the language-server document follow this change rather than the
        // file that was open before the click.
        tab.owned_file = Some(tab.runtime.descriptor.worktree.join(path.as_path()));
        tab.pending_file = None;
        tab.pending_fragment = None;
        let task = repository_task(tab.runtime.update(RepositoryAction::OpenWorkingDiff {
            card: id,
            file,
            basis,
        }));
        tab.sync_file_selection();
        if !matches!(origin, OpenOrigin::Initial(_))
            && (travel.is_some() || (changed && self.active == Some(id)))
            && let Some(previous) = previous
        {
            self.history.depart(previous, travel);
            self.active = Some(id);
        }
        task
    }

    pub(super) fn resume_pending_files(&mut self) -> Task<Message> {
        if self.modal_open() || self.exiting {
            return Task::none();
        }
        let pending: Vec<_> = self
            .tabs
            .iter()
            .filter_map(|tab| {
                let pending = tab.pending_file.as_ref()?;
                (tab.files_loaded && !tab.runtime.blocks_navigation())
                    .then(|| {
                        pending
                            .canonical
                            .clone()
                            .map(|canonical| (tab.id, canonical))
                    })
                    .flatten()
            })
            .collect();
        let mut tasks = Vec::new();
        for (id, canonical) in pending {
            let Some(tab) = self.tab(id) else { continue };
            let Some(pending) = &tab.pending_file else {
                continue;
            };
            if let Some(area) = pending.change {
                let pending = self.tab_mut(id).unwrap().pending_file.take().unwrap();
                if let OpenOrigin::History(_, epoch) = pending.origin
                    && epoch != self.selection_epoch
                {
                    continue;
                }
                if let Ok(path) = RepoPath::parse(&pending.path) {
                    tasks.push(self.open_working_change(id, &path, area, pending.origin));
                    tasks.push(self.drain(id));
                }
                continue;
            }
            let owner = self.file_owner(&canonical).filter(|owner| *owner != id);
            let travel = matches!(pending.origin, OpenOrigin::History(..));
            let line = pending.line;
            let editor = match pending.origin {
                OpenOrigin::History(direction, epoch) => {
                    if epoch != self.selection_epoch {
                        self.tab_mut(id).unwrap().pending_file = None;
                        continue;
                    }
                    let Some(from) = self.current().map(Tab::location) else {
                        continue;
                    };
                    self.history.depart(from, Some(direction))
                }
                OpenOrigin::Visit
                    if self.active == Some(id)
                        && owner.is_none()
                        && tab.owned_file.as_ref() != Some(&canonical) =>
                {
                    self.history.depart(tab.location(), None)
                }
                OpenOrigin::Initial(editor) => editor,
                _ => None,
            };
            if let Some(owner) = owner {
                if let Some(tab) = self.tab_mut(id) {
                    tab.pending_file = None;
                }
                // A background initial open must not steal a later selection.
                if travel {
                    self.active = Some(owner);
                    tasks.push(self.focus_active_editor());
                } else if self.active == Some(id) {
                    self.activate(owner);
                }
                if let Some(line) = line {
                    tasks.push(self.go_to_line_when_open(owner, &canonical, line));
                }
                continue;
            }
            let Some(tab) = self.tab_mut(id) else {
                continue;
            };
            let Some(pending) = tab.pending_file.take() else {
                continue;
            };
            if tab.owned_file.as_ref() == Some(&canonical) {
                if let Some(line) = line {
                    tasks.push(self.go_to_line_when_open(id, &canonical, line));
                }
                continue;
            }
            let file_name = pending
                .path
                .file_name()
                .unwrap_or(pending.path.as_os_str())
                .to_string_lossy()
                .into_owned();
            tab.title = file_name;
            tab.owned_file = Some(canonical);
            tasks.push(repository_task(tab.runtime.update(
                RepositoryAction::OpenFile {
                    card: id,
                    path: pending.path,
                },
            )));
            tab.sync_file_selection();
            if let Some(editor) = editor {
                tab.runtime.restore_opening_editor(editor);
            }
            if let Some(line) = line {
                tab.runtime.go_to_line_on_open(line.line, line.column);
            }
            if travel {
                self.active = Some(id);
            }
            tasks.push(self.drain(id));
        }
        Task::batch(tasks)
    }

    pub(super) fn lsp_next(&self) -> Task<Message> {
        let events = self.lsp.events();
        let generation = self.lsp.generation();
        cosmic::task::future(async move { Message::Lsp(generation, events.recv().await.ok()) })
    }

    pub(super) fn apply_lsp_event(&mut self, event: LspEvent) {
        let document = event.document();
        let Some(id) = self
            .tabs
            .iter()
            .find(|tab| tab.attachment.document == Some(document))
            .map(|tab| tab.id)
        else {
            return;
        };
        self.reconcile_completion_intent(id);
        let Some(tab) = self.tabs.iter_mut().find(|tab| tab.id == id) else {
            return;
        };
        let update = tab
            .attachment
            .apply_event(&self.lsp, event, || tab.runtime.cursor_position());
        match update {
            Some(DocumentUpdate::Diagnostics) => {
                tab.problems_shown |= !tab.attachment.results.diagnostics.is_empty();
                tab.refresh_editor_diagnostics();
            }
            Some(DocumentUpdate::Completions(items)) => {
                tab.runtime.set_editor_completion_list(items);
                tab.attachment.results.completions = tab.runtime.editor_completion_targets(tab.id);
            }
            Some(DocumentUpdate::Other(event)) => match event {
                // Rendered beside the caret it describes, as Markdown, until
                // Escape, a caret move or its close button dismisses it.
                LspEvent::Hover {
                    request, markdown, ..
                } => {
                    // Only while the caret it describes is still on screen
                    // and still there: a late answer must not open over a
                    // moved caret, or on the next return from Preview.
                    if let Some(at) = tab.attachment.hover_position(request) {
                        tab.attachment.take_hover_request();
                        if tab.runtime.editable_surface_visible()
                            && tab.runtime.cursor_position() == Some(at)
                        {
                            tab.runtime.set_editor_hover(markdown.as_deref(), Some(at));
                        }
                    }
                }
                LspEvent::Status { status, .. } => {
                    if let Some(error) = language_server_failure(status) {
                        tab.lsp_error = Some(error);
                    }
                }
                LspEvent::RequestFailed { error, .. }
                    if !matches!(error, cagents_ui_kit::lsp::LspError::Cancelled) =>
                {
                    tab.lsp_error = Some(error.to_string())
                }
                LspEvent::DocumentDesynced { error, .. } => {
                    tab.attachment.results.completions.clear();
                    tab.runtime.set_editor_hover(None, None);
                    tab.attachment.clear_diagnostics();
                    tab.refresh_editor_diagnostics();
                    tab.lsp_error = Some(error.to_string());
                }
                _ => {}
            },
            None => {}
        }
    }

    pub(super) fn reconcile_completion_intent(&mut self, id: CardId) {
        if let Some(tab) = self.tabs.iter_mut().find(|tab| tab.id == id) {
            tab.attachment
                .reconcile_runtime_completion(&mut self.lsp, &tab.runtime);
        }
    }

    pub(super) fn drain(&mut self, id: CardId) -> Task<Message> {
        self.reconcile_completion_intent(id);
        let Some(tab) = self.tab_mut(id) else {
            return Task::none();
        };
        let (intents, edits) = editor_assistance::take_updates(&mut tab.runtime);
        let autosave = repository_task(tab.runtime.auto_save_task(id));
        let working_diff = repository_task(tab.runtime.working_diff_task(id));
        for intent in intents {
            match intent {
                LspIntent::Open {
                    absolute_path,
                    worktree,
                    version,
                    text,
                } => {
                    // The intent names the file the bytes belong to. A link's
                    // buffer is the target, which is not the row that was clicked.
                    self.close_document(id);
                    if let Some(tab) = self.tabs.iter_mut().find(|tab| tab.id == id)
                        && tab.lsp_path.as_ref() != Some(&absolute_path)
                    {
                        tab.problems_shown = false;
                        tab.lsp_path = Some(absolute_path.clone());
                    }
                    if !self.language_server_assistance {
                        continue;
                    }
                    if let Some(language) = self.lsp.language_for(&absolute_path) {
                        let doc = LspDocumentId(self.next_document);
                        self.next_document += 1;
                        if let Some(tab) = self.tabs.iter_mut().find(|tab| tab.id == id) {
                            let status = tab.attachment.open_document(
                                &mut self.lsp,
                                OpenDocument {
                                    id: doc,
                                    path: &absolute_path,
                                    worktree: &worktree,
                                    language,
                                    version,
                                    text: &text,
                                },
                            );
                            tab.runtime.set_lsp_document(Some(doc));
                            if let Some(error) = language_server_failure(status) {
                                tab.lsp_error = Some(error);
                            }
                        }
                    }
                }
                LspIntent::Change { version, text } => {
                    if let Some(tab) = self.tabs.iter_mut().find(|tab| tab.id == id) {
                        tab.attachment.synchronize_runtime_change(
                            &mut self.lsp,
                            &mut tab.runtime,
                            version,
                            &edits,
                            text,
                        );
                        // Undo, Replace and an accepted completion change the
                        // text without a caret action: the information described
                        // the text before them.
                        tab.runtime.set_editor_hover(None, None);
                    }
                }
                LspIntent::Save { text } => {
                    if let Some(tab) = self.tabs.iter().find(|tab| tab.id == id) {
                        tab.attachment.save_document(&mut self.lsp, &text);
                    }
                }
                LspIntent::Close => self.close_document(id),
            }
        }
        // The panel holds its room for a file the server holds, or one a
        // Reload is reading back; with neither, nothing will refill it.
        if let Some(tab) = self.tabs.iter_mut().find(|tab| tab.id == id)
            && tab.attachment.document.is_none()
            && !tab.runtime.retains_reload_buffer()
        {
            tab.problems_shown = false;
        }
        Task::batch([autosave, working_diff])
    }

    pub(super) fn close_document(&mut self, id: CardId) {
        if let Some(tab) = self.tabs.iter_mut().find(|tab| tab.id == id) {
            // A Reload that keeps the buffer gives the server the same file
            // again once it is read; any other close, turning the language
            // server off included, ends the file the panel was for.
            if tab.attachment.document.is_some() && !tab.runtime.retains_reload_buffer() {
                tab.problems_shown = false;
                tab.lsp_path = None;
            }
            tab.attachment.close_document(&mut self.lsp);
            tab.runtime.set_lsp_document(None);
            tab.attachment.invalidate_answers();
            tab.refresh_editor_diagnostics();
            tab.runtime.set_editor_hover(None, None);
        }
    }

    /// Whether `id`'s diagnostics still describe the text the server holds.
    ///
    /// Both versions have to be known: an absent published version means no
    /// diagnostics have arrived for this document, and an absent document
    /// version means the manager is no longer tracking it, so nothing on
    /// screen can be vouched for.
    pub(super) fn diagnostics_are_current(&self, id: CardId) -> bool {
        let Some(tab) = self.tab(id) else {
            return false;
        };
        let document_version = tab
            .attachment
            .document
            .and_then(|doc| self.lsp.document_version(doc));
        tab.attachment.diagnostics_are_current(document_version)
    }

    /// The control a close prompt for `id` focuses, or nothing when the tab
    /// can close without asking the user to save, discard, or wait for a
    /// background operation.
    pub(super) fn close_prompt_focus(&self, id: CardId) -> Option<&'static str> {
        let tab = self.tab(id)?;
        // Window shutdown keeps untitled notes on disk for the next session,
        // so only closing one on its own asks what to do with its text.
        let untitled_note =
            !self.exiting && self.tab_is_untitled(tab) && self.untitled_has_content(id);
        let blocked = tab.runtime.blocks_navigation() || tab.mutation.is_some();
        if !blocked && !(untitled_note && !self.close_confirmed) {
            return None;
        }
        Some(if untitled_note || tab.runtime.can_save() {
            "ceditor.close.save"
        } else if tab.runtime.can_abandon_unsaved_changes() && tab.mutation.is_none() {
            "ceditor.close.discard"
        } else {
            "ceditor.close.cancel"
        })
    }

    pub(super) fn request_close(&mut self, id: CardId) -> Task<Message> {
        if let Some(save) = self.close_after_save(id) {
            return save;
        }
        self.close_or_prompt(id)
    }

    /// Closes `id`, or asks what to do with edits or work that keep it open.
    pub(super) fn close_or_prompt(&mut self, id: CardId) -> Task<Message> {
        if let Some(focus) = self.close_prompt_focus(id) {
            self.activate(id);
            self.closing = Some(id);
            self.close_confirmed = false;
            return iced::widget::operation::focus(widget::Id::new(focus)).map(cosmic::Action::App);
        }
        if self.exiting {
            // This tab is settled; shutdown closes it with the others once
            // every tab is, so cancelling a later prompt keeps it open.
            self.closing = None;
            self.close_confirmed = false;
            return self.continue_exit();
        }
        let active = self.active == Some(id);
        self.close_and_remember(id);
        let resume = self.resume_pending_files();
        if active {
            Task::batch([resume, self.focus_active_editor()])
        } else {
            resume
        }
    }

    pub(super) fn continue_exit(&mut self) -> Task<Message> {
        if self.note_operation_recovery_close_blocked() {
            self.exiting = false;
            self.notice = Some(
                "Finish or resolve retained file operations before closing this window.".into(),
            );
            return Task::none();
        }

        // Settle every tab before closing any: a cancelled prompt must leave
        // the window exactly as it was.
        if let Some(id) = self
            .tabs
            .iter()
            .map(|tab| tab.id)
            .find(|id| self.close_prompt_focus(*id).is_some())
        {
            return self.request_close(id);
        }
        for id in self.tabs.iter().map(|tab| tab.id).collect::<Vec<_>>() {
            self.remove_tab(id);
        }
        let reaped = self.lsp.begin_shutdown();
        cosmic::task::future(async move {
            reaped.await;
            Message::Reaped
        })
    }

    /// Rewraps every open tab for the wrap settings, and saves them.
    pub(super) fn apply_wrap(&mut self) -> Task<Message> {
        let wrap = self.settings.editor_wrap();
        for tab in &mut self.tabs {
            tab.runtime.set_wrap(wrap);
        }
        self.save_settings(false)
    }

    pub(super) fn save_settings(&mut self, reset: bool) -> Task<Message> {
        if !self.settings_writable {
            self.notice = Some(SETTINGS_UNWRITABLE.into());
            return Task::none();
        }
        // Preference changes are low frequency. One ordered atomic write avoids
        // competing snapshots overwriting newer values.
        preference_task(self.capture_settings(reset))
    }

    /// Captures the settings to write; `reset` marks a Reset all, which
    /// replaces the file whole.
    pub(super) fn capture_settings(&mut self, reset: bool) -> PreferenceSave {
        if reset {
            self.settings_resets += 1;
        }
        let write = self.settings_write();
        self.capture_preference(PreferenceWrite::Settings(write))
    }

    pub(super) fn settings_write(&self) -> SettingsWrite {
        SettingsWrite {
            settings: self.settings.clone(),
            resets: self.settings_resets,
        }
    }

    pub(super) fn set_language_server_assistance(&mut self, enabled: bool) -> Task<Message> {
        if self.language_server_assistance == enabled {
            return Task::none();
        }
        self.language_server_assistance = enabled;
        let ids: Vec<_> = self.tabs.iter().map(|tab| tab.id).collect();
        let mut tasks = Vec::new();
        if enabled {
            for id in ids {
                self.tab_mut(id).unwrap().runtime.resync_lsp();
                tasks.push(self.drain(id));
            }
        } else {
            for id in ids {
                self.close_document(id);
            }
            // No server will report on any open file, a Reload's included.
            for tab in &mut self.tabs {
                tab.problems_shown = false;
                tab.lsp_path = None;
            }
            // Re-enabling assistance waits for these outgoing processes before
            // launching replacements under a new admission cap.
            let predecessor = self.lsp.begin_shutdown();
            self.lsp = LspManager::new(self.settings.language_servers.clone())
                .with_lifecycle(
                    self.settings.lsp_idle_timeout_seconds,
                    self.settings.lsp_max_sessions,
                )
                .after_shutdown(predecessor);
            tasks.push(self.lsp_next());
        }
        if self.settings_writable {
            let settings = self.settings_write();
            tasks.push(preference_task(self.capture_preference(
                PreferenceWrite::Assistance { settings, enabled },
            )));
        } else {
            self.notice = Some(
                "Repair the settings file before saving the language-server assistance preference."
                    .into(),
            );
        }
        Task::batch(tasks)
    }

    pub(super) fn close_notices(&mut self) -> Task<Message> {
        if !self.notices_open {
            return Task::none();
        }
        self.notices_open = false;
        self.resume_pending_files()
    }

    /// Closes the notices as Escape and their Close control do: back on the
    /// control that opened them.
    pub(super) fn dismiss_notices(&mut self, opener: widget::Id) -> Task<Message> {
        if !self.notices_open {
            return Task::none();
        }
        Task::batch([
            self.close_notices(),
            cagents_ui_kit::ui_controls::return_focus(opener).map(cosmic::Action::App),
        ])
    }

    /// Whether there is a notice to show and dismiss.
    pub(super) fn has_notices(&self) -> bool {
        self.notice.is_some() || self.tabs.iter().any(|tab| tab.lsp_error.is_some())
    }

    /// The last notice cleared on its own while the popover was open, which
    /// takes "Dismiss notices" away with it. The keyboard on it would be left
    /// nowhere, so the popover's close button, where opening it puts the
    /// keyboard, takes it; focus already elsewhere, such as in the editor,
    /// stays there.
    pub(super) fn keep_focus_in_emptied_notices(&self, had_notices: bool) -> Task<Message> {
        if !(had_notices && self.notices_open && !self.has_notices()) {
            return Task::none();
        }
        cagents_ui_kit::workspace_widget::focus_if_unheld(widget::Id::new(NOTICES_CLOSE_ID))
            .map(cosmic::Action::App)
    }

    pub(super) fn notices_control(&self) -> Option<Element<'_, Message>> {
        let has_notices = self.has_notices();
        if !has_notices && !self.notices_open {
            return None;
        }
        let anchor = icon_button(
            if has_notices {
                Icon::Warning
            } else {
                Icon::Info
            },
            if has_notices {
                "Notices — errors need attention"
            } else {
                "Notices"
            },
        )
        .id(widget::Id::new(NOTICES_CONTROL_ID))
        .selected(self.notices_open)
        .on_press_maybe((self.notices_open || !self.modal_open()).then_some(Message::Notices));
        let content = self.notices_open.then(|| {
            let mut details = Vec::new();
            if let Some(notice) = &self.notice {
                details.push(widget::text::title4("Editor notice").into());
                details.push(
                    widget::text::body(notice)
                        .wrapping(iced::widget::text::Wrapping::WordOrGlyph)
                        .into(),
                );
            }
            for tab in &self.tabs {
                if let Some(error) = &tab.lsp_error {
                    details.push(
                        widget::text::title4(format!("Language-server error: {}", tab.title))
                            .wrapping(iced::widget::text::Wrapping::WordOrGlyph)
                            .into(),
                    );
                    details.push(
                        widget::text::body(error)
                            .wrapping(iced::widget::text::Wrapping::WordOrGlyph)
                            .into(),
                    );
                }
            }
            if !has_notices {
                details.push(widget::text::body("No notices.").into());
            }
            widget::column::with_children(vec![
                widget::row::with_children(vec![
                    widget::text::title3("Notices").width(Length::Fill).into(),
                    icon_button(Icon::Close, "Close notices")
                        .chord(Some("Escape"))
                        .on_press(Message::DismissNotices(widget::Id::new(NOTICES_CONTROL_ID)))
                        .id(widget::Id::new(NOTICES_CLOSE_ID))
                        .into(),
                ])
                .align_y(iced::Alignment::Center)
                .into(),
                widget::scrollable(
                    widget::column::with_children(details)
                        .spacing(10)
                        .padding(design::with_vertical_rail(iced::Padding::ZERO)),
                )
                .id(widget::Id::new("ceditor.notices.details"))
                .direction(iced::widget::scrollable::Direction::Vertical(
                    design::scrollbar(),
                ))
                .height(280)
                .into(),
            ])
            // A notice that clears itself while the popover is open leaves
            // nothing to dismiss, so the command goes rather than greying out.
            .push_maybe(has_notices.then(|| {
                ui_controls::button::secondary("Dismiss notices").on_press(Message::Dismiss)
            }))
            .spacing(12)
            .padding(10)
            .width(420)
            .into()
        });
        Some(popover(
            anchor,
            content,
            widget::popover::Position::Bottom,
            cagents_ui_kit::ui_controls::Close::new(
                Message::CloseNotices,
                widget::Id::new(NOTICES_CONTROL_ID),
                Message::DismissNotices,
            ),
        ))
    }

    /// Colours every tab's code in the palette the settings resolve to, and
    /// asks again for the comparison on screen so it is not left empty until
    /// the next refresh.
    pub(super) fn recolour_code(&mut self) -> Task<Message> {
        let theme = self.settings.syntax_theme();
        Task::batch(
            self.tabs
                .iter_mut()
                .map(|tab| {
                    tab.runtime.set_syntax_theme(theme);
                    tab.review.set_syntax_theme(theme);
                    repository_task(tab.runtime.refresh_diff_presentation(tab.id))
                })
                .collect::<Vec<_>>(),
        )
    }

    pub(super) fn appearance(&mut self) -> Task<Message> {
        let theme =
            cagents_ui_kit::theme::resolve_theme(self.settings.app_theme, self.core.system_theme());
        let documents = self.retone_documents(&theme);
        Task::batch([
            cosmic::command::set_theme(theme),
            documents,
            Task::done(cosmic::Action::Cosmic(cosmic::app::Action::ScaleFactor(
                self.settings.ui_scale,
            ))),
        ])
    }

    /// Re-renders every open document page for `theme`.
    ///
    /// A page's colours are rasterized into it, so the shell changing from
    /// light to dark leaves exactly the glaring white sheet the adapted tone
    /// exists to prevent until the page is rendered again. The theme is
    /// passed rather than read from the global, because the global is set by
    /// the command this is issued alongside and a page rendered for the
    /// outgoing theme would be no better than not rendering one at all.
    pub(super) fn retone_documents(&mut self, theme: &cosmic::Theme) -> Task<Message> {
        Task::batch(
            self.tabs
                .iter_mut()
                .map(|tab| repository_task(tab.runtime.retone_document(tab.id, theme)))
                .collect::<Vec<_>>(),
        )
    }

    /// Renders the open document pages again for the theme now in force.
    ///
    /// The theme is read from the global here, which is the one case where
    /// that is the right source: the shell's change has already been applied
    /// to it by the time anything asks this.
    pub(super) fn flush_document_tone(&mut self) -> Task<Message> {
        if !std::mem::take(&mut self.document_tone_stale) {
            return Task::none();
        }
        let theme = cosmic::theme::active();
        self.retone_documents(&theme)
    }

    /// Notices that the shell went from light to dark, or back.
    ///
    /// This watches the same configuration libcosmic watches, because the
    /// hook libcosmic offers for it hands back a task that libcosmic itself
    /// then discards on the path a light or dark flip actually takes.
    pub(super) fn document_tone_subscription(&self) -> Subscription<Message> {
        self.core
            .watch_config::<cosmic::cosmic_theme::ThemeMode>(cosmic::cosmic_theme::THEME_MODE_ID)
            .map(|_| Message::DocumentToneStale)
    }

    pub(super) fn can_refresh_visible(&self) -> bool {
        self.window_focused && !self.modal_open() && !self.exiting && self.current().is_some()
    }

    /// Whether the pull requests panel, with its list or review, is shown.
    pub(super) fn reviewing(&self) -> bool {
        self.sidebar_open && self.sidebar_panel == WorktreePanel::PullRequests
    }

    pub(super) fn refresh_visible(&mut self) -> Task<Message> {
        if !self.can_refresh_visible() {
            return Task::none();
        }
        let id = self.active.unwrap();
        let tab = self.tab_mut(id).unwrap();
        let files = repository_task(tab.runtime.refresh_visible(id));
        let review = if self.reviewing() {
            self.handle_review(
                id,
                pull_request_review::Action::RefreshIfDue(std::time::Instant::now()),
            )
        } else {
            Task::none()
        };
        Task::batch([files, review, self.refresh_snapshot(id, false)])
    }

    pub(super) fn watches_review_requests(&self) -> bool {
        self.tabs
            .iter()
            .any(|tab| tab.review.review_request_repository().is_some())
    }

    /// The review tick slows while the window is in the background, and
    /// `time::every` waits a full interval before its first tick, so a
    /// returning user gets one read pass now instead of after the next tick.
    pub(super) fn review_requests_focus_regained(&mut self) -> Task<Message> {
        if !self.watches_review_requests() {
            return Task::none();
        }
        self.update_review_requests(pull_request_review::request_ui::monitor::Action::Tick)
    }

    pub(super) fn update_review_requests(
        &mut self,
        action: pull_request_review::request_ui::monitor::Action,
    ) -> Task<Message> {
        let repositories = self
            .tabs
            .iter()
            .filter_map(|tab| tab.review.review_request_repository().cloned())
            .collect::<Vec<_>>();
        let task = self
            .review_requests
            .update_observing(
                action,
                repositories,
                cagents::notifications::Application::Ceditor,
            )
            .map(Message::ReviewRequests)
            .map(cosmic::Action::App);
        let report = self.report_review_requests();
        for tab in &mut self.tabs {
            tab.review
                .sync_review_requests(self.review_requests.snapshots());
        }
        Task::batch([task, report])
    }

    pub(super) fn refresh(&mut self, id: CardId) -> Task<Message> {
        let Some(tab) = self.tab_mut(id) else {
            return Task::none();
        };
        let files = repository_task(tab.runtime.refresh_after_mutation(id));
        Task::batch([files, self.refresh_snapshot(id, true)])
    }

    pub(super) fn refresh_snapshot(&mut self, id: CardId, force: bool) -> Task<Message> {
        let Some(tab) = self.tab_mut(id).filter(|tab| tab.git) else {
            return Task::none();
        };
        if tab.snapshot_loading {
            tab.snapshot_refresh_pending |= force;
            return Task::none();
        }
        tab.snapshot_loading = true;
        let root = tab.runtime.descriptor.worktree.clone();
        cosmic::task::future(async move {
            let result = tokio::task::spawn_blocking(move || {
                RepositoryService::system("git")
                    .snapshot(&root, &CancellationToken::default())
                    .map_err(|error| error.to_string())
            })
            .await
            .map_err(|error| error.to_string())
            .and_then(|result| result);
            Message::Snapshot(id, result)
        })
    }

    /// Hands a link to the desktop's opener. The exit status comes back as a
    /// notice because the shell has no browser of its own.
    pub(super) fn open_external_link(uri: String) -> Task<Message> {
        cosmic::task::future(async move {
            let result = tokio::task::spawn_blocking(move || {
                let status = std::process::Command::new("xdg-open").arg(uri).status()?;
                if status.success() {
                    Ok(())
                } else {
                    Err(std::io::Error::other(format!(
                        "Link opener exited with {status}"
                    )))
                }
            })
            .await;
            Message::SettingsSaved(
                result
                    .map_err(|error| error.to_string())
                    .and_then(|result| result.map_err(|error| error.to_string())),
            )
        })
    }

    /// Routes one review action to a tab and carries out what the review
    /// asks of the shell: which committed file the tab's runtime shows, and
    /// which link to open.
    pub(super) fn handle_review(
        &mut self,
        id: CardId,
        action: pull_request_review::Action,
    ) -> Task<Message> {
        if self.modal_open() && !action.allowed_while_modal() {
            return Task::none();
        }
        let Some(tab) = self.tab_mut(id) else {
            return Task::none();
        };
        let action = match action {
            pull_request_review::Action::Select(number) => match tab.review.listed_target(number) {
                Some(target) => pull_request_review::Action::Open(target),
                None => return Task::none(),
            },
            action => action,
        };
        let updated = tab
            .review
            .update(action)
            .map(move |action| Message::PullRequestReview(id, action))
            .map(cosmic::Action::App);
        Task::batch([updated, self.apply_review_effects(id)])
    }

    /// Carries out what a tab's review asked of the shell since the last
    /// drain. Every path that drives the review ends here, including the
    /// re-sourcing a snapshot triggers, so nothing waits in the outbox for
    /// the next keystroke.
    pub(super) fn apply_review_effects(&mut self, id: CardId) -> Task<Message> {
        self.invalidate_stale_checkout();
        let Some(tab) = self.tab_mut(id) else {
            return Task::none();
        };
        let applied = tab.review.apply_repository_effects(id, &mut tab.runtime);
        let mut tasks: Vec<Task<Message>> = applied
            .repository_tasks
            .into_iter()
            .map(repository_task)
            .collect();
        for url in applied.open_urls {
            tasks.push(Self::open_external_link(url.to_string()));
        }
        if let Some(target) = applied.checkout {
            self.begin_review_checkout(id, target);
        }
        if let Some(path) = applied.open_checkout {
            self.selection_epoch = self.selection_epoch.wrapping_add(1);
            tasks.push(Self::open(path, self.selection_epoch));
        }
        Task::batch(tasks)
    }

    /// Gives the keyboard to the active tab's document: its buffer in Edit,
    /// or its rendered preview, which pages from the keyboard.
    pub(super) fn focus_active_editor(&self) -> Task<Message> {
        let Some(id) = self.active else {
            return Task::none();
        };
        self.tab(id).map_or_else(Task::none, |tab| {
            tab.runtime.focus_content(id).map(cosmic::Action::App)
        })
    }

    pub(super) fn find_is_open(&self) -> bool {
        self.current().is_some_and(|tab| tab.runtime.find_is_open())
    }

    /// The shared query widget owns Return using actual native focus; the
    /// shell only routes Find commands that remain outside native inputs.
    pub(super) fn handle_find_key(
        &mut self,
        event: &keyboard::Event,
        captured: bool,
    ) -> Option<Task<Message>> {
        let tab = self.current()?;
        if !tab.runtime.find_is_open() {
            return None;
        }
        let card = tab.id;
        let keyboard::Event::KeyPressed {
            key: keyboard::Key::Named(key),
            modifiers,
            ..
        } = event
        else {
            return None;
        };
        if modifiers.control() || modifiers.alt() || modifiers.logo() {
            return None;
        }
        let action = match key {
            keyboard::key::Named::Escape if !captured => RepositoryAction::CloseFind { card },
            keyboard::key::Named::F3 => {
                if modifiers.shift() {
                    RepositoryAction::FindPrevious { card }
                } else {
                    RepositoryAction::FindNext { card }
                }
            }
            _ => return None,
        };
        Some(self.update(Message::Repository(action)))
    }

    /// The keys the quick-open palette owns.
    ///
    /// Quick open counts as a modal, which blocks the shortcut table, so this
    /// runs before that guard. Held arrows repeat, as in any result list.
    pub(super) fn handle_quick_open_key(
        &mut self,
        event: &keyboard::Event,
    ) -> Option<Task<Message>> {
        let keyboard::Event::KeyPressed { key, .. } = event else {
            return None;
        };
        // The palette's own chords switch between files and lines, or close
        // it, while it holds the keyboard.
        match self.pressed_shortcut(event) {
            Some(EditorShortcut::QuickOpen) => return Some(self.update(Message::QuickOpen)),
            Some(EditorShortcut::GoToLine) => return Some(self.update(Message::GoToLine)),
            _ => {}
        }
        match key {
            keyboard::Key::Named(keyboard::key::Named::ArrowDown) => {
                Some(self.update(Message::QuickOpenNext))
            }
            keyboard::Key::Named(keyboard::key::Named::ArrowUp) => {
                Some(self.update(Message::QuickOpenPrevious))
            }
            keyboard::Key::Named(keyboard::key::Named::Enter) => {
                Some(self.update(Message::QuickOpenActivate))
            }
            _ => None,
        }
    }

    pub(super) fn stage(&mut self, id: CardId, stage: bool) -> Task<Message> {
        let Some(tab) = self.tab(id) else {
            return Task::none();
        };
        let Some(selection) = tab.runtime.selected_staging_selection(stage) else {
            return Task::none();
        };
        self.stage_selection(id, stage, vec![selection])
    }

    pub(super) fn stage_hunk(
        &mut self,
        id: CardId,
        hunk: &cagents_ui_kit::diff_view::HunkRef,
        stage: bool,
    ) -> Task<Message> {
        let Some(staging) = self
            .tab(id)
            .and_then(|tab| tab.runtime.hunk_staging(hunk, stage))
        else {
            return Task::none();
        };
        let request = match staging {
            HunkStaging::File(selection) => {
                return self.stage_selection(id, stage, vec![selection]);
            }
            HunkStaging::Patch(request) => request,
        };
        let kind = if stage {
            MutationKind::Stage
        } else {
            MutationKind::Unstage
        };
        if self.begin_mutation(id, kind).is_none() {
            return Task::none();
        }
        cosmic::task::future(async move {
            let result = tokio::task::spawn_blocking(move || {
                Index::new(&RepositoryService::system("git"))
                    .apply_index_patch(&request, &CancellationToken::default())
            })
            .await
            .map_err(|error| error.to_string())
            .and_then(|result| result.map_err(|error| error.to_string()));
            Message::Mutation(id, result)
        })
    }

    /// A worktree may have several file tabs. Guard and refresh all of them,
    /// including unsaved buffers that are not currently visible.
    pub(super) fn begin_mutation(&mut self, id: CardId, kind: MutationKind) -> Option<PathBuf> {
        let tab = self.tab(id)?;
        if !tab.git {
            return None;
        }
        let root = tab.runtime.descriptor.worktree.clone();
        if self.tabs.iter().any(|tab| {
            tab.runtime.descriptor.worktree == root
                && (tab.mutation.is_some() || tab.runtime.blocks_navigation())
        }) {
            self.notice = Some("Save open files and wait for pending Git operations before changing this worktree.".into());
            return None;
        }
        for tab in &mut self.tabs {
            if tab.runtime.descriptor.worktree == root {
                tab.mutation = Some(kind);
                tab.runtime.index_mutation_started();
                if let Some(source) = tab.sidebar.source_control.as_mut() {
                    source.set_mutation(Some(kind));
                }
            }
        }
        Some(root)
    }

    pub(super) fn finish_mutation(&mut self, id: CardId, notice: Option<String>) -> Task<Message> {
        self.notice = notice;
        let Some(root) = self
            .tab(id)
            .map(|tab| tab.runtime.descriptor.worktree.clone())
        else {
            return Task::none();
        };
        let mut affected = Vec::new();
        for tab in &mut self.tabs {
            if tab.runtime.descriptor.worktree == root {
                tab.mutation = None;
                tab.runtime.index_mutation_finished();
                if let Some(source) = tab.sidebar.source_control.as_mut() {
                    source.set_mutation(None);
                }
                affected.push(tab.id);
            }
        }
        let mut tasks = affected
            .into_iter()
            .map(|id| self.refresh(id))
            .collect::<Vec<_>>();
        if self.close_confirmed
            && let Some(closing) = self.closing
            && self
                .tab(closing)
                .is_some_and(|tab| tab.mutation.is_none() && !tab.runtime.blocks_navigation())
        {
            tasks.push(self.request_close(closing));
        }
        Task::batch(tasks)
    }
    pub(super) fn stage_selection(
        &mut self,
        id: CardId,
        stage: bool,
        selection: Vec<PathSelection>,
    ) -> Task<Message> {
        if selection.is_empty() {
            return Task::none();
        }
        let kind = if stage {
            MutationKind::Stage
        } else {
            MutationKind::Unstage
        };
        let Some(root) = self.begin_mutation(id, kind) else {
            return Task::none();
        };
        cosmic::task::future(async move {
            let refused = selection.clone();
            let result = tokio::task::spawn_blocking(move || {
                let service = RepositoryService::system("git");
                let token = CancellationToken::default();
                if stage {
                    Index::new(&service).stage(
                        &StageRequest {
                            worktree: root,
                            selection,
                        },
                        &token,
                    )
                } else {
                    Index::new(&service).unstage(
                        &UnstageRequest {
                            worktree: root,
                            selection,
                        },
                        &token,
                    )
                }
            })
            .await
            .map_err(|error| error.to_string())
            .and_then(|result| result.map_err(|error| error.to_string()));
            match result {
                Ok(MutationOutcome::NotApplied {
                    failure: MutationFailure::ConflictMarkers { paths },
                }) => Message::StageNeedsConfirmation(id, refused, paths),
                result => Message::Mutation(id, result),
            }
        })
    }

    /// Runs one Changes-panel command that reports a [`MutationOutcome`].
    pub(super) fn git_command(
        &mut self,
        id: CardId,
        kind: MutationKind,
        run: impl FnOnce(&RepositoryService, &Path) -> Result<MutationOutcome, RepositoryError>
        + Send
        + 'static,
    ) -> Task<Message> {
        self.git_command_reporting(id, kind, run, move |result| Message::Mutation(id, result))
    }

    /// A Git step that may commit the tab's draft, `submitted`: the draft
    /// is settled once the step is applied, as a commit's is.
    pub(super) fn git_step(
        &mut self,
        id: CardId,
        kind: MutationKind,
        submitted: String,
        run: impl FnOnce(&RepositoryService, &Path) -> Result<MutationOutcome, RepositoryError>
        + Send
        + 'static,
    ) -> Task<Message> {
        self.git_command_reporting(id, kind, run, move |result| {
            Message::Stepped(id, submitted, result)
        })
    }

    pub(super) fn git_command_reporting(
        &mut self,
        id: CardId,
        kind: MutationKind,
        run: impl FnOnce(&RepositoryService, &Path) -> Result<MutationOutcome, RepositoryError>
        + Send
        + 'static,
        report: impl FnOnce(Result<MutationOutcome, String>) -> Message + Send + 'static,
    ) -> Task<Message> {
        let Some(root) = self.begin_mutation(id, kind) else {
            return Task::none();
        };
        cosmic::task::future(async move {
            let result =
                tokio::task::spawn_blocking(move || run(&RepositoryService::system("git"), &root))
                    .await
                    .map_err(|error| error.to_string())
                    .and_then(|result| result.map_err(|error| error.to_string()));
            report(result)
        })
    }
}
