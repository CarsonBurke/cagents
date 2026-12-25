use super::*;
use cagents::repository::editor_file::names_kept_version;

/// Says after a copy was saved that `original` still has its edits.
fn still_in(original: &Path) -> String {
    let name = original.file_name().unwrap_or_default().to_string_lossy();
    format!(" Your unsaved edits are still in {name} too.")
}

/// Says that a crash could still take the copy at `path`, and with `still`
/// where the edits are.
fn unconfirmed_copy(path: &Path, still: &str) -> String {
    format!(
        "Saved {}, but the disk didn\u{2019}t confirm it.{still}",
        path.display()
    )
}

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

    #[cfg(test)]
    pub(super) fn resolve_startup(paths: Vec<crate::preferences::StartupPath>) -> Vec<RestoredTab> {
        OpenBatch::new(RepositoryService::system("git")).restore(paths)
    }

    /// Reopens the saved tabs, then what the command line named, sharing
    /// one snapshot per repository between them.
    pub(super) fn restore_session(
        paths: Vec<crate::preferences::StartupPath>,
        targets: Vec<crate::launch::Target>,
    ) -> Task<Message> {
        cosmic::task::future(async move {
            // Resolve in durable order, not background-task completion order.
            // An unavailable entry never prevents the remaining files opening.
            let (restored, launched) = tokio::task::spawn_blocking(move || {
                let mut batch = OpenBatch::new(RepositoryService::system("git"));
                let restored = batch.restore(paths);
                (restored, Self::resolve_targets(&mut batch, targets))
            })
            .await
            .unwrap_or_else(|error| {
                let failed = RestoredTab {
                    focus: false,
                    view: None,
                    opened: Err(error.to_string()),
                };
                (vec![failed], Vec::new())
            });
            Message::SessionOpened(0, restored, launched)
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
        let mut views: Vec<_> = self
            .tabs
            .iter()
            .map(|tab| Self::saved_view(tab).filter(|view| *view != Default::default()))
            .collect();
        while views.last() == Some(&None) {
            views.pop();
        }
        let size = self.window_normal_size;
        let window = (size.width.is_finite() && size.height.is_finite()).then_some(
            crate::preferences::WindowGeometry {
                width: size.width,
                height: size.height,
                maximized: self.window_maximized,
            },
        );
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
            views,
            window,
        }
    }

    /// Where the file `tab` holds was left, which is the file the session
    /// reopens it on: its caret, selection and scroll, whether it shows its
    /// preview (and its preview scroll), and whether Find is open (and its
    /// query). A tab on a folder, or on a change, has none.
    pub(super) fn saved_view(tab: &Tab) -> Option<crate::preferences::TabView> {
        use crate::preferences::TabView;
        // A preview or Find bar asked for and not yet shown, as on a tab
        // restored in the background and never visited.
        let preview_pending = tab
            .pending_preview_scroll
            .or_else(|| (tab.pending_fragment.as_deref() == Some("")).then_some(0.0));
        let find_pending = tab
            .pending_find
            .as_deref()
            .map(TabView::sanitize_find_query);
        if let Some(pending) = &tab.pending_file {
            let OpenOrigin::Initial(editor) = pending.origin else {
                return None;
            };
            return pending.change.is_none().then_some(TabView {
                editor,
                preview: preview_pending.is_some(),
                preview_scroll: preview_pending.and_then(TabView::sanitize_preview_scroll),
                find: find_pending,
            });
        }
        tab.owned_file.as_ref()?;
        let runtime = &tab.runtime;
        let preview_live = runtime.preview_surface_visible();
        let preview = preview_pending.is_some() || preview_live;
        let preview_scroll = if preview_live {
            runtime
                .preview_scroll()
                .and_then(TabView::sanitize_preview_scroll)
        } else {
            preview_pending.and_then(TabView::sanitize_preview_scroll)
        };
        let find = find_pending.or_else(|| runtime.find_query().map(TabView::sanitize_find_query));
        Some(TabView {
            editor: runtime
                .navigation()
                .and_then(|navigation| navigation.editor),
            preview,
            preview_scroll,
            find,
        })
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
        if self.exiting || self.restoring_session || !self.owns_session {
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
        if self.exiting || self.restoring_session || !self.owns_session {
            return;
        }
        // A matching captured snapshot may still be waiting in the blocking
        // pool, or its write may have failed. A fresh generation fences both.
        let session = self.session();
        self.saved_session = session.clone();
        let save = self.capture_preference(PreferenceWrite::Session(session));
        if let Err(error) = save.run() {
            self.push_notice(error);
        }
    }

    pub(super) fn add(&mut self, opened: Opened, focus: bool) -> Task<Message> {
        self.add_at(opened, focus, None)
    }

    /// Adds a saved tab, its file opening as it was left.
    pub(super) fn add_restored(
        &mut self,
        opened: Opened,
        focus: bool,
        view: crate::preferences::TabView,
    ) -> Task<Message> {
        let count = self.tabs.len();
        let task = self.add_at(opened, focus, view.editor);
        if self.tabs.len() > count
            && let Some(tab) = self.tabs.last_mut()
        {
            if view.preview {
                tab.pending_preview_scroll = Some(view.sanitized_preview_scroll().unwrap_or(0.0));
            }
            tab.pending_find = view.sanitized_find();
        }
        task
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
            } else if !self.restoring_session {
                self.tell_open_behind(owner);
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
            reveal: None,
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
        runtime.set_auto_close(self.settings.editor_auto_close);
        drop(runtime.set_wrap(self.settings.editor_wrap()));
        runtime.set_line_height(self.settings.terminal_line_height);
        runtime.set_syntax_theme(self.settings.syntax_theme());
        runtime.set_find_preferences(
            self.settings.editor_find_options,
            self.settings.editor_replace_preserve_case,
        );
        runtime.set_diff_ignore_whitespace(self.settings.diff_ignore_whitespace);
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
        let (file_symlinks, root_symlinks) = if opened.file.is_some() {
            (opened.symlinks, Vec::new())
        } else {
            (Vec::new(), opened.symlinks)
        };
        let mut navigation = SidebarState::default();
        let pending_file = opened.file.map(|path| PendingFile {
            origin: OpenOrigin::Initial(editor),
            canonical: Some(opened.root.join(&path)),
            symlinks: file_symlinks,
            path,
            request: 0,
            line: None,
            change: None,
            awaits_save: false,
            focus_editor: true,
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
            pending_preview_scroll: None,
            pending_find: None,
            owned_file: None,
            opened_symlinks: Vec::new(),
            root_symlinks,
            next_open: 1,
            files_loaded: false,
            git,
            note: untitled,
            attachment: AttachmentState::default(),
            lsp_error: None,
            locations: None,
            problems_shown: false,
            lsp_path: None,
            open_buffer_path: None,
            mutation,
            snapshot_loading: false,
            snapshot_refresh_pending: false,
            close_when_saved: false,
            leaving_for_folder: None,
            discard_on_exit: false,
            deleted: false,
            carried_text: None,
            pending_sidebar_focus: None,
            suppress_editor_focus: None,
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
            .find(|tab| tab.shown_file() == Some(canonical))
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

    /// Whether saving `tab` asks where: an untitled note, or a file deleted
    /// from the sidebar with its edits still in the tab.
    pub(super) fn saves_as(&self, tab: &Tab) -> bool {
        self.tab_is_untitled(tab) || tab.deleted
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
        if let Some(text) = self.tab(id).and_then(|tab| tab.runtime.written_text()) {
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
        self.typed_since_asking = false;
        let Some(directory) = self.untitled_root() else {
            return self.push_answer("ceditor configuration directory is unavailable".into());
        };
        let path = match allocate_untitled_path(&directory) {
            Ok(path) => path,
            Err(error) => return self.push_answer(error),
        };
        let file = path
            .file_name()
            .map(PathBuf::from)
            .expect("allocated untitled path has a file name");
        if !self.owns_session {
            self.notes_created.insert(path);
        }
        self.selection_epoch = self.selection_epoch.wrapping_add(1);
        self.add(
            Opened {
                root: directory,
                file: Some(file),
                snapshot: None,
                language: None,
                symlinks: Vec::new(),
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
            self.set_notice(
                NoticeSource::ImageCopy,
                Some("That image is no longer shown. Open it again to copy it.".into()),
            );
            return close;
        };
        if !image_clipboard::supported() {
            self.set_notice(
                NoticeSource::ImageCopy,
                Some(image_clipboard::UNSUPPORTED.into()),
            );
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

    /// Shows the file of tab `id` in the file manager, for one that has no
    /// view here.
    pub(super) fn show_in_file_manager(&mut self, id: CardId) -> Task<Message> {
        let Some(path) = self
            .tab(id)
            .filter(|tab| !tab.runtime.files_on_device())
            .and_then(|tab| {
                let path = tab.runtime.selected_path()?;
                Some(tab.runtime.descriptor.worktree.join(path))
            })
        else {
            return Task::none();
        };
        self.typed_since_asking = false;
        cosmic::task::future(async move {
            Message::FileRevealed(cagents_ui_kit::file_manager::reveal(&path).await)
        })
    }

    /// Whether tab `id` still shows `original`, a file being saved as
    /// another, so that its live text stands for what was saved.
    fn still_shows(&self, id: CardId, original: &Path) -> bool {
        self.tab(id).is_some_and(|tab| {
            !self.saves_as(tab)
                && tab.runtime.has_editable_document()
                && tab.shown_file() == Some(original)
        })
    }

    /// Asks where to save tab `id`. A note or a deleted file moves to the
    /// chosen file; any other file keeps its tab, and its edits until they
    /// are in the copy: see [`Self::open_saved_copy`].
    pub(super) fn save_as(&mut self, id: CardId) -> Task<Message> {
        let Some(tab) = self
            .tab(id)
            .filter(|tab| self.saves_as(tab) || tab.runtime.has_editable_document())
        else {
            return Task::none();
        };
        let original = if self.saves_as(tab) {
            None
        } else {
            let Some(file) = tab.shown_file() else {
                return Task::none();
            };
            Some(file.to_path_buf())
        };
        // A file is offered its own name, in its folder, or in the nearest
        // one that is still there.
        let file = (!self.tab_is_untitled(tab))
            .then(|| tab.owned_file.clone())
            .flatten();
        let folder = file.as_deref().and_then(|file| {
            file.ancestors()
                .skip(1)
                .find(|folder| folder.is_dir())
                .map(Path::to_path_buf)
        });
        let file_name = file
            .as_deref()
            .or(tab
                .pending_file
                .as_ref()
                .map(|pending| pending.path.as_path()))
            .or(tab.owned_file.as_deref())
            .and_then(|path| path.file_name())
            .map(|name| name.to_string_lossy().into_owned())
            .unwrap_or_else(|| "Untitled".into());
        let file_name = if file.is_some() {
            file_name
        } else {
            suggested_note_name(
                file_name,
                Self::tab_language(tab),
                tab.runtime.reads_as_markdown(),
            )
        };
        if self.pending_save_as.contains_key(&id) || self.opening_saved_notes.contains_key(&id) {
            return Task::none();
        }
        let pending = PendingSaveAs {
            original,
            scratch: self.untitled_scratch_path(id),
            text: self.untitled_text(id),
            language: self.tab(id).and_then(Self::tab_language),
            close: false,
            replaces: None,
        };
        self.pending_save_as.insert(id, pending);
        self.set_notice(NoticeSource::SaveAs, None);
        self.close_save_error = None;
        Self::choose_place(id, file.is_some(), folder, file_name)
    }

    /// Asks where to save, starting at `file_name` in `folder`. `named`
    /// says the text has a file already, which a note doesn't.
    fn choose_place(
        id: CardId,
        named: bool,
        folder: Option<PathBuf>,
        file_name: String,
    ) -> Task<Message> {
        cosmic::task::future(async move {
            let mut dialog = cosmic::dialog::file_chooser::save::Dialog::new()
                .title(if named { "Save as" } else { "Save note" }.to_owned())
                .file_name(file_name);
            if let Some(folder) = folder {
                dialog = dialog.directory(folder);
            }
            let place = chosen_save_path(dialog.save_file().await);
            // The chooser has asked before it answers with a file that exists.
            let replaces = place.as_ref().ok().and_then(Option::as_deref);
            let replaces = replaces.and_then(file_version);
            Message::SavedAs(id, place, replaces)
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
        // Closing the chooser is what the person did last.
        self.typed_since_asking = false;
        let asked_again = self
            .sourced_notices
            .get(&NoticeSource::SaveAs)
            .is_some_and(|notice| !notice.dismissed);
        let Some(result) = result.transpose() else {
            // Why it asked again is still all there is to know.
            return if asked_again {
                self.show_answer()
            } else {
                Task::none()
            };
        };
        // The list that opened to say so would keep the file behind it. The
        // person didn't close it, so its other notices may still be unread.
        let resumed =
            if asked_again && self.notices_answer && std::mem::take(&mut self.notices_open) {
                self.resume_pending_files()
            } else {
                Task::none()
            };
        self.set_notice(NoticeSource::SaveAs, None);
        self.close_save_error = None;
        let saved = match result {
            Ok(path) => self.save_at(id, pending, path),
            Err(error) => self.refuse_save_as(id, error),
        };
        Task::batch([resumed, saved])
    }

    /// Writes the text of tab `id` to the chosen `path` and opens it there.
    fn save_at(&mut self, id: CardId, mut pending: PendingSaveAs, path: PathBuf) -> Task<Message> {
        if self.untitled_root().is_some_and(|directory| {
            path.parent()
                .is_some_and(|parent| paths_equal(parent, &directory))
        }) {
            return self.refuse_save_as(id, "Choose a location outside Untitled notes.".into());
        }
        // Edits made while the chooser was open belong to the saved note: its
        // tab is about to close, so anything left out of the file would be lost.
        let open = match &pending.original {
            Some(original) => self.still_shows(id, original),
            None => {
                self.tab(id).is_some_and(|tab| self.saves_as(tab))
                    && match (self.untitled_scratch_path(id), &pending.scratch) {
                        (Some(current), Some(chosen)) => paths_equal(&current, chosen),
                        (current, chosen) => current == *chosen,
                    }
            }
        };
        // Choosing the file itself is an ordinary save of it, which asks
        // about a newer version on disk as one does.
        if open
            && pending
                .original
                .as_deref()
                .is_some_and(|original| paths_equal(&path, original))
        {
            self.close_confirmed |= self.closing == Some(id);
            return self.update(Message::Repository(RepositoryAction::Save {
                card: id,
                overwrite: false,
            }));
        }
        let (text, language) = if open {
            (
                self.untitled_text(id),
                self.tab(id).and_then(Self::tab_language),
            )
        } else {
            (std::mem::take(&mut pending.text), pending.language.take())
        };
        let written = match pending.replaces.take() {
            Some(version) => cagents_ui_kit::editor::replace_version(&path, version, &text),
            None => create_new_file(&path, &text)
                .map_err(ReplaceRefusal::Failed)
                .and_then(|made| made.ok_or(ReplaceRefusal::Changed)),
        };
        let Written { kept, unconfirmed } = match written {
            Ok(written) => written,
            // Not the file the reader agreed to replace, so the chooser asks
            // about the one there now.
            Err(ReplaceRefusal::Changed) => {
                let name = path.file_name().unwrap_or_default().to_string_lossy();
                // The chooser takes a link that leads nowhere for a new name.
                let why = if path.is_symlink() && !path.exists() {
                    "is a link to a file that doesn't exist"
                } else {
                    "changed after you chose it"
                };
                let again = format!(
                    "\u{201c}{name}\u{201d} {why}, so nothing was saved. Choose again where to save."
                );
                let said = if self.closing == Some(id) {
                    self.close_save_error = Some((id, again));
                    Task::none()
                } else {
                    self.set_notice(NoticeSource::SaveAs, Some(again));
                    self.show_answer()
                };
                let named =
                    pending.original.is_some() || self.tab(id).is_some_and(|tab| tab.deleted);
                let folder = path.parent().map(Path::to_path_buf);
                let place = Self::choose_place(id, named, folder, name.into_owned());
                self.pending_save_as.insert(
                    id,
                    PendingSaveAs {
                        text,
                        language,
                        ..pending
                    },
                );
                return Task::batch([said, place]);
            }
            Err(ReplaceRefusal::Failed(error)) => {
                let file = path.canonicalize().unwrap_or(path);
                let next = if self.closing == Some(id) {
                    "Choose another place."
                } else {
                    "Choose another place with Save as."
                };
                let reason = format!("Couldn’t save {}: {error}. {next}", file.display());
                return self.refuse_save_as(id, reason);
            }
        };
        let mut stayed = Task::none();
        if let Some(kept) = kept {
            self.push_notice(kept_version_notice(&path, &kept));
            // Nothing else says where that version is, so the window stays
            // open to say it.
            if self.exiting {
                stayed = self.cancel_exit();
            }
        }
        if let Some(original) = pending.original.as_deref().filter(|_| open)
            && self.closing == Some(id)
        {
            // Its edits are in the copy, which answers the prompt about them.
            if !unconfirmed && self.edits_are_in(id, &path) {
                return Task::batch([stayed, self.update(Message::DiscardClose)]);
            }
            let name = |path: &Path| {
                let name = path.file_name().unwrap_or_default();
                name.to_string_lossy().into_owned()
            };
            let reason = format!(
                "Saved {}{} {} still has its unsaved edits: discard them, or cancel and choose.",
                name(&path),
                if unconfirmed {
                    ", but the disk didn\u{2019}t confirm it."
                } else {
                    "."
                },
                name(original)
            );
            self.close_save_error = Some((id, reason));
            return stayed;
        }
        if self.exiting {
            // The prompt that is up is about another tab.
            if pending.original.is_some() {
                return Task::none();
            }
            if open && unconfirmed {
                return self.keep_unconfirmed(id, &path);
            }
            if open {
                self.remove_tab(id);
            }
            return self.continue_exit();
        }
        let view = self
            .tab(id)
            .filter(|_| open)
            .and_then(Self::saved_view)
            .unwrap_or_default();
        self.selection_epoch = self.selection_epoch.wrapping_add(1);
        if open && pending.original.is_none() {
            // Saved from the close prompt, the tab closes once the note's
            // writes settle rather than reopening as the file.
            self.opening_saved_notes
                .insert(id, pending.close && self.closing == Some(id));
        }
        let note = SavedNote {
            original: pending.original,
            card: id,
            selection_epoch: self.selection_epoch,
            scratch: pending.scratch,
            path: path.clone(),
            text,
            view,
            waits: 0,
            unconfirmed,
        };
        let opening = cosmic::task::future(async move {
            // The saved note reads as the reader chose, unless its new name
            // now decides its language.
            let result = tokio::task::spawn_blocking(move || Self::resolve_open(path))
                .await
                .map_err(|error| error.to_string())
                .and_then(|result| result)
                .map(|opened| Opened { language, ..opened });
            Message::NoteSaved(Box::new(note), result)
        });
        Task::batch([stayed, opening])
    }

    /// Whether tab `id` can give up its unsaved edits because the file at
    /// `path` holds them, and nothing else is about to write that file.
    fn edits_are_in(&self, id: CardId, path: &Path) -> bool {
        let Some(text) = self
            .tab(id)
            .filter(|tab| {
                // A newer version of its own file is still the reader's
                // choice, made in the notice above the text.
                tab.mutation.is_none()
                    && tab.runtime.can_abandon_unsaved_changes()
                    && !tab.runtime.has_save_conflict()
            })
            .and_then(|tab| tab.runtime.written_text())
        else {
            return false;
        };
        let edited_elsewhere = path
            .canonicalize()
            .ok()
            .and_then(|file| self.file_owner(&file))
            .and_then(|owner| self.tab(owner))
            .is_some_and(|tab| tab.runtime.blocks_navigation());
        !edited_elsewhere && std::fs::read(path).is_ok_and(|on_disk| on_disk == text.as_bytes())
    }

    /// Opens the file that `note.original` was saved as, in a tab beside it.
    ///
    /// The original keeps its edits until the copy is on screen with them:
    /// see [`Self::settle_saved_copies`].
    fn open_saved_copy(
        &mut self,
        note: SavedNote,
        original: &Path,
        result: Result<Opened, String>,
    ) -> Task<Message> {
        let first = original.file_name().unwrap_or_default().to_string_lossy();
        let opened = match result {
            Ok(opened) => opened,
            Err(error) => {
                let mut reason = format!(
                    "Saved {}, but couldn\u{2019}t open it: {error}.",
                    note.path.display()
                );
                if self.holds_edits(note.card, original) {
                    reason.push_str(&still_in(original));
                }
                return self.refuse_save_as(note.card, reason);
            }
        };
        // Text that is no longer unsaved was saved to the original, or
        // undone there.
        let edits = self
            .tab(note.card)
            .filter(|_| self.holds_edits(note.card, original))
            .and_then(|tab| tab.runtime.written_text());
        let mut unconfirmed = note.unconfirmed;
        let mut refused = None;
        // Typed while the copy was being opened.
        if let Some(text) = edits.as_deref().filter(|text| *text != note.text) {
            match note.write_since(text) {
                Ok(written) => {
                    unconfirmed |= written.unconfirmed;
                    if let Some(kept) = written.kept {
                        self.push_notice(kept_version_notice(&note.path, &kept));
                    }
                }
                Err(refusal) => {
                    let reason = match refusal {
                        ReplaceRefusal::Changed => {
                            "The file changed after your text was saved there.".into()
                        }
                        ReplaceRefusal::Failed(error) => {
                            format!("Couldn\u{2019}t save it: {error}.")
                        }
                    };
                    refused = Some(format!(
                        "{}: {reason} What you typed since is still in {first}.",
                        note.path.display()
                    ));
                }
            }
        }
        if unconfirmed && refused.is_none() && edits.is_some() {
            refused = Some(unconfirmed_copy(&note.path, &still_in(original)));
        }
        let focus = note.selection_epoch == self.selection_epoch;
        let count = self.tabs.len();
        let file = opened.file.as_ref().map(|file| opened.root.join(file));
        // Where the copy is comes with where the edits are, below, rather than
        // also as a file that is already open.
        let told_below = edits.is_some()
            && (!focus || self.modal_open())
            && file
                .as_deref()
                .is_some_and(|file| self.file_owner(file).is_some());
        let mut tasks = vec![if told_below {
            self.resume_pending_files()
        } else {
            self.add_at(opened, focus, note.view.editor)
        }];
        if self.tabs.len() > count {
            let mut tab = self.tabs.pop().expect("a tab was just added");
            if note.view.preview {
                tab.pending_preview_scroll =
                    Some(note.view.sanitized_preview_scroll().unwrap_or(0.0));
            }
            tab.pending_find = note.view.sanitized_find();
            let beside = self
                .tabs
                .iter()
                .position(|tab| tab.id == note.card)
                .map_or(self.tabs.len(), |index| index + 1);
            self.tabs.insert(beside, tab);
        }
        let copy = file.and_then(|file| self.file_owner(&file));
        // A tab that had the file open still shows what was there before.
        if let Some(card) = copy
            && self.tabs.len() == count
            && self.tab(card).is_some_and(|tab| {
                tab.pending_file.is_none()
                    && !tab.runtime.blocks_navigation()
                    && tab.runtime.written_text() != edits
            })
        {
            tasks.push(self.update(Message::Repository(RepositoryAction::Reload { card })));
        }
        // Last, since the open list would keep the copy in the background.
        if let Some(refused) = refused {
            tasks.push(self.refuse_save_as(note.card, refused));
        } else if let Some(copy) = copy.filter(|_| edits.is_some()) {
            self.saved_copies.push(SavedCopy {
                original: note.card,
                file: original.to_path_buf(),
                copy,
                path: note.path,
            });
        }
        Task::batch(tasks)
    }

    /// Whether tab `id` still shows `original` with edits that aren't in it.
    fn holds_edits(&self, id: CardId, original: &Path) -> bool {
        self.still_shows(id, original) && self.tab(id).is_some_and(|tab| tab.runtime.is_dirty())
    }

    /// Lets each file that was saved as another go back to its saved text
    /// once the copy is in front, as editable text with the same edits. It is
    /// one step that undo takes back, and the recovery copy goes with the
    /// edits. When the copy can't be shown, or the person went elsewhere, the
    /// edits stay and the answer says where the copy is.
    pub(super) fn settle_saved_copies(&mut self) -> Task<Message> {
        if self.saved_copies.is_empty() {
            return Task::none();
        }
        let mut tasks = Vec::new();
        for saved in std::mem::take(&mut self.saved_copies) {
            if !self.holds_edits(saved.original, &saved.file) {
                continue;
            }
            let in_front = self.active == Some(saved.copy);
            let opening = self
                .tab(saved.copy)
                .is_some_and(|tab| tab.pending_file.is_some() || tab.runtime.document_opening());
            let saving = self
                .tab(saved.original)
                .is_some_and(|tab| tab.runtime.is_saving());
            if in_front && (opening || saving) {
                self.saved_copies.push(saved);
                continue;
            }
            let text = |id| self.tab(id).and_then(|tab| tab.runtime.written_text());
            let shown = text(saved.copy);
            let same = shown == text(saved.original);
            let but = if !in_front {
                ""
            } else if shown.is_none() {
                ", but the editor can\u{2019}t show it"
            } else if !same {
                ", but its tab has other text"
            } else if self.edits_are_in(saved.original, &saved.path) {
                if self
                    .tab_mut(saved.original)
                    .is_some_and(|tab| tab.runtime.abandon_unsaved_changes())
                {
                    tasks.push(self.drain(saved.original));
                }
                continue;
            } else {
                ""
            };
            let answer = format!(
                "Saved {}{but}.{}",
                saved.path.display(),
                still_in(&saved.file)
            );
            tasks.push(self.refuse_save_as(saved.original, answer));
        }
        Task::batch(tasks)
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
        if let Some(original) = note.original.clone() {
            return self.open_saved_copy(note, &original, result);
        }
        let close = self.opening_saved_notes.remove(&note.card).unwrap_or(false);
        let focus = note.selection_epoch == self.selection_epoch;
        let shown = self.tab(note.card).is_some_and(|tab| self.saves_as(tab))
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
                Err(error) => return self.push_answer(error),
            };
            // The tab moved on to another note while the file opened. The
            // saved note's scratch file goes unless it changed since, or a
            // crash could still take the file.
            let kept = note.scratch.as_deref().filter(|_| note.unconfirmed);
            let kept = kept.map(|scratch| unconfirmed_copy(&note.path, &still_in(scratch)));
            if kept.is_none()
                && let Some(scratch) = &note.scratch
                && self
                    .file_owner(&scratch.canonicalize().unwrap_or_else(|_| scratch.clone()))
                    .is_none()
                && std::fs::read_to_string(scratch).is_ok_and(|text| text == note.text)
            {
                let _ = std::fs::remove_file(scratch);
            }
            let opening = self.add(opened, focus);
            // Last, since the open list would keep the file in the background.
            let said = kept.map_or_else(Task::none, |kept| self.push_answer(kept));
            return Task::batch([opening, said]);
        };
        // Anything typed while the file was being opened belongs in it too:
        // the note is about to close.
        let text = self.untitled_text(note.card);
        let mut unconfirmed = note.unconfirmed;
        if text != note.text {
            match note.write_since(&text) {
                Ok(written) => {
                    unconfirmed |= written.unconfirmed;
                    if let Some(kept) = written.kept {
                        self.push_notice(kept_version_notice(&note.path, &kept));
                    }
                }
                Err(refusal) => {
                    let reason = match refusal {
                        ReplaceRefusal::Changed => {
                            "The file changed after the note was saved there.".into()
                        }
                        ReplaceRefusal::Failed(error) => format!("Couldn’t save it: {error}."),
                    };
                    let reason = format!(
                        "{}: {reason} What you typed since is still in the note.",
                        note.path.display()
                    );
                    return self.refuse_save_as(note.card, reason);
                }
            }
        }
        if unconfirmed {
            return self.keep_unconfirmed(note.card, &note.path);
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
            Err(error) => return self.refuse_save_as(note.card, error),
        };
        self.remove_tab(note.card);
        let fallback = self.active;
        if active {
            // The file takes the note's place rather than being a visit
            // from whichever tab closing it would have selected.
            self.active = None;
        }
        let count = self.tabs.len();
        let task = self.add_at(opened, active, note.view.editor);
        if self.active.is_none() {
            self.active = fallback;
        }
        if self.tabs.len() > count {
            let mut tab = self.tabs.pop().expect("a tab was just added");
            if note.view.preview {
                tab.pending_preview_scroll =
                    Some(note.view.sanitized_preview_scroll().unwrap_or(0.0));
            }
            tab.pending_find = note.view.sanitized_find();
            self.tabs.insert(index.min(self.tabs.len()), tab);
        }
        task
    }

    pub(super) fn remove_tab(&mut self, id: CardId) {
        // Shutdown keeps a note's scratch file for the next session, which
        // an editor that doesn't keep the saved tabs never has for the
        // notes it started.
        let scratch = self
            .untitled_scratch_path(id)
            .filter(|path| !self.exiting || self.notes_created.contains(path));
        // Edits on their way to a renamed file that closes first.
        let _ = self.keep_carried_text(id);
        self.close_document(id);
        if let Some(index) = self.tabs.iter().position(|tab| tab.id == id) {
            let root = self.tabs.remove(index).runtime.descriptor.worktree.clone();
            self.tab_removed(id, index);
            if self
                .tabs
                .iter()
                .all(|tab| tab.runtime.descriptor.worktree != root)
            {
                self.set_notice(NoticeSource::Repository(root), None);
            }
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
        self.request_file_inner(id, path, line, None)
    }

    /// Opens a newly created file from the sidebar while keeping keyboard focus
    /// on the new file's sidebar row rather than moving focus into the editor.
    pub(super) fn request_file_for_new_entry(
        &mut self,
        id: CardId,
        path: PathBuf,
        key: ActiveWorktreeKey,
        target: RepoPath,
        opener: file_operations::FileDialogOpener,
    ) -> Task<Message> {
        self.request_file_inner(id, path, None, Some((key, target, opener)))
    }

    fn request_file_inner(
        &mut self,
        id: CardId,
        path: PathBuf,
        line: Option<LineTarget>,
        focus_sidebar: Option<(
            ActiveWorktreeKey,
            RepoPath,
            file_operations::FileDialogOpener,
        )>,
    ) -> Task<Message> {
        self.selection_epoch = self.selection_epoch.wrapping_add(1);
        self.typed_since_asking = false;
        let Some(tab) = self.tab_mut(id) else {
            return Task::none();
        };
        tab.pending_file = None;
        tab.clear_pending_view();
        if focus_sidebar.is_none() {
            tab.pending_sidebar_focus = None;
            tab.suppress_editor_focus = None;
        }
        if RepoPath::parse(&path).is_err() {
            return Task::none();
        }
        // Leaving waits for a save already owed; edits that need the reader
        // stay where they are, and the file opens beside them.
        let Some(save) = self.leave_file(id) else {
            let beside_focus = focus_sidebar.map(|(_, target, opener)| (target, opener));
            return self.open_beside_with_focus(id, path, None, line, beside_focus);
        };
        let awaits_save = self
            .tab(id)
            .is_some_and(|tab| tab.runtime.blocks_navigation());
        let tab = self.tab_mut(id).unwrap();
        let focus_editor = focus_sidebar.is_none();
        if let Some((key, target, opener)) = focus_sidebar {
            let git = tab.git;
            let awaiting_search = !git && !tab.navigation.files_query().trim().is_empty();
            tab.pending_sidebar_focus = Some(file_operations::PendingSidebarFocus::for_appear(
                key,
                target,
                None,
                opener,
                &tab.navigation,
                git,
                true,
                awaiting_search,
            ));
        }
        let request = tab.next_open;
        tab.next_open = tab.next_open.wrapping_add(1);
        let absolute = tab.runtime.descriptor.worktree.join(&path);
        tab.pending_file = Some(PendingFile {
            origin: OpenOrigin::Visit,
            path,
            request,
            canonical: None,
            symlinks: Vec::new(),
            line,
            change: None,
            awaits_save,
            focus_editor,
        });
        let resolve = cosmic::task::future(async move {
            let result = tokio::task::spawn_blocking(move || {
                let canonical = absolute
                    .canonicalize()
                    .map_err(|error| format!("{}: {error}", absolute.display()))?;
                let symlinks = traversed_symlinks(&absolute);
                Ok(ResolvedFile {
                    canonical,
                    symlinks,
                })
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
        // An open that was already in flight belongs to the previous
        // selection. The same fence `request_file` raises. A tab opening
        // in the background selects nothing.
        if !matches!(origin, OpenOrigin::Initial(_)) {
            self.selection_epoch = self.selection_epoch.wrapping_add(1);
            if let Some(tab) = self.tab_mut(id) {
                tab.pending_sidebar_focus = None;
                tab.suppress_editor_focus = None;
            }
        }
        // Comes before saving or leaving anything here: this tab keeps what
        // it shows when the change belongs to another.
        if let Some(tab) = self.tab(id) {
            let file = tab.runtime.descriptor.worktree.join(path.as_path());
            if let Some(owner) = self.file_owner(&file).filter(|owner| *owner != id) {
                return self.open_change_in_owner(id, owner, path, area, origin);
            }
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
                    self.push_notice(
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
                symlinks: Vec::new(),
                line: None,
                change: Some(area),
                awaits_save: true,
                focus_editor: true,
            });
            tab.next_open = tab.next_open.wrapping_add(1);
            tab.clear_pending_view();
            return save;
        }
        let previous = self.current().map(Tab::location);
        let Some(tab) = self.tab_mut(id) else {
            return Task::none();
        };
        let Some((file, basis)) = tab.working_diff_target(path, area) else {
            return Task::none();
        };
        let changed = tab.runtime.selected_path() != Some(path.as_path());
        let task = tab.show_working_change(file, basis);
        if !matches!(origin, OpenOrigin::Initial(_))
            && (travel.is_some() || (changed && self.active == Some(id)))
            && let Some(previous) = previous
        {
            self.history.depart(previous, travel);
            self.active = Some(id);
        }
        task
    }

    /// Opens a change listed in `id` in the tab that already has its file. A
    /// second copy would take edits of its own, and the two would overwrite
    /// or conflict with each other. Edits not saved yet stay on screen there
    /// instead of the change.
    fn open_change_in_owner(
        &mut self,
        id: CardId,
        owner: CardId,
        path: &RepoPath,
        area: cagents::repository::ChangeArea,
        origin: OpenOrigin,
    ) -> Task<Message> {
        // A tab opening in the background must not steal a later selection.
        if matches!(origin, OpenOrigin::Initial(_)) && self.active != Some(id) {
            return Task::none();
        }
        let Some(tab) = self.tab(id) else {
            return Task::none();
        };
        // The list that was clicked is the fresher one: a tab in the
        // background is not refreshed until it is shown.
        let Some((file, basis)) = tab.working_diff_target(path, area) else {
            return Task::none();
        };
        let root = tab.runtime.descriptor.worktree.clone();
        let opened = root.join(path.as_path());
        if let OpenOrigin::History(direction, _) = origin
            && let Some(from) = self.current().map(Tab::location)
        {
            self.history.depart(from, Some(direction));
            self.active = Some(owner);
        }
        let select = self.select_tab(owner);
        let shown = match self.tab_mut(owner) {
            Some(tab) if tab.git && tab.runtime.descriptor.worktree == root => {
                if tab.runtime.blocks_navigation() {
                    // Still leaving another file for this one: the change
                    // opens once that file is saved. An open of anything
                    // else gives way to this one.
                    tab.pending_file = tab
                        .pending_file
                        .take()
                        .filter(|pending| pending.canonical.as_ref() == Some(&opened))
                        .map(|pending| PendingFile {
                            origin: OpenOrigin::Visit,
                            path: path.as_path().to_owned(),
                            change: Some(area),
                            ..pending
                        });
                    Task::none()
                } else {
                    tab.show_working_change(file, basis)
                }
            }
            // Opened from another folder, it has no such change to show.
            _ => Task::none(),
        };
        Task::batch([select, shown, self.focus_active_editor()])
    }

    pub(super) fn resume_pending_files(&mut self) -> Task<Message> {
        // The notices list opens by itself, as over the files of a launch that
        // named a missing one, and those files go on opening behind it.
        if (self.modal_open() && !self.notices_open) || self.exiting {
            return Task::none();
        }
        let mut leaving = Vec::new();
        for tab in &mut self.tabs {
            if !tab.runtime.blocks_navigation()
                && let Some((direction, epoch)) = tab.leaving_for_folder.take()
                && epoch == self.selection_epoch
            {
                leaving.push((tab.id, direction));
            }
        }
        let mut tasks: Vec<_> = leaving
            .into_iter()
            .map(|(id, direction)| self.travel_to_folder(id, direction))
            .collect();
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
                    let from = self.here();
                    tasks.push(self.go_to_line_when_open(id, &canonical, line));
                    self.left(from);
                }
                if pending.focus_editor && self.active == Some(id) {
                    tasks.push(self.focus_active_editor());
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
            tab.opened_symlinks = pending.symlinks;
            tab.deleted = false;
            tab.suppress_editor_focus = (!pending.focus_editor).then(|| pending.path.clone());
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
        let updates = editor_assistance::take_runtime_updates(id, &mut tab.runtime);
        let buffer_edits = tab.runtime.take_buffer_edits();
        let (intents, edits) = (updates.intents, updates.edits);
        let autosave = repository_task(updates.auto_save);
        let working_diff = repository_task(updates.working_diff);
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
                    if let Some(tab) = self.tabs.iter_mut().find(|tab| tab.id == id) {
                        tab.open_buffer_path = Some(absolute_path.clone());
                        if tab.lsp_path.as_ref() != Some(&absolute_path) {
                            tab.problems_shown = false;
                            tab.lsp_path = Some(absolute_path.clone());
                        }
                    }
                    if !self.language_server_assistance {
                        continue;
                    }
                    if let Some(language) = self.lsp.language_for(&absolute_path) {
                        let doc = LspDocumentId(self.next_document);
                        self.next_document += 1;
                        if let Some(tab) = self.tabs.iter_mut().find(|tab| tab.id == id) {
                            let status = tab.attachment.open_runtime_document(
                                &mut self.lsp,
                                OpenDocument {
                                    id: doc,
                                    path: &absolute_path,
                                    worktree: &worktree,
                                    language,
                                    version,
                                    text: &text,
                                },
                                Some(&mut tab.runtime),
                            );
                            if let Some(error) = language_server_failure(status) {
                                tab.lsp_error = Some(error);
                            }
                        }
                    }
                }
                LspIntent::Change { version, text } => {
                    if let Some(tab) = self.tabs.iter_mut().find(|tab| tab.id == id) {
                        tab.attachment.apply_runtime_change(
                            &mut self.lsp,
                            Some(&mut tab.runtime),
                            version,
                            &edits,
                            text,
                            false,
                        );
                    }
                }
                LspIntent::Save { text } => {
                    if let Some(tab) = self.tabs.iter().find(|tab| tab.id == id) {
                        tab.attachment.save_document(&mut self.lsp, &text);
                    }
                }
                LspIntent::FilesChanged(paths) => self.lsp.files_changed(&paths),
                LspIntent::ConfirmRefactor { purpose, files } => {
                    if let Some(tab) = self.tabs.iter_mut().find(|tab| tab.id == id) {
                        tab.attachment.confirm_refactor(
                            &mut self.lsp,
                            &mut tab.runtime,
                            purpose,
                            &files,
                        );
                    }
                }
                LspIntent::Close => {
                    self.close_document(id);
                    if let Some(tab) = self.tabs.iter_mut().find(|tab| tab.id == id)
                        && !tab.runtime.retains_reload_buffer()
                    {
                        tab.open_buffer_path = None;
                    }
                }
            }
        }
        if let Some(buffer_edits) = buffer_edits
            && let Some(edited_path) = self.tab(id).and_then(|tab| tab.open_buffer_path.clone())
        {
            self.reconcile_locations_after_edit(id, &edited_path, &buffer_edits);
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
            tab.attachment
                .close_runtime_document(&mut self.lsp, Some(&mut tab.runtime));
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
        tab.attachment.diagnostics_are_current_in(&self.lsp)
    }

    /// The control a close prompt for `id` focuses, or nothing when the tab
    /// can close without asking the user to save, discard, or wait for a
    /// background operation.
    pub(super) fn close_prompt_focus(&self, id: CardId) -> Option<&'static str> {
        let tab = self.tab(id)?;
        if tab.discard_on_exit {
            return None;
        }
        // Window shutdown keeps untitled notes on disk for the next session,
        // so only closing one on its own asks what to do with its text. An
        // editor that doesn't keep the saved tabs has no next session.
        let untitled_note = (!self.exiting || !self.owns_session)
            && self.tab_is_untitled(tab)
            && self.untitled_has_content(id);
        let blocked = tab.runtime.blocks_navigation() || tab.mutation.is_some();
        if !blocked && !(untitled_note && !self.close_confirmed) {
            return None;
        }
        // Replacing a newer file takes more than the Enter that closes.
        Some(if self.closing_overwrites(tab) {
            "ceditor.close.cancel"
        } else if untitled_note || tab.runtime.can_save() {
            "ceditor.close.save"
        } else if tab.runtime.can_abandon_unsaved_changes() && tab.mutation.is_none() {
            "ceditor.close.discard"
        } else {
            "ceditor.close.cancel"
        })
    }

    /// What the prompt to close `tab` says went wrong, in place of what it
    /// asks: that the file on disk is newer, and why the last save failed.
    pub(super) fn close_notice<'a>(&'a self, tab: &'a Tab) -> Option<std::borrow::Cow<'a, str>> {
        let newer = tab
            .runtime
            .newer_on_disk()
            .filter(|_| self.closing_overwrites(tab));
        let elsewhere = self
            .close_save_error
            .as_ref()
            .filter(|(card, _)| *card == tab.id)
            .map(|(_, reason)| reason.as_str());
        match (newer, elsewhere.or(tab.runtime.save_error())) {
            (Some(newer), Some(error)) => Some(format!("{newer} {error}").into()),
            (newer, error) => newer.or(error).map(Into::into),
        }
    }

    /// Keeps tab `id`, a note or a deleted file, after its text was saved to
    /// `path`: a crash could still take that file.
    fn keep_unconfirmed(&mut self, id: CardId, path: &Path) -> Task<Message> {
        let file = self
            .tab(id)
            .filter(|tab| !self.tab_is_untitled(tab))
            .and_then(|tab| tab.owned_file.as_deref());
        let still = file.map_or_else(
            || " Your unsaved edits are still in the note too.".to_owned(),
            still_in,
        );
        self.refuse_save_as(id, unconfirmed_copy(path, &still))
    }

    /// Says why tab `id` wasn't saved somewhere else: in the prompt that is
    /// asking about it, whose question would otherwise just stand there, and
    /// as an answer when there is none.
    fn refuse_save_as(&mut self, id: CardId, reason: String) -> Task<Message> {
        if self.closing == Some(id) {
            // Nothing else says where that version is, so it outlasts the
            // prompt.
            if names_kept_version(&reason) {
                self.push_notice(reason.clone());
            }
            self.close_save_error = Some((id, reason));
            return Task::none();
        }
        self.push_answer(reason)
    }

    /// Whether saving `tab` before closing replaces something newer on disk.
    /// Text saved as a new file asks where, and replaces nothing here.
    pub(super) fn closing_overwrites(&self, tab: &Tab) -> bool {
        !self.saves_as(tab) && tab.runtime.closing_save() == ClosingSave::Overwrite
    }

    pub(super) fn review_panel_visible(&self, tab: &Tab) -> bool {
        self.sidebar_open
            && tab.git
            && self.sidebar_panel == WorktreePanel::PullRequests
            && tab.review.is_open()
    }

    fn block_close_if_review_busy(&mut self, id: CardId) -> Option<Task<Message>> {
        let reason = self.tab(id).and_then(|tab| tab.review.restart_blocker())?;
        if self.closing == Some(id) {
            self.closing = None;
            self.close_confirmed = false;
        }
        self.push_notice(reason.to_owned());
        Some(self.cancel_exit())
    }

    pub(super) fn request_close(&mut self, id: CardId) -> Task<Message> {
        if let Some(task) = self.block_close_if_review_busy(id) {
            return task;
        }
        if let Some(save) = self.close_after_save(id) {
            return save;
        }
        self.close_or_prompt(id)
    }

    /// Closes `id`, or asks what to do with edits or work that keep it open.
    pub(super) fn close_or_prompt(&mut self, id: CardId) -> Task<Message> {
        if let Some(task) = self.block_close_if_review_busy(id) {
            return task;
        }
        if let Some(task) = self.block_close_if_carrying_edits(Some(id)) {
            return task;
        }
        if let Some(focus) = self.close_prompt_focus(id) {
            self.activate(id);
            self.closing = Some(id);
            self.close_confirmed = false;
            self.close_save_error = None;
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

    /// Keeps tab `id` (or, for `None`, the window) open while a renamed
    /// file it shows is still opening with the unsaved edits it carries,
    /// which closing would leave in a note nobody is shown. Edits whose
    /// file is no longer on its way open in a note instead, so the close
    /// is never held for good.
    fn block_close_if_carrying_edits(&mut self, id: Option<CardId>) -> Option<Task<Message>> {
        let carrying: Vec<(CardId, bool)> = self
            .tabs
            .iter()
            .filter(|tab| id.is_none_or(|id| tab.id == id) && tab.carried_text.is_some())
            .map(|tab| (tab.id, tab.pending_file.is_some()))
            .collect();
        if carrying.is_empty() {
            return None;
        }
        let deferred = self.cancel_exit();
        if id.is_none() || self.closing == id {
            self.closing = None;
            self.close_confirmed = false;
        }
        let mut tasks = Vec::new();
        for (tab, opening) in carrying {
            if !opening && let Some(opened) = self.keep_carried_text(tab) {
                tasks.push(self.add(opened, false));
            }
        }
        if tasks.is_empty() {
            self.push_notice("Wait for the file to reopen: it carries your unsaved edits.".into());
        }
        tasks.push(deferred);
        Some(Task::batch(tasks))
    }

    pub(super) fn continue_exit(&mut self) -> Task<Message> {
        if let Some(task) = self.block_close_if_carrying_edits(None) {
            return task;
        }
        if self.note_operation_recovery_close_blocked() {
            self.push_notice(
                "A file change hasn’t finished, so this window stays open. What it needs is at the top of the window.".into(),
            );
            return self.cancel_exit();
        }
        if let Some(reason) = self
            .tabs
            .iter()
            .find_map(|tab| tab.review.restart_blocker())
        {
            self.push_notice(reason.to_owned());
            return self.cancel_exit();
        }

        // Settle every tab before closing any: a cancelled prompt must leave
        // the window exactly as it was.
        if let Some(id) = self
            .tabs
            .iter()
            .map(|tab| tab.id)
            .find(|id| self.close_prompt_focus(*id).is_some())
        {
            self.decline_pending_launches();
            return self.request_close(id);
        }
        self.close_launch_requests();
        for tab in self.tabs.iter_mut().filter(|tab| tab.discard_on_exit) {
            let _ = tab.runtime.abandon_unsaved_changes();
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
        let scrolls: Vec<_> = self
            .tabs
            .iter_mut()
            .map(|tab| repository_task(tab.runtime.set_wrap(wrap)))
            .collect();
        Task::batch([Task::batch(scrolls), self.save_settings(false)])
    }

    pub(super) fn save_settings(&mut self, reset: bool) -> Task<Message> {
        if !self.settings_writable {
            self.push_notice(SETTINGS_UNWRITABLE.into());
            return Task::none();
        }
        // Preference changes are low frequency. One ordered atomic write avoids
        // competing snapshots overwriting newer values.
        preference_task(self.capture_settings(reset))
    }

    /// Saves the shortcuts changed since they were last saved, or all of them
    /// after a Reset all.
    pub(super) fn save_shortcuts(&mut self) -> Task<Message> {
        let write = PreferenceWrite::Shortcuts {
            shortcuts: self.shortcuts.clone(),
            resets: self.settings_resets,
        };
        let save = self.capture_preference(write);
        self.shortcuts_generation = save.generation;
        preference_task(save)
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
        self.set_notice(NoticeSource::LanguageServer, None);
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
            self.lsp.replace_from_settings(&self.settings);
            tasks.push(self.lsp_next());
        }
        if self.settings_writable {
            let settings = self.settings_write();
            tasks.push(preference_task(self.capture_preference(
                PreferenceWrite::Assistance { settings, enabled },
            )));
        } else {
            self.push_notice(
                "Repair the settings file before saving the language-server assistance preference."
                    .into(),
            );
        }
        Task::batch(tasks)
    }

    /// Opens the notices list with the keyboard on its close button, unless
    /// a dialog or the list itself is open.
    pub(super) fn open_notices(&mut self) -> Task<Message> {
        if self.modal_open() {
            return Task::none();
        }
        self.notices_open = true;
        self.notices_answer = false;
        iced::widget::operation::focus(widget::Id::new(NOTICES_CLOSE_ID)).map(cosmic::Action::App)
    }

    pub(super) fn close_notices(&mut self) -> Task<Message> {
        if !self.notices_open {
            return Task::none();
        }
        self.hide_notices();
        self.resume_pending_files()
    }

    /// Hides the notices list, whose notices have then been read.
    pub(super) fn hide_notices(&mut self) {
        if std::mem::take(&mut self.notices_open)
            && let launched::LastTab::Closes { told } = &mut self.last_tab
        {
            told.clone_from(&self.notice);
        }
    }

    /// Closes the notices as Escape and their Close control do: back on the
    /// control that opened them, or in the text when an answer did.
    pub(super) fn dismiss_notices(&mut self, opener: widget::Id) -> Task<Message> {
        if !self.notices_open {
            return Task::none();
        }
        let back = if self.notices_answer {
            self.focus_active_editor()
        } else {
            cagents_ui_kit::ui_controls::return_focus(opener).map(cosmic::Action::App)
        };
        Task::batch([self.close_notices(), back])
    }

    /// Whether there is a notice to show and dismiss.
    pub(super) fn has_notices(&self) -> bool {
        self.notice.is_some()
            || self
                .sourced_notices
                .values()
                .any(|notice| !notice.dismissed)
            || self.tabs.iter().any(|tab| tab.lsp_error.is_some())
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
                "Notices: something needs attention"
            } else {
                "Notices"
            },
        )
        .id(widget::Id::new(NOTICES_CONTROL_ID))
        .selected(self.notices_open)
        .on_press_maybe((self.notices_open || !self.modal_open()).then_some(Message::Notices));
        let content = self.notices_open.then(|| {
            let mut details = Vec::new();
            if let Some(notice) = self.notices_text() {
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
        let system_theme = self.core.system_theme().clone();
        cagents_ui_kit::theme::apply_window_appearance(
            self.settings.app_theme,
            &system_theme,
            self.settings.ui_scale,
            |theme| self.retone_documents(theme),
        )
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
        let Some(theme) = self.document_tone.take_stale_theme() else {
            return Task::none();
        };
        self.retone_documents(&theme)
    }

    pub(super) fn document_tone_subscription(&self) -> Subscription<Message> {
        cagents_ui_kit::theme::watch_system_theme_mode(&self.core, || Message::DocumentToneStale)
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
        Task::batch([
            files,
            self.refresh_snapshot(id, true),
            self.refresh_folder_search(id),
        ])
    }

    /// Re-runs the active plain-folder file search after a disk mutation so
    /// filtered rows reflect created, renamed, or deleted entries.
    pub(super) fn refresh_folder_search(&mut self, id: CardId) -> Task<Message> {
        let Some(tab) = self.tab_mut(id).filter(|tab| !tab.git) else {
            return Task::none();
        };
        let query = tab.navigation.files_query().to_owned();
        if query.trim().is_empty() {
            return Task::none();
        }
        if let Some(source) = tab.sidebar.source_control.as_mut() {
            source.set_file_search(FileSearch::Pending {
                query: query.clone(),
            });
        }
        repository_task(tab.runtime.search_directory(id, query))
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
            Message::Snapshot(id, Box::new(result))
        })
    }

    /// Hands a link to the desktop's opener. The exit status comes back as a
    /// notice because the shell has no browser of its own.
    pub(super) fn open_external_link(
        &self,
        url: cagents_ui_kit::file_manager::Url,
    ) -> Task<Message> {
        let opened = self.system_url_opener.open(url);
        cosmic::task::future(async move { Message::SettingsSaved(opened.await) })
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
            // The tab closed before GitHub answered for marks made there.
            if let Some(said) = action.refused_marks() {
                self.push_notice(said);
            }
            return Task::none();
        };
        let Some(action) = tab.review.resolve_action(action, |_| None) else {
            return Task::none();
        };
        let (review_task, applied) = tab.review.apply_action(id, action, &mut tab.runtime);
        let updated = review_task
            .map(move |action| Message::PullRequestReview(id, action))
            .map(cosmic::Action::App);
        Task::batch([updated, self.finish_review_effects(id, applied)])
    }

    /// Carries out what a tab's review asked of the shell since the last
    /// drain. Every path that drives the review ends here, including the
    /// re-sourcing a snapshot triggers, so nothing waits in the outbox for
    /// the next keystroke.
    pub(super) fn apply_review_effects(&mut self, id: CardId) -> Task<Message> {
        let Some(tab) = self.tab_mut(id) else {
            return Task::none();
        };
        let applied = tab.review.apply_repository_effects(id, &mut tab.runtime);
        self.finish_review_effects(id, applied)
    }

    fn finish_review_effects(
        &mut self,
        id: CardId,
        applied: pull_request_review::AppliedRepositoryEffects,
    ) -> Task<Message> {
        self.invalidate_stale_checkout();
        let mut tasks: Vec<Task<Message>> = applied
            .repository_tasks
            .into_iter()
            .map(repository_task)
            .collect();
        tasks.push(
            applied
                .focus
                .map(move |action| Message::PullRequestReview(id, action))
                .map(cosmic::Action::App),
        );
        for url in applied.open_urls {
            tasks.push(self.open_external_link(url));
        }
        if let Some(said) = applied.refused {
            self.push_notice(said);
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
        let action = if tab.runtime.find_is_open() {
            editor_assistance::find_key_action(tab.id, event, captured)?
        } else {
            // Next and Previous go on with the last search, unless the reader
            // bound their keys to something else.
            let action = editor_assistance::find_next_key_action(tab.id, event)?;
            if captured
                || self.modal_open()
                || !tab.runtime.can_resume_find()
                || self.pressed_shortcut(event).is_some()
            {
                return None;
            }
            action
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
        if *key == keyboard::Key::Named(keyboard::key::Named::Enter) {
            return Some(self.update(Message::QuickOpenActivate));
        }
        let field_empty = self.quick_open.as_ref()?.query.is_empty();
        let step = cagents_ui_kit::interaction::ListStep::pressed_in_field(event, field_empty)?;
        Some(self.update(Message::QuickOpenStep(step)))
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

    /// Stages (`stage`) or unstages part of a file's changes, if there is
    /// anything to do.
    pub(super) fn stage_part(
        &mut self,
        id: CardId,
        staging: Option<HunkStaging>,
        stage: bool,
    ) -> Task<Message> {
        let request = match staging {
            Some(HunkStaging::File(selection)) => {
                return self.stage_selection(id, stage, vec![selection]);
            }
            Some(HunkStaging::Patch(request)) => request,
            None => return Task::none(),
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
                Index::new(&changing_git())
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
            self.set_notice(NoticeSource::Git(root), Some("Save open files and wait for pending Git operations before changing this worktree.".into()));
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

    /// Finishes a discard or its undo, which wrote `paths` in the worktree.
    pub(super) fn reload_changed_files(
        &mut self,
        id: CardId,
        paths: &[RepoPath],
        result: Result<MutationOutcome, String>,
    ) -> Task<Message> {
        // Status refresh deliberately preserves buffers. Discard is
        // different: the selected files were restored or removed on
        // disk, so reload their clean buffers in every sibling tab.
        // Do this even for an uncertain outcome; disk is authoritative.
        let root = self
            .tab(id)
            .map(|tab| tab.runtime.descriptor.worktree.clone());
        let affected =
            self.tabs
                .iter()
                .filter(|tab| {
                    Some(&tab.runtime.descriptor.worktree) == root.as_ref()
                        && !tab.runtime.blocks_navigation()
                        && tab.runtime.selected_path().is_some_and(|selected| {
                            paths.iter().any(|path| path.as_path() == selected)
                        })
                })
                .map(|tab| tab.id)
                .collect::<Vec<_>>();
        let mut tasks = vec![self.update(Message::Mutation(id, result))];
        for id in affected {
            tasks.push(self.update(Message::Repository(RepositoryAction::Reload { card: id })));
        }
        Task::batch(tasks)
    }

    pub(super) fn finish_mutation(&mut self, id: CardId, notice: Option<String>) -> Task<Message> {
        let Some(root) = self
            .tab(id)
            .map(|tab| tab.runtime.descriptor.worktree.clone())
        else {
            if let Some(notice) = notice {
                self.push_notice(notice);
            }
            return Task::none();
        };
        self.set_notice(NoticeSource::Git(root.clone()), notice);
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
                let service = changing_git();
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

    /// Reads the last commit's message for a tab's draft that is to amend it
    /// and has none of its own.
    pub(super) fn load_amended_message(&mut self, id: CardId) -> Task<Message> {
        let Some(tab) = self.tab_mut(id) else {
            return Task::none();
        };
        let Some(source) = tab.sidebar.source_control.as_ref() else {
            return Task::none();
        };
        let Some(head) = tab.navigation.wants_amended_message(source) else {
            return Task::none();
        };
        let Ok(oid) = Oid::parse_object(&head) else {
            return Task::none();
        };
        let key = source.key.clone();
        cosmic::task::future(async move {
            let worktree = key.canonical_path.clone();
            let message = tokio::task::spawn_blocking(move || {
                HistoryMutations::new(&RepositoryService::system("git")).message(
                    &worktree,
                    &oid,
                    &CancellationToken::default(),
                )
            })
            .await
            .map_err(|error| error.to_string())
            .and_then(|result| result.map_err(|error| error.to_string()))
            .inspect_err(|error| {
                tracing::warn!(%error, "could not read the message of the commit to amend");
            })
            .ok()
            .map(|message| message.trim_end().to_owned());
            Message::AmendedMessageRead(
                id,
                SidebarAction::AmendedMessageRead { key, head, message },
            )
        })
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

    pub(super) fn git_command_reporting<T: Send + 'static>(
        &mut self,
        id: CardId,
        kind: MutationKind,
        run: impl FnOnce(&RepositoryService, &Path) -> Result<T, RepositoryError> + Send + 'static,
        report: impl FnOnce(Result<T, String>) -> Message + Send + 'static,
    ) -> Task<Message> {
        let Some(root) = self.begin_mutation(id, kind) else {
            return Task::none();
        };
        cosmic::task::future(async move {
            let result = tokio::task::spawn_blocking(move || run(&changing_git(), &root))
                .await
                .map_err(|error| error.to_string())
                .and_then(|result| result.map_err(|error| error.to_string()));
            report(result)
        })
    }
}
