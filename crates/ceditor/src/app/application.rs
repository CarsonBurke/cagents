use super::*;

impl Application for Editor {
    type Executor = cosmic::executor::Default;
    type Flags = Flags;
    type Message = Message;
    const APP_ID: &'static str = crate::APPLICATION_ID;

    /// Tab brings the control it reaches into view, whichever list holds it.
    fn on_focus_step(&mut self) -> Task<Message> {
        cagents_ui_kit::interaction::reveal_focused()
    }

    fn init(mut core: Core, flags: Flags) -> (Self, Task<Message>) {
        core.window.border_padding = Some(0);
        // This load creates and validates the private configuration directory
        // that every later preference write assumes exists. It is the only
        // place that happens: doing it again from a navigation-state save went
        // through the shared settings writer, which migrated settings.toml as
        // a side effect of reading it.
        let mut notice = None;
        let mut owns_session = flags.owns_session;
        let (settings, settings_writable) = match settings::load(&flags.settings_path) {
            Ok(settings) => (settings, true),
            Err(error) => {
                // Settings that don't parse leave their folder fit to keep
                // the tabs in. A path that was refused does not.
                let refused = matches!(
                    error,
                    settings::SettingsError::Io(_) | settings::SettingsError::DirectoryUnavailable
                );
                add_notice(&mut notice, error.to_string());
                if refused && owns_session {
                    owns_session = false;
                    add_notice(
                        &mut notice,
                        "Until this is fixed, ceditor doesn't reopen or save tabs. The tabs already saved are kept.".into(),
                    );
                }
                (AppSettings::default(), false)
            }
        };
        // Nothing is drawn yet, so not even the first frame shows another.
        cosmic::theme::start_from(cagents_ui_kit::theme::resolve_theme(
            settings.app_theme,
            core.system_theme(),
        ));
        let mut saved_session = crate::preferences::load_session(&flags.settings_path)
            .unwrap_or_else(|error| {
                add_notice(&mut notice, error.to_string());
                if owns_session {
                    let kept = matches!(error, crate::preferences::SessionError::Invalid(_))
                        .then(|| crate::preferences::set_aside_session(&flags.settings_path).ok())
                        .flatten();
                    owns_session = kept.is_some();
                    add_notice(
                        &mut notice,
                        match kept {
                            Some(kept) => format!(
                                "The saved tabs couldn't be reopened. The file that lists them is kept as {}.",
                                kept.display()
                            ),
                            None => "The saved tabs couldn't be reopened. The file that lists them is left as it is, so tabs opened in this window won't be saved.".into(),
                        },
                    );
                }
                crate::preferences::Session::default()
            });
        if !owns_session {
            // The editor that keeps these tabs has them open; a second copy
            // would hold a second buffer of each file. The rest of the saved
            // view, such as which folders were open, still applies here.
            saved_session.paths.clear();
            saved_session.languages.clear();
            saved_session.active = None;
        } else if let Some(directory) = untitled_directory(&flags.settings_path) {
            migrate_untitled_names(&directory, &mut saved_session.paths);
        }
        if let Some(launch_notice) = flags.launch_notice {
            add_notice(&mut notice, launch_notice);
        }
        let language_server_assistance =
            crate::preferences::load_language_server_assistance(&flags.settings_path)
                .unwrap_or_else(|error| {
                    add_notice(&mut notice, error);
                    false
                });
        let (shortcuts, shortcut_notice) = crate::preferences::load_shortcuts(&flags.settings_path)
            .unwrap_or_else(|error| (crate::preferences::EditorShortcuts::default(), Some(error)));
        if let Some(shortcut_notice) = shortcut_notice {
            add_notice(&mut notice, shortcut_notice);
        }
        let shortcut_draft = shortcuts.clone();
        let shortcuts_base = shortcuts.clone();
        let mut targets = flags.targets;
        let mut startup_paths = saved_session.startup_paths(targets.is_empty());
        if startup_paths.is_empty() && targets.is_empty() {
            match std::env::current_dir() {
                Ok(path) => startup_paths.push(crate::preferences::StartupPath {
                    path,
                    focus: true,
                    language: None,
                    view: None,
                }),
                Err(error) => add_notice(
                    &mut notice,
                    format!("Could not open the current directory: {error}"),
                ),
            }
        }
        let protection_paths = startup_paths
            .iter()
            .map(|start| start.path.clone())
            .chain(targets.iter().map(|target| target.path.clone()))
            .collect::<Vec<_>>();
        if let Err(error) = (flags.protect_folders)(&protection_paths) {
            add_notice(
                &mut notice,
                format!(
                    "No tabs were opened, because ceditor couldn't protect their folders from worktree cleanup: {error}"
                ),
            );
            if owns_session {
                owns_session = false;
                add_notice(
                    &mut notice,
                    "The saved tabs are kept and reopen next time. Tabs opened in this window won't be saved.".into(),
                );
            }
            startup_paths.clear();
            targets.clear();
        }
        let lsp = LspManager::from_settings(&settings);
        let line_height_draft = settings.terminal_line_height.to_string();
        let sidebar_open = saved_session.sidebar_open;
        // As main opened the window, until the window reports otherwise.
        let (window_normal_size, window_maximized) = flags.window;
        let mut app = Self {
            core,
            tabs: Vec::new(),
            review_requests: Default::default(),
            notifications: Default::default(),
            active: None,
            selection_epoch: 0,
            settings: settings.clone(),
            shortcuts,
            shortcut_draft,
            settings_category: SettingsCategory::Editing,
            settings_search: String::new(),
            line_height_draft,
            window_size: iced::Size::new(1200.0, 900.0),
            window_normal_size,
            window_maximized,
            session_settling: false,
            chrome: Default::default(),
            history: History::default(),
            tab_history: cagents_ui_kit::tab_history::TabHistory::default(),
            closed_tabs: tabs::ClosedTabs::default(),
            settings_reset_confirm: false,
            settings_path: flags.settings_path,
            settings_open: false,
            settings_writable,
            quick_open: None,
            quick_open_generation: 0,
            notice,
            sourced_notices: BTreeMap::new(),
            clipboard_read_failed: false,
            clipboard_copy: 0,
            notices_open: false,
            file_dialog: None,
            checkout_dialog: None,
            checkout_journal: None,
            checkout_history: Vec::new(),
            checkout_history_open: false,
            checkout_error: None,
            closing: None,
            close_confirmed: false,
            exiting: false,
            window_focused: false,
            lsp,
            language_server_assistance,
            next_document: 1,
            next_location_generation: 0,
            location_edit_epoch: 0,
            path_edit_epochs: std::collections::BTreeMap::new(),
            operation_recovery: Default::default(),
            restoring_session: !startup_paths.is_empty(),
            saved_session,
            owns_session,
            launch_requests: flags.launch_requests,
            next_launch_id: 1,
            deferred_handoffs: Vec::new(),
            in_flight_launches: HashMap::new(),
            deferred_launches: Vec::new(),
            notes_created: HashSet::new(),
            sidebar_open,
            tab_moves_focus: false,
            pending_save_as: HashMap::new(),
            opening_saved_notes: HashMap::new(),
            sidebar_transition: None,
            document_tone: cagents_ui_kit::theme::DocumentToneSync::default(),
            sidebar_panel: WorktreePanel::Files,
            preference_lane: Arc::new(std::sync::Mutex::new(PreferenceLanes {
                applied: [0; PreferenceFile::COUNT],
                settings_base: settings,
                resets_written: 0,
                shortcuts_base,
                shortcut_resets_written: 0,
            })),
            preference_generation: 0,
            settings_resets: 0,
            system_url_opener: cagents_ui_kit::file_manager::SystemUrlOpener::default(),
        };
        match crate::notifications_ui::Observer::bind_editor(flags.notification_window.clone()) {
            Ok(mut observer) => {
                if flags.notification_window.is_some()
                    && let Err(error) = observer.start()
                {
                    app.push_notice(error);
                }
                app.notifications.observer = observer;
            }
            Err(error) => app.push_notice(format!("Review activation unavailable: {error}")),
        }
        let mut tasks = vec![
            app.notifications
                .observer
                .next()
                .map(|action| Message::Notification(notification_ui::Action::Observed(action)))
                .map(cosmic::Action::App),
            app.appearance(),
            app.lsp_next(),
            app.load_checkout_journal(),
        ];
        if !cagents::device::is_remote() {
            // So that the first commit needn't wait for it.
            std::thread::spawn(cagents::account::probe::ask_shell);
        }
        tasks.push(app.sync_window_title());
        tasks.push(app.next_launch_request());
        // What the command line named opens after the saved tabs, beside
        // them in the strip and in front of them.
        if !startup_paths.is_empty() || !targets.is_empty() {
            tasks.push(Self::restore_session(startup_paths, targets));
        }
        (app, Task::batch(tasks))
    }
    fn core(&self) -> &Core {
        &self.core
    }
    fn core_mut(&mut self) -> &mut Core {
        &mut self.core
    }
    fn on_close_requested(&self, _: window::Id) -> Option<Message> {
        Some(Message::CloseWindow)
    }
    fn on_app_exit(&mut self) -> Option<Message> {
        Some(Message::CloseWindow)
    }

    /// The shell's own theme changed under us.
    ///
    /// Only the staleness is recorded, never the render: libcosmic discards
    /// whatever this returns when the notice arrives as a theme change rather
    /// than a mode change, so dispatching from here would leave a page
    /// waiting on a render that was never started.
    fn system_theme_update(
        &mut self,
        _keys: &[&'static str],
        _theme: &cosmic::cosmic_theme::Theme,
    ) -> Task<Message> {
        self.document_tone.mark_stale_for(self.settings.app_theme);
        Task::none()
    }

    fn update(&mut self, message: Message) -> Task<Message> {
        if let Message::Repository(action) = &message {
            self.retain_repository_operation(action);
        }
        if let Some(notice) = cagents::diagnostics::take_notice() {
            self.push_notice(notice.to_owned());
        }
        self.tab_history.observe(self.active);
        let had_notices = self.has_notices();
        let previous_tabs = (self.active, self.tabs.len());
        let was_refresh_visible = self.can_refresh_visible();
        let was_reviewing = self.reviewing();
        let navigation_changed = matches!(
            &message,
            Message::Navigate(_)
                | Message::Opened(..)
                | Message::OpenedAt(..)
                | Message::DocumentOpened(..)
                | Message::SessionOpened(..)
                | Message::LaunchOpened(..)
                | Message::FileResolved(..)
                | Message::FileOperationFinished(..)
                | Message::CancelClose
                | Message::Sidebar(_)
                | Message::Repository(RepositoryAction::BackToFiles { .. })
                | Message::Repository(RepositoryAction::FilesLoaded { .. })
                | Message::NewTab
                | Message::SavedAs(..)
                | Message::NoteSaved(..)
                | Message::Repository(RepositoryAction::ChooseLanguage { .. })
                | Message::WindowFocused(_, false)
                | Message::RefreshVisible
        );
        let view_changed = matches!(
            &message,
            Message::Repository(_) | Message::WindowState(..) | Message::Key(..)
        );
        let task = (|| {
            if self.settings_open
                && let Message::Key(
                    keyboard::Event::KeyPressed {
                        key,
                        physical_key,
                        modifiers,
                        ..
                    },
                    _,
                ) = &message
                && modifiers.control()
                && !modifiers.shift()
                && !modifiers.alt()
                && !modifiers.logo()
                && cagents_ui_kit::interaction::latin_key(key, *physical_key) == Some('f')
            {
                return iced::widget::operation::focus(
                    cagents_ui_kit::settings_widgets::search_id(),
                )
                .map(cosmic::Action::App);
            }
            if let Message::Key(
                keyboard::Event::KeyPressed {
                    key: keyboard::Key::Named(keyboard::key::Named::Escape),
                    ..
                },
                captured,
            ) = &message
            {
                if self.pending_discard().is_some() {
                    return self.update(Message::Sidebar(SidebarAction::CancelDiscard));
                }
                if self.pending_git_confirmation().is_some() {
                    return self.update(Message::Sidebar(SidebarAction::CancelGitConfirmation));
                }
                if self.notices_open {
                    return self.dismiss_notices(widget::Id::new(NOTICES_CONTROL_ID));
                }
                if self.file_dialog.is_some() {
                    return self.update(Message::CancelFileOperation);
                }
                if self.checkout_dialog.is_some() || self.checkout_history_open {
                    return self.checkout_action(checkout::Action::Cancel);
                }
                // As its Cancel does; asked on closing, it can stand over Settings.
                if self.closing.is_some() {
                    return self.update(Message::CancelClose);
                }
                if self.quick_open.is_some() {
                    return self.update(Message::CloseQuickOpen);
                }
                // An open menu or a focused field in Settings takes its
                // Escape first; the next one closes Settings.
                if self.settings_open && !*captured {
                    // A pending reset is backed out of before Settings closes.
                    if self.settings_reset_confirm {
                        self.settings_reset_confirm = false;
                        return Task::none();
                    }
                    return self.update(Message::Settings);
                }
                if !*captured
                    && let Some(tab) = self.current()
                    && tab.runtime.has_editor_results()
                {
                    let card = tab.id;
                    return self.editor_language(
                        card,
                        cagents_ui_kit::repository_widget::EditorLspAction::Dismiss,
                    );
                }
                if !*captured
                    && let Some(tab) = self.current()
                    && tab.locations.is_some()
                {
                    let card = tab.id;
                    return self.close_locations(card);
                }
                if !*captured && self.find_is_open() {
                    let card = self.active.unwrap();
                    return self.update(Message::Repository(RepositoryAction::CloseFind { card }));
                }
                if !*captured
                    && let Some(tab) = self.current()
                    && self.review_panel_visible(tab)
                    && let Some(dismiss) = tab
                        .review
                        .pane_question()
                        .map(|(_, action)| action)
                        .or_else(|| tab.review.review_escape())
                {
                    let id = tab.id;
                    return self.handle_review(id, dismiss);
                }
            }
            // Quick open counts as a modal, and the guard below drops every
            // key while a modal is up. A palette whose whole point is staying
            // on the keyboard has to read its own keys first.
            if self.quick_open.is_some()
                && let Message::Key(event, _) = &message
                && let Some(task) = self.handle_quick_open_key(event)
            {
                return task;
            }
            if self.modal_open()
                && !matches!(&message, Message::Sidebar(action) if action.answers_confirmation())
                && matches!(
                    &message,
                    Message::Choose(_)
                        | Message::Select(_)
                        | Message::Navigate(_)
                        | Message::ReorderTab { .. }
                        | Message::CloseTab(_)
                        | Message::Complete
                        | Message::Hover
                        | Message::OpenLocation(..)
                        | Message::Jump(..)
                        | Message::Sidebar(_)
                        | Message::ToggleSidebar
                        | Message::NewTab
                        | Message::Key(_, _)
                )
            {
                return Task::none();
            }
            match message {
                Message::MarkdownFencesReady | Message::FormulasDrawn => Task::none(),
                Message::Notification(action) => self.notification_action(action),
                Message::StartupWindowOpened => {
                    cagents::diagnostics::record(cagents::diagnostics::Event::Ready);
                    let ready = if self.notifications.observer.is_bound() {
                        Ok(())
                    } else {
                        Err("the editor activation listener could not be opened".to_owned())
                    };
                    let _ = cagents::instance::report_ui_startup(&ready);
                    // A size saved on a larger display would put the
                    // window's own title bar and edges off this one.
                    self.core
                        .main_window_id()
                        .map_or_else(Task::none, |window| {
                            window::monitor_size(window)
                                .map(|size| cosmic::Action::App(Message::MonitorSize(size)))
                        })
                }
                Message::MonitorSize(monitor) => {
                    let Some((window, monitor)) = self.core.main_window_id().zip(monitor) else {
                        return Task::none();
                    };
                    if self.window_maximized {
                        return Task::none();
                    }
                    let monitor = monitor * self.settings.ui_scale;
                    let size = self.window_normal_size;
                    if size.width <= monitor.width && size.height <= monitor.height {
                        return Task::none();
                    }
                    let fit = iced::Size::new(
                        size.width
                            .min(monitor.width * 0.9)
                            .max(MINIMUM_WINDOW_SIZE.width),
                        size.height
                            .min(monitor.height * 0.9)
                            .max(MINIMUM_WINDOW_SIZE.height),
                    );
                    self.window_normal_size = fit;
                    window::resize(window, fit)
                }
                Message::Checkout(action) => self.checkout_action(action),
                Message::TabStrip(event) => self.tab_strip_event(event),
                Message::WindowResized(window, size, resized) => {
                    if self.core.main_window_id() != Some(window) {
                        return Task::none();
                    }
                    self.window_size = size;
                    // The window opened at the size main asked for, which
                    // is already the one to reopen at.
                    if !resized {
                        return Task::none();
                    }
                    // No event says the window was maximized, so each size
                    // asks. A maximized size is not the one to reopen at.
                    window::is_maximized(window).map(move |maximized| {
                        cosmic::Action::App(Message::WindowState(size, maximized))
                    })
                }
                Message::WindowState(size, maximized) => {
                    // An answer about a size the window has since left is
                    // not about the window as it is.
                    if size == self.window_size {
                        self.window_maximized = maximized;
                        if !maximized {
                            self.window_normal_size = size * self.settings.ui_scale;
                        }
                    }
                    Task::none()
                }
                Message::SessionSettled => {
                    self.session_settling = false;
                    self.save_session()
                }
                Message::WindowFocused(window, focused) => {
                    let mut review_requests = Task::none();
                    if self.core.main_window_id() == Some(window) {
                        let regained = focused && !self.window_focused;
                        self.window_focused = focused;
                        cagents_ui_kit::ui_controls::animate_activity(focused);
                        if !focused {
                            self.tab_history.finish(self.active);
                        }
                        if regained {
                            review_requests = Task::batch([
                                self.review_requests_focus_regained(),
                                // What changed elsewhere while the window was
                                // away shows now, not at the next tick.
                                self.refresh_visible(),
                            ]);
                        }
                    }
                    Task::batch([self.notification_focus(), review_requests])
                }
                Message::RefreshVisible => {
                    // A colour-only theme change reaches the hook but not the
                    // mode watch, so the periodic refresh catches that one.
                    Task::batch([self.refresh_visible(), self.flush_document_tone()])
                }
                Message::DocumentToneStale => {
                    self.document_tone.mark_stale_for(self.settings.app_theme);
                    self.flush_document_tone()
                }
                Message::FileNameChanged(name) => {
                    if let Some(dialog) = self.file_dialog.as_mut().filter(|dialog| !dialog.busy) {
                        dialog.name = name;
                        dialog.error = None;
                    }
                    Task::none()
                }
                Message::SubmitFileOperation => self.submit_file_operation(),
                Message::CancelFileOperation => {
                    if self.file_dialog.as_ref().is_some_and(|dialog| !dialog.busy) {
                        let dialog = self.file_dialog.take().unwrap();
                        return Task::batch([
                            self.resume_pending_files(),
                            self.focus_sidebar_after_cancel(&dialog),
                        ]);
                    }
                    Task::none()
                }
                Message::FileOperationFinished(result) => self.finish_file_operation(result),
                Message::Choose(folder) => {
                    if self.closing.is_some() {
                        return Task::none();
                    }
                    self.selection_epoch = self.selection_epoch.wrapping_add(1);
                    let selection_epoch = self.selection_epoch;
                    cosmic::task::future(async move {
                        let dialog = cosmic::dialog::file_chooser::open::Dialog::new()
                            .title(if folder { "Open folder" } else { "Open file" });
                        let response = if folder {
                            dialog.open_folder().await
                        } else {
                            dialog.open_file().await
                        };
                        Message::Chosen(selection_epoch, chosen_path(response))
                    })
                }
                Message::Chosen(epoch, Ok(Some(path))) => Self::open(path, epoch),
                Message::DocumentOpened(epoch, fragment, result) => {
                    let opened = match result {
                        Ok(opened) if !self.exiting => opened,
                        Ok(_) => return Task::none(),
                        Err(error) => {
                            self.push_notice(error);
                            return Task::none();
                        }
                    };
                    let path = opened.file.as_ref().map(|file| opened.root.join(file));
                    let task = self.add(opened, epoch == self.selection_epoch);
                    if epoch != self.selection_epoch {
                        return task;
                    }
                    let owner = path.as_ref().and_then(|path| self.file_owner(path));
                    let visible = owner == self.active && !self.modal_open();
                    let navigation =
                        owner
                            .and_then(|id| self.tab_mut(id))
                            .map_or_else(Task::none, |tab| {
                                tab.pending_fragment = fragment;
                                if tab.pending_fragment.is_some() {
                                    tab.pending_preview_scroll = None;
                                    tab.pending_find = None;
                                }
                                if visible && tab.runtime.has_editable_document() {
                                    tab.pending_fragment.take().map_or_else(
                                        Task::none,
                                        |fragment| {
                                            repository_task(
                                                tab.runtime.preview_fragment(tab.id, &fragment),
                                            )
                                        },
                                    )
                                } else {
                                    Task::none()
                                }
                            });
                    Task::batch([task, navigation])
                }
                Message::Chosen(_, Ok(None)) => Task::none(),
                Message::Chosen(_, Err(error)) | Message::Opened(_, Err(error)) => {
                    self.push_notice(error);
                    Task::none()
                }
                Message::SessionOpened(epoch, opened, launched) => {
                    if self.exiting {
                        // The saved tabs are still saved; external launches
                        // waiting on restore are declined while this window's
                        // own targets wait for a cancelled close.
                        self.restoring_session = false;
                        self.decline_pending_launches();
                        let mut failures = Vec::new();
                        self.defer_launched(launched, &mut failures);
                        self.report_unopened(failures);
                        return Task::none();
                    }
                    let mut tasks = Vec::new();
                    let mut failures = Vec::new();
                    for restored in opened {
                        match restored.opened {
                            Ok(opened) => tasks.push(self.add_restored(
                                opened,
                                restored.focus && epoch == self.selection_epoch,
                                restored.view.unwrap_or_default(),
                            )),
                            Err(error) => failures.push(error),
                        }
                    }
                    self.restoring_session = false;
                    let current = epoch == self.selection_epoch;
                    tasks.push(self.place_launched(current, launched, &mut failures));
                    self.report_unopened(failures);
                    tasks.push(self.open_deferred_launches());
                    Task::batch(tasks)
                }
                Message::LaunchRequested(request) => self.launch_requested(request),
                Message::LaunchOpened(epoch, groups) => self.launch_opened(epoch, groups),
                Message::OpenedAt(epoch, placement, Ok(opened)) => {
                    self.add_placed(epoch, placement, opened)
                }
                Message::OpenedAt(_, _, Err(error)) => {
                    self.push_notice(error);
                    Task::none()
                }
                Message::ReopenClosedTab => self.reopen_closed_tab(),
                Message::StepTab(backwards) => {
                    if self.modal_open() {
                        return Task::none();
                    }
                    self.step_tab(backwards)
                }
                Message::GoToTab(index) => {
                    if self.modal_open() {
                        return Task::none();
                    }
                    self.go_to_tab(index)
                }
                Message::Opened(epoch, Ok(opened)) => {
                    if self.exiting {
                        Task::none()
                    } else {
                        self.add(opened, epoch == self.selection_epoch)
                    }
                }
                Message::FileResolved(id, request, result) => {
                    let epoch = self.selection_epoch;
                    let modal = self.modal_open();
                    let Some(tab) = self.tab_mut(id) else {
                        return Task::none();
                    };
                    let Some(pending) = tab
                        .pending_file
                        .as_mut()
                        .filter(|pending| pending.request == request)
                    else {
                        return Task::none();
                    };
                    let origin = pending.origin;
                    if let OpenOrigin::History(_, started) = origin
                        && (started != epoch
                            || modal
                            || (tab.runtime.blocks_navigation() && !pending.awaits_save))
                    {
                        tab.pending_file = None;
                        tab.clear_pending_view();
                        return self.apply_carried_text(id);
                    }
                    let mut failed = false;
                    match result {
                        Ok(resolved) => {
                            pending.canonical = Some(resolved.canonical);
                            pending.symlinks = resolved.symlinks;
                        }
                        Err(error) => {
                            tab.pending_file = None;
                            tab.clear_pending_view();
                            if let OpenOrigin::History(direction, _) = origin {
                                self.history.discard(direction);
                            }
                            self.push_notice(error);
                            failed = true;
                        }
                    }
                    if failed {
                        Task::batch([self.apply_carried_text(id), self.resume_pending_files()])
                    } else {
                        self.resume_pending_files()
                    }
                }
                Message::Navigate(direction) => {
                    self.clear_pending_sidebar_focus();
                    self.navigate(direction)
                }
                Message::Select(id) => {
                    self.clear_pending_sidebar_focus();
                    Task::batch([self.select_tab(id), self.focus_active_editor()])
                }
                Message::ReorderTab { card, before } => {
                    let order: Vec<_> = self.tabs.iter().map(|tab| tab.id).collect();
                    let Some(destination) =
                        cagents_ui_kit::reorder::destination(&order, card, before)
                    else {
                        return Task::none();
                    };
                    let source = order.iter().position(|id| *id == card).unwrap();
                    if source == destination {
                        return Task::none();
                    }
                    let tab = self.tabs.remove(source);
                    self.tabs.insert(destination, tab);
                    self.save_session()
                }
                Message::CloseTab(id) => self.request_close(id),
                Message::CloseWindow => {
                    if self.note_operation_recovery_close_blocked() {
                        self.push_notice("A file change hasn’t finished, so this window stays open. What it needs is at the top of the window.".into());
                        return Task::none();
                    }
                    if self
                        .checkout_dialog
                        .as_ref()
                        .is_some_and(|dialog| dialog.busy())
                    {
                        self.push_notice(
                            "Cancel or finish the worktree operation before closing.".into(),
                        );
                        return Task::none();
                    }
                    if let Some(reason) = self
                        .tabs
                        .iter()
                        .find_map(|tab| tab.review.restart_blocker())
                    {
                        self.push_notice(reason.to_owned());
                        return Task::none();
                    }
                    // Shutdown removes runtime tabs to honor dirty-buffer guards;
                    // keep the user's pre-shutdown tab order and selection.
                    self.save_session_now();
                    if self.file_dialog.as_ref().is_some_and(|dialog| dialog.busy) {
                        self.exiting = true;
                        self.decline_pending_launches();
                        return Task::none();
                    }
                    self.file_dialog = None;
                    for tab in &mut self.tabs {
                        tab.navigation.apply(&SidebarAction::CancelDiscard);
                    }
                    self.settings_open = false;
                    self.notices_open = false;
                    self.exiting = true;
                    let task = self.continue_exit();
                    if self.exiting {
                        self.decline_pending_launches();
                    }
                    task
                }
                action @ (Message::SaveClose | Message::OverwriteClose) => {
                    let Some(card) = self.closing.filter(|id| {
                        self.tab(*id)
                            .is_some_and(|tab| tab.runtime.can_save() || self.saves_as(tab))
                    }) else {
                        return Task::none();
                    };
                    if let Some(close) = self.opening_saved_notes.get_mut(&card) {
                        // Already saved, and about to open there: close it
                        // instead.
                        *close = true;
                        return Task::none();
                    }
                    if self.tab(card).is_some_and(|tab| self.tab_is_untitled(tab)) {
                        // Only a saved file closes the note: an autosave
                        // while the chooser is up, or cancelling it, leaves
                        // the prompt as it was.
                        let task = self.save_as(card);
                        if let Some(pending) = self.pending_save_as.get_mut(&card) {
                            pending.close = true;
                        }
                        return task;
                    }
                    if self.tab(card).is_some_and(|tab| tab.deleted) {
                        // The edits of a deleted file move on to the file
                        // they are saved as, which opens in its tab.
                        return self.save_as(card);
                    }
                    self.close_confirmed = true;
                    self.update(Message::Repository(RepositoryAction::Save {
                        card,
                        overwrite: matches!(action, Message::OverwriteClose),
                    }))
                }
                Message::DiscardClose => {
                    if let Some(id) = self.closing {
                        let untitled = self.tab(id).is_some_and(|tab| self.tab_is_untitled(tab));
                        if let Some(close) =
                            self.opening_saved_notes.get_mut(&id).filter(|_| untitled)
                        {
                            // Its file is already written: close the note
                            // rather than reopen it as that file.
                            *close = true;
                            return Task::none();
                        }
                        if self.exiting
                            && let Some(tab) = self.tab_mut(id)
                            && tab.mutation.is_none()
                            && (tab.runtime.can_abandon_unsaved_changes()
                                || (untitled && !tab.runtime.blocks_navigation()))
                        {
                            tab.discard_on_exit = true;
                            self.closing = None;
                            self.close_confirmed = false;
                            return self.continue_exit();
                        }
                        if untitled {
                            if let Some(tab) = self.tab_mut(id)
                                && tab.mutation.is_none()
                            {
                                let _ = tab.runtime.abandon_unsaved_changes();
                            }
                            self.close_confirmed = true;
                            return self.request_close(id);
                        }
                        if self.tab_mut(id).is_some_and(|tab| {
                            tab.mutation.is_none() && tab.runtime.abandon_unsaved_changes()
                        }) {
                            return self.request_close(id);
                        }
                    }
                    Task::none()
                }
                Message::ConfirmClose => {
                    if let Some(id) = self.closing.filter(|id| {
                        self.tab(*id).is_some_and(|tab| {
                            tab.mutation.is_none() && !tab.runtime.blocks_navigation()
                        })
                    }) {
                        return self.request_close(id);
                    }
                    Task::none()
                }
                Message::CancelClose => {
                    self.closing = None;
                    self.close_confirmed = false;
                    let deferred = self.cancel_exit();
                    Task::batch([self.resume_pending_files(), deferred])
                }
                Message::Reaped => {
                    self.close_launch_requests();
                    iced::exit().map(cosmic::Action::App)
                }
                Message::ResolvedDiffBasis { card, basis } => {
                    let task = self.tab_mut(card).map_or_else(Task::none, |tab| {
                        repository_task(
                            tab.runtime
                                .update(RepositoryAction::ApplyDiffBasis { card, basis }),
                        )
                    });
                    Task::batch([task, self.drain(card)])
                }
                Message::Repository(RepositoryAction::BeginReviewLine {
                    card,
                    fence,
                    anchor,
                }) => self.handle_review(
                    card,
                    pull_request_review::Action::begin_line_comment(fence, anchor),
                ),
                Message::Repository(RepositoryAction::ToggleTabFocus { .. })
                | Message::ToggleTabFocus => {
                    self.tab_moves_focus = !self.tab_moves_focus;
                    Task::none()
                }
                Message::OperationRecovery(action) => {
                    let task = self
                        .operation_recovery
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner)
                        .update(action);

                    let mut tasks = vec![
                        task.map(Message::OperationRecovery)
                            .map(cosmic::Action::App),
                    ];
                    for tab in &mut self.tabs {
                        tasks.push(repository_task(
                            tab.runtime.reconcile_operation_recovery(tab.id),
                        ));
                    }
                    Task::batch(tasks)
                }
                Message::Repository(action) => {
                    // A deleted file's edits are saved only where the reader
                    // chooses, never by recreating the file they deleted, and
                    // a file being renamed or deleted isn't written meanwhile.
                    // Edits the reader chose to discard aren't written while
                    // the window's other tabs still ask about theirs.
                    let discarding = self
                        .tab(action.card())
                        .is_some_and(|tab| tab.discard_on_exit);
                    let held = self.saves_held(action.card());
                    let deleted = self.tab(action.card()).is_some_and(|tab| tab.deleted);
                    if (discarding && matches!(&action, RepositoryAction::AutoSaveDue { .. }))
                        || (held
                            && match &action {
                                RepositoryAction::AutoSaveDue { .. } => true,
                                // Asks where, below.
                                RepositoryAction::Save { .. } => !deleted,
                                _ => false,
                            })
                        || (!held
                            && matches!(
                                &action,
                                RepositoryAction::Save { .. }
                                    | RepositoryAction::AutoSaveDue { .. }
                            )
                            && !self.prepare_editor_save(action.card()))
                    {
                        if let RepositoryAction::AutoSaveDue {
                            identity,
                            revision,
                            ticket,
                        } = &action
                            && let Some(tab) = self.tab_mut(identity.card)
                        {
                            tab.runtime
                                .retire_auto_save_due(identity, *revision, *ticket);
                        }
                        if discarding {
                            return Task::none();
                        }
                        return self.settle_awaited_save(action.card(), true);
                    }

                    if let RepositoryAction::DiffAnnotations {
                        identity,
                        review_revision,
                        ..
                    } = &action
                        && self
                            .tab(identity.card)
                            .is_none_or(|tab| tab.review.annotation_revision() != *review_revision)
                    {
                        return Task::none();
                    }
                    let id = action.card();
                    if (self.modal_open()
                        || self
                            .tab(id)
                            .and_then(|tab| tab.mutation)
                            .is_some_and(MutationKind::rewrites_files))
                        && !repository_action_allowed_while_modal(&action)
                    {
                        return Task::none();
                    }
                    // Past a file's last change in a review is the next file.
                    let step = match &action {
                        RepositoryAction::NextChange { .. } => {
                            Some((true, pull_request_review::Action::NextChange))
                        }
                        RepositoryAction::PreviousChange { .. } => {
                            Some((false, pull_request_review::Action::PreviousChange))
                        }
                        _ => None,
                    };
                    if let Some((forward, step)) = step
                        && self
                            .tab(id)
                            .is_some_and(|tab| tab.review.goes_past_changes(&tab.runtime, forward))
                    {
                        return self.handle_review(id, step);
                    }
                    if matches!(
                        &action,
                        RepositoryAction::Clipboard {
                            op: cagents_ui_kit::repository_widget::ClipboardOp::Copy
                                | cagents_ui_kit::repository_widget::ClipboardOp::Cut,
                            ..
                        } | RepositoryAction::CopyDiagnostic { .. }
                    ) {
                        self.clipboard_copy += 1;
                    }
                    if let RepositoryAction::CopyImage { card } = action {
                        return self.copy_image(card);
                    }
                    if let RepositoryAction::Language { card, action } = action {
                        return self.editor_language(card, action);
                    }
                    if let RepositoryAction::Save { card, .. } = &action
                        && self.tab(*card).is_some_and(|tab| self.saves_as(tab))
                    {
                        let card = *card;
                        // Chosen from the file actions, which the chooser
                        // replaces.
                        let close = self.tab_mut(card).map_or_else(Task::none, |tab| {
                            repository_task(
                                tab.runtime
                                    .update(RepositoryAction::CloseToolbarOverflow { card }),
                            )
                        });
                        return Task::batch([close, self.save_as(card)]);
                    }
                    if let RepositoryAction::DirectorySearchLoaded {
                        generation,
                        query,
                        result,
                        ..
                    } = action
                    {
                        let Some(tab) = self.tab_mut(id) else {
                            return Task::none();
                        };
                        if generation != tab.runtime.file_search_generation() {
                            return Task::none();
                        }
                        if let Some(source) = tab.sidebar.source_control.as_mut() {
                            source.set_file_search(match result {
                                Ok(found) => SourceControlModel::file_search_results(query, &found),
                                Err(message) => FileSearch::Failed { query, message },
                            });
                        }
                        return self.settle_pending_sidebar_focus(id, false, None, true, false);
                    }
                    if let RepositoryAction::OpenFile { path, .. } = action {
                        return self.request_file(id, path);
                    }
                    if let RepositoryAction::StageSelected { stage, .. } = action {
                        return self.stage(id, stage);
                    }
                    if let RepositoryAction::StageHunk { hunk, stage, .. } = &action {
                        let staging = self
                            .tab(id)
                            .and_then(|tab| tab.runtime.hunk_staging(hunk, *stage));
                        return self.stage_part(id, staging, *stage);
                    }
                    if let RepositoryAction::StageLines { lines, stage, .. } = &action {
                        let staging = self
                            .tab(id)
                            .and_then(|tab| tab.runtime.line_staging(lines, *stage));
                        return self.stage_part(id, staging, *stage);
                    }
                    if let RepositoryAction::LinesRefused { reason, .. } = action {
                        self.push_notice(format!("{reason}."));
                        return Task::none();
                    }
                    if let RepositoryAction::ResolveConflict { shown, keep, .. } = &action {
                        return self.resolve_conflict(id, shown, *keep);
                    }
                    if let RepositoryAction::RefreshFiles { .. } = action {
                        return self.refresh(id);
                    }
                    if let RepositoryAction::MarkdownLink { uri, .. } = &action {
                        let Some(source) = self.tab(id).and_then(|tab| {
                            tab.runtime
                                .selected_path()
                                .map(|path| tab.runtime.descriptor.worktree.join(path))
                        }) else {
                            return Task::none();
                        };
                        let url = match cagents::document_link::resolve(&source, uri) {
                            Ok(cagents::document_link::DocumentLink::External(url)) => url,
                            Ok(cagents::document_link::DocumentLink::Local { path, fragment }) => {
                                self.selection_epoch = self.selection_epoch.wrapping_add(1);
                                let epoch = self.selection_epoch;
                                // Markdown-to-Markdown navigation stays in the preview, including
                                // fragmentless links. New tabs preserve the source's unsaved edits.
                                let fragment = Some(fragment.unwrap_or_default());
                                return cosmic::task::future(async move {
                                    let result = tokio::task::spawn_blocking(move || {
                                        let mut opened = Self::resolve_open(path.clone())?;
                                        if path.is_dir() {
                                            let directory = path
                                                .canonicalize()
                                                .map_err(|error| error.to_string())?;
                                            if directory != opened.root {
                                                opened.root = directory;
                                                opened.snapshot = None;
                                            }
                                        }
                                        Ok(opened)
                                    })
                                    .await
                                    .map_err(|error| error.to_string())
                                    .and_then(|result| result);
                                    Message::DocumentOpened(epoch, fragment, result)
                                });
                            }
                            Err(error) => {
                                self.push_notice(error);
                                return Task::none();
                            }
                        };
                        return self.open_external_link(url);
                    }
                    let typed = match &action {
                        RepositoryAction::EditorAction {
                            action:
                                cagents_ui_kit::repository_widget::EditorAction::Edit(
                                    cagents_ui_kit::repository_widget::EditorEdit::Insert(
                                        character,
                                    ),
                                ),
                            ..
                        } => Some(*character),
                        _ => None,
                    };
                    let find_preferences_changed = matches!(
                        &action,
                        RepositoryAction::FindOptionsChanged { .. }
                            | RepositoryAction::PreserveCaseChanged { .. }
                    );
                    let ignore_whitespace = match &action {
                        RepositoryAction::SetDiffIgnoreWhitespace { ignore, .. } => Some(*ignore),
                        _ => None,
                    };
                    let basis_resolved =
                        matches!(action, RepositoryAction::DiffBasisResolved { .. });
                    let editor_interaction = matches!(
                        &action,
                        RepositoryAction::EditorAction { .. }
                            | RepositoryAction::EditLines { .. }
                            | RepositoryAction::OpenFind { .. }
                            | RepositoryAction::OpenReplace { .. }
                    );
                    let loaded = matches!(action, RepositoryAction::FilesLoaded { .. });
                    let loaded_root_failed =
                        matches!(action, RepositoryAction::FilesLoaded { result: Err(_), .. });
                    let file_list_unchanged =
                        matches!(action, RepositoryAction::FileListUnchanged { .. });
                    let file_list_identity = match &action {
                        RepositoryAction::FilesLoaded { identity, .. }
                        | RepositoryAction::FileListUnchanged { identity }
                        | RepositoryAction::DirectoryListed { identity, .. } => {
                            Some(identity.clone())
                        }
                        _ => None,
                    };
                    let listed_directory = match &action {
                        RepositoryAction::DirectoryListed { identity, .. } => {
                            Some(identity.path.clone())
                        }
                        _ => None,
                    };
                    let loaded_file_identity = match &action {
                        RepositoryAction::FileLoaded { identity, .. }
                        | RepositoryAction::FileLoadedAt { identity, .. } => Some(identity.clone()),
                        _ => None,
                    };
                    let background_loaded =
                        matches!(action, RepositoryAction::DocumentReloaded { .. });
                    let focus_loaded = matches!(
                        action,
                        RepositoryAction::FileLoaded { .. }
                            | RepositoryAction::FileLoadedAt { .. }
                            | RepositoryAction::DocumentReloaded { .. }
                    ) && self.active == Some(id)
                        && !self.modal_open();
                    let saved = matches!(
                        action,
                        RepositoryAction::SaveFinished { .. }
                            | RepositoryAction::RetainedSaveFinished { .. }
                            | RepositoryAction::WorkspaceEditWritten { .. }
                    );
                    let back_to_files = matches!(action, RepositoryAction::BackToFiles { .. });
                    let previous = self
                        .current()
                        .filter(|tab| {
                            back_to_files && tab.id == id && tab.runtime.selected_path().is_some()
                        })
                        .map(Tab::location);
                    let untitled = self.tab(id).is_some_and(|tab| self.tab_is_untitled(tab));
                    let Some(tab) = self.tab_mut(id) else {
                        return Task::none();
                    };
                    if editor_interaction {
                        tab.pending_sidebar_focus = None;
                    }
                    let accepted_file_list = file_list_identity
                        .as_ref()
                        .is_some_and(|identity| tab.runtime.accepts_file_list(identity));
                    let accepted_selected = loaded_file_identity
                        .as_ref()
                        .is_none_or(|identity| tab.runtime.accepts_selected(identity));
                    let accepted_document_read = match &action {
                        RepositoryAction::FileLoaded { identity, .. }
                        | RepositoryAction::FileLoadedAt { identity, .. }
                        | RepositoryAction::DocumentReloaded { identity, .. } => {
                            tab.runtime.accepts_selected(identity)
                        }
                        _ => false,
                    };
                    let restoring_reload = tab.runtime.retains_reload_buffer();
                    let measures = action.measures_comments();
                    let suppress_focus = accepted_selected
                        && loaded_file_identity.as_ref().is_some_and(|identity| {
                            if tab.suppress_editor_focus.as_deref() == Some(identity.path.as_path())
                            {
                                tab.suppress_editor_focus = None;
                                true
                            } else {
                                false
                            }
                        });
                    // A watched retry can finish a provisional explicit Reload.
                    // Ordinary automatic reloads, stale loads, and sidebar-driven
                    // file opens never request foreground focus.
                    let focus_loaded = focus_loaded
                        && accepted_selected
                        && !suppress_focus
                        && (!background_loaded || restoring_reload);
                    let listing_changed = accepted_file_list
                        && matches!(
                            &action,
                            RepositoryAction::FilesLoaded { result: Ok(_), .. }
                                | RepositoryAction::DirectoryListed { result: Ok(_), .. }
                        );
                    let task = tab
                        .runtime
                        .update(action)
                        .map(move |action| match action {
                            RepositoryAction::ApplyDiffBasis { card, basis } if basis_resolved => {
                                Message::ResolvedDiffBasis { card, basis }
                            }
                            action => Message::Repository(action),
                        })
                        .map(cosmic::Action::App);
                    let root_settled = accepted_file_list
                        && (loaded || file_list_unchanged)
                        && !tab.runtime.file_list_loading();
                    let read = tab
                        .review
                        .changes_read(id, &tab.runtime)
                        .map(move |action| Message::PullRequestReview(id, action))
                        .map(cosmic::Action::App);
                    let mut tasks = if measures {
                        vec![task.chain(read)]
                    } else {
                        vec![task, read]
                    };
                    if focus_loaded {
                        tasks.push(tab.apply_pending_view(id));
                    }
                    if listing_changed
                        && !tab.git
                        && (!loaded || root_settled)
                        && let Some(key) = tab.navigation.active_worktree().cloned()
                    {
                        let search = tab
                            .sidebar
                            .source_control
                            .as_ref()
                            .map(|source| source.file_search.clone())
                            .unwrap_or_default();
                        let mut model = untitled_title(
                            SourceControlModel::directory_listing(
                                key,
                                std::sync::Arc::new(FolderListing {
                                    files: tab.runtime.listed_files().to_vec(),
                                    ..FolderListing::default()
                                }),
                            ),
                            untitled,
                        );
                        model.set_file_search(search);
                        tab.sidebar.source_control = Some(model);
                    }
                    let left_file = back_to_files && tab.runtime.selected_path().is_none();
                    if left_file {
                        tab.show_folder();
                        tab.suppress_editor_focus = None;
                    }
                    if loaded && root_settled {
                        tab.files_loaded = true;
                        if !tab.git {
                            let expanded: Vec<_> = tab
                                .navigation
                                .expanded_directory_paths()
                                .map(|path| path.as_path().to_path_buf())
                                .collect();
                            for path in expanded {
                                tasks.push(repository_task(tab.runtime.list_directory(id, path)));
                            }
                        }
                    }
                    if focus_loaded {
                        if restoring_reload {
                            if let Some(target) = tab.runtime.loaded_focus_target(id) {
                                tasks.push(workspace_widget::focus_after_loading(
                                    cagents_ui_kit::repository_widget::editor_focus_id(id),
                                    target,
                                ));
                            }
                        } else {
                            tasks.push(tab.runtime.focus_content(id).map(cosmic::Action::App));
                        }
                    }
                    if let Some(previous) = previous
                        && tab.runtime.selected_path().is_none()
                    {
                        self.history.depart(previous, None);
                    }
                    if find_preferences_changed {
                        let (options, preserve) = self.tab(id).unwrap().runtime.find_preferences();
                        self.settings.editor_find_options = options;
                        self.settings.editor_replace_preserve_case = preserve;
                        for tab in &mut self.tabs {
                            tasks.push(repository_task(
                                tab.runtime
                                    .update_find_preferences(tab.id, options, preserve),
                            ));
                        }
                        tasks.push(self.save_settings(false));
                    }
                    if let Some(ignore) = ignore_whitespace {
                        self.settings.diff_ignore_whitespace = ignore;
                        for tab in &mut self.tabs {
                            tasks.push(repository_task(
                                tab.runtime.update_diff_ignore_whitespace(tab.id, ignore),
                            ));
                        }
                        tasks.push(self.save_settings(false));
                    }
                    if accepted_document_read || left_file {
                        tasks.push(self.apply_carried_text(id));
                    }
                    if accepted_file_list
                        && (root_settled || listed_directory.is_some())
                        && self.tab(id).is_some_and(|tab| !tab.git)
                    {
                        tasks.push(self.settle_pending_sidebar_focus(
                            id,
                            root_settled,
                            listed_directory.as_deref(),
                            false,
                            loaded_root_failed,
                        ));
                    }
                    if accepted_file_list {
                        tasks.push(self.fill_quick_open(id));
                    }
                    tasks.push(self.drain(id));
                    if let Some(character) = typed {
                        tasks.push(self.typed_completion(id, character));
                    }
                    if loaded || saved {
                        tasks.push(self.resume_pending_files());
                    }
                    if saved
                        && self
                            .tab(id)
                            .is_some_and(|tab| tab.close_when_saved && !tab.runtime.is_saving())
                    {
                        // The close the save was started for. A failed save
                        // asks what to do, with its error.
                        tasks.push(self.settle_awaited_save(id, false));
                    } else if saved {
                        tasks.push(self.settle_awaited_save(id, false));
                        if self.close_confirmed
                            && self.closing == Some(id)
                            && self.tab(id).is_some_and(|tab| {
                                tab.mutation.is_none() && !tab.runtime.blocks_navigation()
                            })
                        {
                            tasks.push(self.request_close(id));
                        } else if self.close_confirmed
                            && self.closing == Some(id)
                            && self.tab(id).is_some_and(|tab| {
                                !tab.runtime.is_saving() && tab.runtime.blocks_navigation()
                            })
                        {
                            // The save was refused or failed: ask afresh.
                            self.close_confirmed = false;
                            if let Some(focus) = self.close_prompt_focus(id) {
                                tasks.push(
                                    iced::widget::operation::focus(widget::Id::new(focus))
                                        .map(cosmic::Action::App),
                                );
                            }
                        } else if self.closing.is_none() {
                            if let Some(tab) = self.tab_mut(id) {
                                tasks.push(repository_task(tab.runtime.refresh_visible(id)));
                            }
                            tasks.push(self.refresh_snapshot(id, true));
                        }
                    }
                    Task::batch(tasks)
                }
                Message::Sidebar(action) => {
                    if matches!(action, SidebarAction::OpenSettings) {
                        return self.update(Message::Settings);
                    }
                    if self.modal_open() && !action.answers_confirmation() {
                        return Task::none();
                    }
                    let action = match action {
                        SidebarAction::SelectChanges {
                            key,
                            area,
                            path,
                            gesture,
                            open,
                        } => {
                            if let Some(tab) = self.active.and_then(|id| self.tab_mut(id))
                                && let Some(source) = tab.sidebar.source_control.as_ref()
                                && source.key == key
                                && let Some(picked) = tab.navigation.select_changes(
                                    source,
                                    area,
                                    &path,
                                    gesture,
                                    open.as_ref(),
                                )
                            {
                                tab.navigation.pick_changes(picked);
                            }
                            return sidebar::focus_picked_row(None, &key, area, &path, gesture)
                                .map(cosmic::Action::App);
                        }
                        action @ (SidebarAction::ChangeGroup { .. }
                        | SidebarAction::ChangePicked { .. }) => {
                            let resolved =
                                self.active.and_then(|id| self.tab(id)).and_then(|tab| {
                                    sidebar::resolve_group_command(
                                        &tab.navigation,
                                        tab.sidebar.source_control.as_ref()?,
                                        &action,
                                    )
                                });
                            let Some(resolved) = resolved else {
                                return Task::none();
                            };
                            resolved
                        }
                        action => action,
                    };
                    if let Some(id) = self.active {
                        match &action {
                            SidebarAction::OpenChange { key, path, area }
                                if self.tab(id).is_some_and(|tab| {
                                    tab.navigation.active_worktree() == Some(key)
                                }) =>
                            {
                                return self.open_working_change(
                                    id,
                                    path,
                                    *area,
                                    OpenOrigin::Visit,
                                );
                            }
                            SidebarAction::Stage { key, selection }
                                if self.tab(id).is_some_and(|tab| {
                                    tab.navigation.active_worktree() == Some(key)
                                }) =>
                            {
                                return self.stage_selection(id, true, selection.clone());
                            }
                            SidebarAction::Unstage { key, selection }
                                if self.tab(id).is_some_and(|tab| {
                                    tab.navigation.active_worktree() == Some(key)
                                }) =>
                            {
                                return self.stage_selection(id, false, selection.clone());
                            }
                            _ => {}
                        }
                    }
                    if let SidebarAction::Resize { width } = &action {
                        // The panel's splitter clamps to its rendered bounds;
                        // clamp again to the persisted settings range.
                        self.settings.sidebar_width =
                            width.clamp(sidebar::EXPANDED_WIDTH_MIN, sidebar::EXPANDED_WIDTH_MAX);
                        return Task::none();
                    }
                    if matches!(&action, SidebarAction::ResizeFinished) {
                        return self.save_settings(false);
                    }
                    if let SidebarAction::SetWorktreePanel { panel } = action {
                        self.sidebar_panel = panel;
                        if panel != WorktreePanel::Files {
                            self.clear_pending_sidebar_focus();
                        }
                        return Task::none();
                    }
                    let Some(id) = self.active else {
                        return Task::none();
                    };
                    let Some(tab) = self.tab_mut(id) else {
                        return Task::none();
                    };
                    let key = match &action {
                        SidebarAction::OpenFile { key, .. }
                        | SidebarAction::FileCommand { key, .. }
                        | SidebarAction::NewEntry { key, .. }
                        | SidebarAction::RefreshWorktree { key }
                        | SidebarAction::FilesQueryChanged { key, .. }
                        | SidebarAction::ToggleFilesFilter { key }
                        | SidebarAction::ToggleDirectory { key, .. }
                        | SidebarAction::ToggleSection { key, .. }
                        | SidebarAction::RequestDiscard { key, .. }
                        | SidebarAction::ConfirmDiscard { key, .. }
                        | SidebarAction::RequestStageConflictMarkers { key, .. }
                        | SidebarAction::ConfirmStageConflictMarkers { key, .. }
                        | SidebarAction::RequestAbortOperation { key, .. }
                        | SidebarAction::ConfirmAbortOperation { key, .. }
                        | SidebarAction::ContinueOperation { key, .. }
                        | SidebarAction::SkipOperation { key, .. }
                        | SidebarAction::UndoDiscard { key }
                        | SidebarAction::DismissDiscardUndo { key, .. }
                        | SidebarAction::CommitMessageChanged { key, .. }
                        | SidebarAction::AmendChanged { key, .. }
                        | SidebarAction::Commit { key, .. }
                        | SidebarAction::CommitAll { key, .. }
                        | SidebarAction::Push { key, .. }
                        | SidebarAction::Fetch { key, .. }
                        | SidebarAction::TogglePullChoice { key }
                        | SidebarAction::Pull { key, .. }
                        | SidebarAction::OpenPublish { key, .. }
                        | SidebarAction::PushRemoteRead { key, .. }
                        | SidebarAction::PublishRemoteChanged { key, .. }
                        | SidebarAction::PublishBranchChanged { key, .. } => Some(key),
                        _ => None,
                    };
                    if key.is_some_and(|key| tab.navigation.active_worktree() != Some(key)) {
                        return Task::none();
                    }
                    // Only the confirmation the mounted dialog describes runs;
                    // stale or forged confirmations do nothing.
                    if !tab.navigation.accepts_confirmation(&action) {
                        return Task::none();
                    }
                    if let SidebarAction::RequestDiscard { request, .. } = &action
                        && (request.worktree != tab.runtime.descriptor.worktree
                            || tab.mutation.is_some())
                    {
                        return Task::none();
                    }
                    // A refused open or a file owned by another tab leaves this
                    // buffer in place. Highlight the row only when the open succeeds.
                    if !matches!(
                        action,
                        SidebarAction::OpenFile { .. } | SidebarAction::OpenChange { .. }
                    ) {
                        tab.navigation.apply(&action);
                    }
                    let persist_expansion = matches!(action, SidebarAction::ToggleDirectory { .. });
                    let task = match action {
                        SidebarAction::RequestDiscard { .. } => {
                            cagents_ui_kit::question::Question::DiscardChanges
                                .focus(sidebar::discard_cancel_id(), sidebar::discard_confirm_id())
                        }
                        SidebarAction::CancelDiscard | SidebarAction::CancelGitConfirmation => {
                            self.resume_pending_files()
                        }
                        SidebarAction::RequestStageConflictMarkers { .. }
                        | SidebarAction::RequestAbortOperation { .. } => self
                            .pending_git_confirmation()
                            .map(sidebar::GitConfirmation::initial_focus)
                            .map_or_else(Task::none, |focus| {
                                iced::widget::operation::focus(focus).map(cosmic::Action::App)
                            }),
                        SidebarAction::ConfirmStageConflictMarkers { key, selection } => {
                            let worktree = key.canonical_path;
                            self.git_command(id, MutationKind::Stage, move |service, _| {
                                Index::new(service).stage_with_conflict_markers(
                                    &StageRequest {
                                        worktree,
                                        selection,
                                    },
                                    &CancellationToken::default(),
                                )
                            })
                        }
                        SidebarAction::ConfirmAbortOperation { kind, .. } => self
                            .git_command_reporting(
                                id,
                                MutationKind::Abort,
                                move |service, root| {
                                    HistoryMutations::new(service).abort_operation(
                                        root,
                                        kind,
                                        &CancellationToken::default(),
                                    )
                                },
                                move |result| Message::Aborted(id, kind, result),
                            ),
                        SidebarAction::ContinueOperation { kind, .. } => {
                            // A rebase step commits with the commit box's message.
                            let draft = self
                                .tab(id)
                                .map(|tab| tab.navigation.commit_message().to_owned())
                                .unwrap_or_default();
                            let message = (kind == OperationKind::Rebase).then(|| draft.clone());
                            let shown = self
                                .tab(id)
                                .and_then(|tab| tab.sidebar.source_control.as_ref())
                                .and_then(SourceControlModel::shown_step);
                            self.git_step(
                                id,
                                MutationKind::Continue,
                                draft,
                                move |service, root| {
                                    HistoryMutations::new(service).continue_operation(
                                        root,
                                        kind,
                                        shown.as_ref(),
                                        message.as_deref(),
                                        &CancellationToken::default(),
                                    )
                                },
                            )
                        }
                        SidebarAction::SkipOperation { kind, .. } => {
                            // The draft was for the dropped step.
                            let draft = self
                                .tab(id)
                                .map(|tab| tab.navigation.commit_message().to_owned())
                                .unwrap_or_default();
                            self.git_step(id, MutationKind::Skip, draft, move |service, root| {
                                HistoryMutations::new(service).skip_operation(
                                    root,
                                    kind,
                                    &CancellationToken::default(),
                                )
                            })
                        }
                        SidebarAction::ConfirmDiscard { request, .. } => {
                            if self.begin_mutation(id, MutationKind::Discard).is_none() {
                                return Task::none();
                            }
                            cosmic::task::future(async move {
                                let mut paths =
                                    cagents::repository::selection_pathspecs(&request.tracked);
                                paths.extend(request.untracked.iter().cloned());
                                let result = tokio::task::spawn_blocking(move || {
                                    Index::new(&changing_git())
                                        .discard_undoably(&request, &CancellationToken::default())
                                })
                                .await
                                .map_err(|error| error.to_string())
                                .and_then(|result| result.map_err(|error| error.to_string()));
                                Message::Discarded(id, paths, result)
                            })
                        }
                        SidebarAction::UndoDiscard { key } => {
                            let Some(undo) = self
                                .tab(id)
                                .and_then(|tab| tab.navigation.discard_undo(&key))
                            else {
                                return Task::none();
                            };
                            let undo = undo.clone();
                            let recovery = undo.recovery.clone();
                            self.git_command_reporting(
                                id,
                                MutationKind::RestoreDiscarded,
                                move |service, root| {
                                    Index::new(service).restore_discarded(
                                        root,
                                        None,
                                        &recovery,
                                        &CancellationToken::default(),
                                    )
                                },
                                move |result| Message::DiscardUndone(id, undo, result),
                            )
                        }
                        SidebarAction::CommitAll { message, .. } => {
                            let Some((selection, shown)) = self
                                .tab(id)
                                .and_then(|tab| tab.sidebar.source_control.as_ref())
                                .map(|source| {
                                    (source.commit_all_selection(), source.shown_checkout())
                                })
                                .filter(|(selection, _)| !selection.is_empty())
                            else {
                                return Task::none();
                            };
                            let Some(worktree) = self.begin_mutation(id, MutationKind::Commit)
                            else {
                                return Task::none();
                            };
                            cosmic::task::future(async move {
                                let submitted = message.clone();
                                let result =
                                    tokio::task::spawn_blocking(move || {
                                        match commit_all(
                                            worktree,
                                            message,
                                            selection,
                                            Some(shown),
                                            &CancellationToken::default(),
                                            cagents_source_control::answer_within_limit,
                                        ) {
                                            CommitAll::Refused(reason) => Err(reason),
                                            CommitAll::NotStaged(staged) => {
                                                Err(sidebar::mutation_report(
                                                    sidebar::MutationOperation::Stage,
                                                    staged,
                                                )
                                                .map_or_else(String::new, |report| {
                                                    report.into_single_text(None)
                                                }))
                                            }
                                            CommitAll::Ran(outcome) => outcome,
                                        }
                                    })
                                    .await
                                    .map_err(|error| error.to_string())
                                    .and_then(|result| result);
                                Message::Committed(id, submitted, result)
                            })
                        }
                        SidebarAction::Commit { message, amend, .. } => {
                            let shown = self.tab(id).and_then(|tab| {
                                let source = tab.sidebar.source_control.as_ref()?;
                                let amends = tab.navigation.commit_to_amend(source);
                                Some((amends.filter(|_| amend), source.shown_checkout()))
                            });
                            let (amends, checkout) = shown.unzip();
                            let amends = amends.flatten();
                            let Some(worktree) = self.begin_mutation(id, MutationKind::Commit)
                            else {
                                return Task::none();
                            };
                            cosmic::task::future(async move {
                                let submitted = message.clone();
                                let result = tokio::task::spawn_blocking(move || {
                                    let service = changing_git();
                                    HistoryMutations::new(&service).commit_shown(
                                        &CommitRequest { worktree, message },
                                        amend,
                                        amends.as_ref(),
                                        checkout.as_ref(),
                                        &CancellationToken::default(),
                                    )
                                })
                                .await
                                .map_err(|error| error.to_string())
                                .and_then(|result| result.map_err(|error| error.to_string()));
                                Message::Committed(id, submitted, result)
                            })
                        }
                        SidebarAction::AmendChanged { .. } => self.load_amended_message(id),
                        SidebarAction::Fetch { remote, .. } => {
                            self.git_command(id, MutationKind::Fetch, move |service, root| {
                                upstream::fetch(
                                    service,
                                    root,
                                    &remote,
                                    &CancellationToken::default(),
                                )
                            })
                        }
                        SidebarAction::Pull {
                            branch,
                            remote,
                            how,
                            ..
                        } => self.git_command(id, MutationKind::Pull, move |service, root| {
                            upstream::pull(
                                service,
                                root,
                                &remote,
                                &branch,
                                how,
                                &CancellationToken::default(),
                            )
                        }),
                        SidebarAction::OpenPublish { key, branch, .. } => {
                            cosmic::task::future(async move {
                                let worktree = key.canonical_path.clone();
                                let pushed = branch.clone();
                                let remote = tokio::task::spawn_blocking(move || {
                                    RepositoryService::system("git").push_remote(
                                        &worktree,
                                        &pushed,
                                        &CancellationToken::default(),
                                    )
                                })
                                .await;
                                Message::Sidebar(SidebarAction::PushRemoteRead {
                                    key,
                                    branch,
                                    remote: remote.ok().and_then(Result::ok).flatten(),
                                })
                            })
                        }
                        SidebarAction::Push { branch, target, .. } => {
                            let Some(worktree) = self.begin_mutation(id, MutationKind::Push) else {
                                return Task::none();
                            };
                            cosmic::task::future(async move {
                                let result = tokio::task::spawn_blocking(move || {
                                    changing_git().push(
                                        &PushRequest {
                                            worktree,
                                            branch,
                                            target,
                                        },
                                        &CancellationToken::default(),
                                    )
                                })
                                .await
                                .map_err(|error| error.to_string())
                                .and_then(|result| result.map_err(|error| error.to_string()));
                                Message::Pushed(id, result)
                            })
                        }
                        SidebarAction::FileCommand { path, command, .. } => match command {
                            FileCommand::RevealInFileManager => {
                                if cagents::device::is_remote() {
                                    self.set_notice(
                                        NoticeSource::FileReveal,
                                        Some("This computer's file manager can't show files on another computer."
                                            .into()),
                                    );
                                    return Task::none();
                                }
                                let path = tab.runtime.descriptor.worktree.join(path.as_path());
                                cosmic::task::future(async move {
                                    Message::FileRevealed(
                                        cagents_ui_kit::file_manager::reveal(&path).await,
                                    )
                                })
                            }
                            FileCommand::CopyPath => {
                                let full = tab
                                    .runtime
                                    .descriptor
                                    .worktree
                                    .join(path.as_path())
                                    .to_string_lossy()
                                    .into_owned();
                                self.clipboard_copy += 1;
                                iced::clipboard::write(full).map(cosmic::Action::App)
                            }
                            FileCommand::CopyRelativePath => {
                                self.clipboard_copy += 1;
                                iced::clipboard::write(
                                    path.as_path().to_string_lossy().into_owned(),
                                )
                                .map(cosmic::Action::App)
                            }
                            FileCommand::Rename | FileCommand::CopyFile | FileCommand::Delete => {
                                self.begin_file_command(id, path.as_path(), command)
                            }
                            FileCommand::AddToGitignore => self.git_command_reporting(
                                id,
                                MutationKind::AddToGitignore,
                                move |service, root| {
                                    cagents_source_control::add_to_gitignore(
                                        service,
                                        root,
                                        path,
                                        None,
                                        &CancellationToken::default(),
                                    )
                                },
                                // The rule can be in place and the file still
                                // listed, which the report has words for.
                                move |result| {
                                    let report = sidebar::mutation_report(
                                        sidebar::MutationOperation::AddToGitignore,
                                        result,
                                    );
                                    let result = match report {
                                        None => Ok(MutationOutcome::Applied { paths: Vec::new() }),
                                        Some(report) => Err(report.into_single_text(None)),
                                    };
                                    Message::Mutation(id, result)
                                },
                            ),
                        },
                        SidebarAction::NewEntry {
                            parent, directory, ..
                        } => self.begin_new_entry(id, parent.as_ref(), directory),
                        SidebarAction::OpenFile { path, .. } => {
                            self.request_file(id, path.as_path().to_path_buf())
                        }
                        SidebarAction::RefreshWorktree { .. } | SidebarAction::Refresh => {
                            self.refresh(id)
                        }
                        SidebarAction::ToggleDirectory { path, .. } => {
                            tab.pending_sidebar_focus = None;
                            if tab.navigation.directory_is_expanded(&path) {
                                repository_task(
                                    tab.runtime.list_directory(id, path.as_path().to_path_buf()),
                                )
                            } else {
                                Task::none()
                            }
                        }
                        SidebarAction::FilesQueryChanged { query, .. } => {
                            tab.pending_sidebar_focus = None;
                            if tab.git {
                                return Task::none();
                            }
                            if let Some(source) = tab.sidebar.source_control.as_mut() {
                                source.set_file_search(if query.trim().is_empty() {
                                    FileSearch::Inactive
                                } else {
                                    FileSearch::Pending {
                                        query: query.clone(),
                                    }
                                });
                            }
                            if query.trim().is_empty() {
                                tab.runtime.cancel_file_search();
                                Task::none()
                            } else {
                                repository_task(tab.runtime.search_directory(id, query))
                            }
                        }
                        SidebarAction::ToggleFilesFilter { key } => {
                            let open = tab.navigation.files_filter_open();
                            if open {
                                tab.pending_sidebar_focus = None;
                            }
                            let query = tab.navigation.files_query().to_owned();
                            if tab.git {
                                return if open {
                                    widget::text_input::focus(sidebar::files_filter_focus_id(&key))
                                        .map(cosmic::Action::App)
                                } else {
                                    Task::none()
                                };
                            }
                            if open {
                                if !query.trim().is_empty()
                                    && let Some(source) = tab.sidebar.source_control.as_mut()
                                {
                                    source.set_file_search(FileSearch::Pending {
                                        query: query.clone(),
                                    });
                                }
                                let search = if query.trim().is_empty() {
                                    Task::none()
                                } else {
                                    repository_task(tab.runtime.search_directory(id, query))
                                };
                                Task::batch([
                                    widget::text_input::focus(sidebar::files_filter_focus_id(&key))
                                        .map(cosmic::Action::App),
                                    search,
                                ])
                            } else {
                                if let Some(source) = tab.sidebar.source_control.as_mut() {
                                    source.set_file_search(FileSearch::Inactive);
                                }
                                tab.runtime.cancel_file_search();
                                Task::none()
                            }
                        }
                        _ => Task::none(),
                    };
                    // Folder expansion persists across sessions; the save is a
                    // no-op unless the open tree actually changed.
                    if persist_expansion {
                        return Task::batch([task, self.save_session()]);
                    }
                    task
                }
                Message::PullRequestReview(id, action) => self.handle_review(id, action),
                Message::ReviewRequests(action) => self.update_review_requests(action),
                Message::Snapshot(id, result) => {
                    if let Some(tab) = self.tab_mut(id) {
                        if !tab.snapshot_loading {
                            return Task::none();
                        }
                        tab.snapshot_loading = false;
                        if std::mem::take(&mut tab.snapshot_refresh_pending) {
                            // A mutation completed during this read. Discard its
                            // stale result and run exactly one fresh snapshot.
                            return self.refresh_snapshot(id, false);
                        }
                        match *result {
                            Ok(snapshot) => {
                                if let Some(key) = tab.navigation.active_worktree().cloned() {
                                    // The header names the branch from this
                                    // row, which a checkout or commit moves.
                                    let row = checkout_row(
                                        key.worktree_id,
                                        key.canonical_path.clone(),
                                        Some(&snapshot),
                                    );
                                    // Writing the projects marks them changed,
                                    // so only a moved branch does.
                                    let moved = |worktree: &SidebarWorktree| {
                                        worktree.id == row.id
                                            && (worktree.branch != row.branch
                                                || worktree.detached != row.detached)
                                    };
                                    if tab
                                        .sidebar
                                        .projects
                                        .iter()
                                        .any(|project| project.worktrees.iter().any(moved))
                                    {
                                        for worktree in tab
                                            .sidebar
                                            .projects
                                            .iter_mut()
                                            .flat_map(|project| project.worktrees.iter_mut())
                                        {
                                            if moved(worktree) {
                                                *worktree = row.clone();
                                            }
                                        }
                                    }
                                    let mut source = SourceControlModel::ready(key, &snapshot);
                                    source.set_mutation(tab.mutation);
                                    tab.navigation.adopt_operation_message(&source);
                                    tab.navigation.retain_picked_changes(&source);
                                    tab.sidebar.source_control = Some(source);
                                }
                                // A remote added or retargeted since the last
                                // read changes which repository is reviewed.
                                let root = tab.runtime.descriptor.worktree.clone();
                                let sourced = tab
                                    .review
                                    .set_source(review_source(&root, Some(&snapshot)))
                                    .map(move |action| Message::PullRequestReview(id, action))
                                    .map(cosmic::Action::App);
                                self.set_notice(NoticeSource::Repository(root), None);
                                let sidebar_focus =
                                    self.settle_pending_sidebar_focus(id, true, None, true, false);
                                return Task::batch([
                                    sourced,
                                    self.load_amended_message(id),
                                    self.apply_review_effects(id),
                                    sidebar_focus,
                                ]);
                            }
                            Err(error) => {
                                let root = tab.runtime.descriptor.worktree.clone();
                                self.announce(NoticeSource::Repository(root), error);
                                return self
                                    .settle_pending_sidebar_focus(id, true, None, true, true);
                            }
                        }
                    }
                    Task::none()
                }
                Message::Discarded(id, paths, result) => {
                    let result = result.map(|discarded| {
                        if let Some(undo) = discarded.saved()
                            && let Some(tab) = self.tab_mut(id)
                            && let Some(key) = tab.navigation.active_worktree().cloned()
                        {
                            tab.navigation.offer_discard_undo(&key, undo);
                        }
                        discarded.outcome
                    });
                    self.reload_changed_files(id, &paths, result)
                }
                Message::Aborted(id, kind, result) => {
                    let (result, snapshot) = match result {
                        Ok(aborted) => (Ok(aborted.outcome), aborted.snapshot),
                        Err(error) => (Err(error), None),
                    };
                    let notice = [
                        mutation_notice(result),
                        snapshot.map(|snapshot| abort_snapshot_text(kind, &snapshot.refname)),
                    ];
                    let notice = notice.into_iter().flatten().collect::<Vec<_>>().join("\n");
                    self.finish_mutation(id, (!notice.is_empty()).then_some(notice))
                }
                Message::DiscardUndone(id, undo, result) => {
                    if let Ok(undone) = &result
                        && let Some(tab) = self.tab_mut(id)
                        && let Some(key) = tab.navigation.active_worktree().cloned()
                    {
                        tab.navigation
                            .settle_discard_undo(&key, &undo.recovery, undone);
                    }
                    let result = result.map(|undone| undone.outcome);
                    self.reload_changed_files(id, &undo.paths, result)
                }
                Message::StageNeedsConfirmation(id, selection, paths) => {
                    // Asked only where it can be answered; otherwise the
                    // refusal is reported instead of vanishing unseen.
                    if self.modal_open() || self.active != Some(id) {
                        let refusal =
                            sidebar::failure_text(&MutationFailure::ConflictMarkers { paths });
                        return self.finish_mutation(id, Some(refusal));
                    }
                    let finished = self.finish_mutation(id, None);
                    let Some(key) = self
                        .tab(id)
                        .and_then(|tab| tab.navigation.active_worktree().cloned())
                    else {
                        return finished;
                    };
                    let ask = self.update(Message::Sidebar(
                        SidebarAction::RequestStageConflictMarkers {
                            key,
                            selection,
                            paths,
                        },
                    ));
                    Task::batch([finished, ask])
                }
                Message::Stepped(id, submitted, result) => {
                    if matches!(
                        result,
                        Ok(MutationOutcome::Applied { .. }
                            | MutationOutcome::PartiallyApplied { .. })
                    ) && let Some(tab) = self.tab_mut(id)
                        && tab.navigation.commit_message() == submitted
                    {
                        tab.navigation.clear_commit_message();
                    }
                    self.update(Message::Mutation(id, result))
                }
                Message::Mutation(id, result) => {
                    let notice = mutation_notice(result);
                    self.finish_mutation(id, notice)
                }
                Message::AmendedMessageRead(id, read) => {
                    if let Some(tab) = self.tab_mut(id) {
                        tab.navigation.apply(&read);
                    }
                    Task::none()
                }
                Message::Committed(id, submitted, result) => {
                    let (report, created) = sidebar::commit_report(result);
                    if created
                        && let Some(tab) = self.tab_mut(id)
                        && tab.navigation.commit_message() == submitted
                    {
                        tab.navigation.clear_commit_message();
                    }
                    let notice = report.map(|report| report.into_single_text(None));
                    self.finish_mutation(id, notice)
                }
                Message::Pushed(id, result) => {
                    let notice =
                        sidebar::push_report(result).map(|report| report.into_single_text(None));
                    self.finish_mutation(id, notice)
                }
                Message::Settings => {
                    if self.closing.is_none()
                        && self.file_dialog.is_none()
                        && self.pending_discard().is_none()
                    {
                        self.notices_open = false;
                        self.settings_open = !self.settings_open;
                        if self.settings_open {
                            return self.save_settings(false);
                        }
                    }
                    self.resume_pending_files()
                }
                Message::SelectSettingsCategory(category) => {
                    self.settings_search.clear();
                    self.settings_reset_confirm = false;
                    self.settings_category = category;
                    cagents_ui_kit::settings_widgets::reveal_content_start()
                }
                Message::SettingsSearchChanged(query) => {
                    self.settings_search = query;
                    cagents_ui_kit::settings_widgets::reveal_content_start()
                }
                Message::ResetSettings => {
                    if !self.settings_writable {
                        return Task::none();
                    }
                    if !self.settings_reset_confirm {
                        self.settings_reset_confirm = true;
                        return Task::none();
                    }
                    self.settings_reset_confirm = false;
                    self.set_ui_scale(AppSettings::default().ui_scale);
                    self.settings = AppSettings::default();
                    self.line_height_draft = self.settings.terminal_line_height.to_string();
                    self.shortcuts = crate::preferences::EditorShortcuts::default();
                    self.shortcut_draft = self.shortcuts.clone();
                    self.set_notice(NoticeSource::Shortcut, None);
                    for tab in &mut self.tabs {
                        tab.runtime.set_auto_save(self.settings.editor_auto_save);
                        tab.runtime.set_auto_close(self.settings.editor_auto_close);
                        tab.runtime
                            .set_line_height(self.settings.terminal_line_height);
                        tab.runtime.set_syntax_theme(self.settings.syntax_theme());
                        tab.review.set_syntax_theme(self.settings.syntax_theme());
                        tab.runtime
                            .set_diff_ignore_whitespace(self.settings.diff_ignore_whitespace);
                    }
                    let options = self.settings.editor_find_options;
                    let preserve = self.settings.editor_replace_preserve_case;
                    let wrap = self.settings.editor_wrap();
                    let runtime_tasks = self
                        .tabs
                        .iter_mut()
                        .map(|tab| {
                            Task::batch([
                                repository_task(tab.runtime.set_wrap(wrap)),
                                repository_task(
                                    tab.runtime
                                        .update_find_preferences(tab.id, options, preserve),
                                ),
                                repository_task(tab.runtime.refresh_diff_presentation(tab.id)),
                            ])
                        })
                        .collect::<Vec<_>>();
                    Task::batch([
                        self.set_language_server_assistance(false),
                        self.appearance(),
                        self.save_settings(true),
                        // After the settings, whose capture counts the reset.
                        self.save_shortcuts(),
                        Task::batch(runtime_tasks),
                    ])
                }
                Message::ShortcutChanged(action, value) => {
                    self.shortcut_draft.set(action, value);
                    match self.shortcut_draft.validate() {
                        Ok(()) => {
                            self.set_notice(NoticeSource::Shortcut, None);
                            self.shortcuts = self.shortcut_draft.clone();
                            if self.settings_writable {
                                return self.save_shortcuts();
                            }
                        }
                        Err(error) => self.set_notice(NoticeSource::Shortcut, Some(error)),
                    }
                    Task::none()
                }
                Message::FindInFile => self.active.map_or_else(Task::none, |card| {
                    self.update(Message::Repository(RepositoryAction::OpenFind { card }))
                }),
                Message::ReplaceInFile => self.active.map_or_else(Task::none, |card| {
                    self.update(Message::Repository(RepositoryAction::OpenReplace { card }))
                }),
                message @ (Message::QuickOpen
                | Message::GoToLine
                | Message::QuickOpenQueryChanged(_)
                | Message::QuickOpenStep(_)
                | Message::QuickOpenPointed(_)
                | Message::QuickOpenActivate
                | Message::QuickOpenPick(_)
                | Message::QuickOpenListed { .. }
                | Message::CloseQuickOpen) => self.quick_open_update(message),
                Message::ToggleSidebar => {
                    let from = self.sidebar_progress();
                    self.sidebar_open = !self.sidebar_open;
                    if !self.sidebar_open {
                        self.clear_pending_sidebar_focus();
                    }
                    self.sidebar_transition = Some(SidebarTransition {
                        started_at: Instant::now(),
                        from,
                        to: if self.sidebar_open { 1.0 } else { 0.0 },
                    });
                    self.save_session()
                }
                Message::Frame(now) => {
                    if self
                        .sidebar_transition
                        .is_some_and(|transition| transition.is_complete(now))
                    {
                        self.sidebar_transition = None;
                    }
                    Task::none()
                }
                Message::NewTab => self.new_tab(),
                Message::SavedAs(id, result) => self.finish_save_as(id, result),
                Message::NoteSaved(note, result) => self.open_saved_note(*note, result),
                Message::AutoSave(enabled) => {
                    self.settings.editor_auto_save = enabled;
                    let mut tasks: Vec<_> = self
                        .tabs
                        .iter_mut()
                        .map(|tab| {
                            tab.runtime.set_auto_save(enabled);
                            repository_task(tab.runtime.auto_save_task(tab.id))
                        })
                        .collect();
                    tasks.push(self.save_settings(false));
                    Task::batch(tasks)
                }
                Message::AutoClose(enabled) => {
                    self.settings.editor_auto_close = enabled;
                    for tab in &mut self.tabs {
                        tab.runtime.set_auto_close(enabled);
                    }
                    self.save_settings(false)
                }
                Message::WrapLines(enabled) => {
                    self.settings.editor_wrap_lines = enabled;
                    self.apply_wrap()
                }
                Message::WrapProse(enabled) => {
                    self.settings.editor_wrap_prose = enabled;
                    self.apply_wrap()
                }
                Message::LineHeightChanged(value) => {
                    self.line_height_draft = value.clone();
                    let Ok(line_height) = value.parse::<f32>() else {
                        return Task::none();
                    };
                    if !(1.0..=2.0).contains(&line_height) {
                        return Task::none();
                    }
                    self.settings.terminal_line_height = line_height;
                    self.line_height_draft = line_height.to_string();
                    // Diff rows are editor lines: move each mounted
                    // comparison to the row its reader was on.
                    let relaid = self
                        .tabs
                        .iter_mut()
                        .map(|tab| {
                            tab.runtime.set_line_height(line_height);
                            repository_task(tab.runtime.refresh_diff_presentation(tab.id))
                        })
                        .collect::<Vec<_>>();
                    Task::batch([self.save_settings(false), Task::batch(relaid)])
                }
                Message::SyntaxTheme(theme) => {
                    self.settings.editor_syntax_theme = theme;
                    Task::batch([self.save_settings(false), self.recolour_code()])
                }
                Message::LanguageServerAssistance(enabled) => {
                    self.set_language_server_assistance(enabled)
                }
                Message::Theme(theme) => {
                    let syntax = self.settings.syntax_theme();
                    self.settings.app_theme = theme;
                    // Under Match app, a named app theme's palette colours
                    // code too.
                    let recoloured = if self.settings.syntax_theme() == syntax {
                        Task::none()
                    } else {
                        self.recolour_code()
                    };
                    Task::batch([self.save_settings(false), self.appearance(), recoloured])
                }
                Message::Scale(scale) => {
                    self.set_ui_scale(scale);
                    Task::batch([self.save_settings(false), self.appearance()])
                }
                Message::ImageEncoded(copy, _) | Message::ImageWritten(copy, _)
                    if copy != self.clipboard_copy =>
                {
                    Task::none()
                }
                Message::ImageEncoded(copy, Ok(png)) => {
                    iced::runtime::clipboard::write_data_if_result(png, || true)
                        .map(move |result| cosmic::Action::App(Message::ImageWritten(copy, result)))
                }
                Message::ImageWritten(_, result) => {
                    let notice = match result {
                        Ok(()) => "Copied image".into(),
                        Err(error) => cagents_ui_kit::image_clipboard::not_copied("image", error),
                    };
                    self.set_notice(NoticeSource::ImageCopy, Some(notice));
                    Task::none()
                }
                Message::ImageEncoded(_, Err(error)) => {
                    self.set_notice(
                        NoticeSource::ImageCopy,
                        Some(format!("Could not copy the image: {error}")),
                    );
                    Task::none()
                }
                Message::FileRevealed(result) => {
                    let notice = match result {
                        Ok(outcome) => outcome.notice().to_owned(),
                        Err(error) => error,
                    };
                    self.set_notice(NoticeSource::FileReveal, Some(notice));
                    Task::none()
                }
                Message::SettingsSaved(result) => {
                    if let Err(error) = result {
                        self.push_notice(error);
                    }
                    Task::none()
                }
                Message::ClipboardReadFailed => {
                    self.clipboard_read_failed = true;
                    Task::none()
                }
                Message::DismissClipboardRead => {
                    self.clipboard_read_failed = false;
                    Task::none()
                }
                Message::Notices => {
                    if self.notices_open {
                        return self.dismiss_notices(widget::Id::new(NOTICES_CONTROL_ID));
                    }
                    if !self.modal_open() {
                        self.notices_open = true;
                        return iced::widget::operation::focus(widget::Id::new(NOTICES_CLOSE_ID))
                            .map(cosmic::Action::App);
                    }
                    Task::none()
                }
                Message::CloseNotices => self.close_notices(),
                Message::DismissNotices(opener) => self.dismiss_notices(opener),
                Message::Dismiss => {
                    self.dismiss_requested_review();
                    self.notice = None;
                    for notice in self.sourced_notices.values_mut() {
                        notice.dismissed = true;
                    }
                    for tab in &mut self.tabs {
                        tab.lsp_error = None;
                    }
                    // With nothing left to show, the notices control goes
                    // too, so the keyboard goes back to the editor.
                    let focus = self.current().map_or_else(Task::none, |tab| {
                        tab.runtime.focus_content(tab.id).map(cosmic::Action::App)
                    });
                    Task::batch([self.close_notices(), focus])
                }
                Message::Lsp(generation, event) => {
                    if generation != self.lsp.generation() {
                        return Task::none();
                    }
                    let Some(event) = event else {
                        return Task::none();
                    };
                    match editor_assistance::route_event(&mut self.lsp, event) {
                        Some(RoutedEvent::Discovery { document, status }) => {
                            if let Some(error) = language_server_failure(status)
                                && let Some(tab) = self
                                    .tabs
                                    .iter_mut()
                                    .find(|tab| tab.attachment.document == Some(document))
                            {
                                tab.lsp_error = Some(error);
                            }
                        }
                        Some(RoutedEvent::Document(event)) => {
                            let task = self.apply_lsp_event(event);
                            return Task::batch([task, self.lsp_next()]);
                        }
                        None => {}
                    }
                    self.lsp_next()
                }
                Message::Complete | Message::Hover => {
                    if self.modal_open() {
                        return Task::none();
                    }
                    let Some(id) = self.active else {
                        return Task::none();
                    };
                    let request = if matches!(message, Message::Complete) {
                        self.request_completion(id)
                    } else {
                        self.request_caret_hover(id)
                    };
                    // The answer opens beside the caret, where the keyboard
                    // chooses from it or Escape dismisses it: give the buffer
                    // back the keyboard a toolbar button took.
                    let focus = self
                        .current()
                        .filter(|tab| tab.runtime.editable_surface_visible())
                        .map_or_else(Task::none, |tab| {
                            tab.runtime.focus_editor(id).map(cosmic::Action::App)
                        });
                    Task::batch([request, focus])
                }
                Message::OpenLocation(id, location) => {
                    if self.active != Some(id) {
                        return Task::none();
                    }
                    self.open_location(id, location)
                }
                Message::LocationResolved(id, epoch, resolved) => {
                    self.location_resolved(id, epoch, resolved)
                }
                Message::LocationPreviews(id, generation, loaded) => {
                    self.apply_location_previews(id, generation, loaded);
                    Task::none()
                }
                Message::CloseLocations(id) => self.close_locations(id),
                Message::Jump(id, at) => {
                    // The diagnostics list is this message's only producer.
                    // Diagnostics are unsolicited and replace each other
                    // wholesale, so the rows on screen can describe text the
                    // buffer has moved past; jumping would land the caret on a
                    // line the diagnostic never named.
                    if !self.diagnostics_are_current(id) {
                        self.push_notice(
                            "these diagnostics describe an earlier version of the file".into(),
                        );
                        return Task::none();
                    }
                    // From Preview or Diff, the jump shows the buffer first:
                    // the reader clicked to see the line.
                    let Some(shown) = self
                        .tab_mut(id)
                        .and_then(|tab| tab.runtime.reveal_position(id, at).ok())
                    else {
                        return Task::none();
                    };
                    self.reconcile_completion_intent(id);
                    repository_task(shown)
                }
                Message::Key(event, captured) => {
                    if cagents_ui_kit::tab_history::released(&event) {
                        self.tab_history.finish(self.active);
                    }
                    if !self.modal_open()
                        && let Some(backwards) = cagents_ui_kit::tab_history::step_direction(&event)
                    {
                        let available: Vec<_> = self.tabs.iter().map(|tab| tab.id).collect();
                        self.tab_history.retain(|id| available.contains(&id));
                        if let Some(id) = self.tab_history.step(&available, self.active, backwards)
                        {
                            let select = self.select_tab(id);
                            return Task::batch([select, self.focus_active_editor()]);
                        }
                        return Task::none();
                    }
                    if let Some(task) = self.handle_find_key(&event, captured) {
                        return task;
                    }
                    if let Some(task) = self.handle_image_copy_key(&event, captured) {
                        return task;
                    }
                    if let Some(task) = self.handle_shortcut(&event, captured) {
                        return task;
                    }
                    if let keyboard::Event::KeyPressed {
                        key,
                        physical_key,
                        modifiers,
                        repeat: false,
                        ..
                    } = &event
                        && !self.modal_open()
                        // The editor's own binding has already asked.
                        && !captured
                        && cagents_ui_kit::interaction::completion_chord(key, *physical_key, *modifiers)
                    {
                        return self.update(Message::Complete);
                    }
                    Task::none()
                }
            }
        })();
        // A tab switch dismisses the outgoing strip without moving either
        // buffer's caret or carrying the query into another file.
        let find_closed = previous_tabs.0 != self.active
            && previous_tabs
                .0
                .and_then(|id| self.tab(id))
                .is_some_and(|tab| tab.runtime.find_is_open());
        if find_closed {
            let id = previous_tabs.0.unwrap();
            drop(
                self.tab_mut(id)
                    .unwrap()
                    .runtime
                    .update(RepositoryAction::CloseFind { card: id }),
            );
        }
        // Apply deferred preview scroll / Find / fragment restoration whenever
        // the active tab is loaded and unobstructed (covering tab switches,
        // closing the active tab, re-opening an owned file, and modal dismiss).
        let restored_view = if !self.modal_open() && !self.exiting {
            let was_preview = self
                .active
                .and_then(|id| self.tab(id))
                .is_some_and(|tab| tab.runtime.preview_surface_visible());
            let apply = self
                .active
                .and_then(|id| self.tab_mut(id).map(|tab| tab.apply_pending_view(id)))
                .unwrap_or_else(Task::none);
            let now_preview = self
                .active
                .and_then(|id| self.tab(id))
                .is_some_and(|tab| tab.runtime.preview_surface_visible());
            if !was_preview && now_preview {
                Task::batch([apply, self.focus_active_editor()])
            } else {
                apply
            }
        } else {
            Task::none()
        };
        let session = if navigation_changed || previous_tabs != (self.active, self.tabs.len()) {
            self.save_session()
        } else if view_changed && !self.session_settling && self.owns_session {
            // At most one write per settle period while the reader moves
            // around a file; one that changed nothing writes nothing.
            self.session_settling = true;
            cosmic::task::future(async {
                tokio::time::sleep(SESSION_SETTLE).await;
                Message::SessionSettled
            })
        } else {
            Task::none()
        };
        let refresh =
            self.can_refresh_visible() && (previous_tabs.0 != self.active || !was_refresh_visible);
        // Opening the pull requests panel catches its list or review up when
        // due, as returning to the window does.
        let review_shown = match self.active {
            Some(id)
                if !refresh && self.can_refresh_visible() && self.reviewing() && !was_reviewing =>
            {
                self.handle_review(
                    id,
                    pull_request_review::Action::RefreshIfDue(std::time::Instant::now()),
                )
            }
            _ => Task::none(),
        };
        if self.modal_open() {
            self.clear_pending_sidebar_focus();
        }
        Task::batch([
            task,
            restored_view,
            self.keep_focus_in_emptied_notices(had_notices),
            self.notification_focus(),
            self.open_requested_review(),
            // Only a change of the active tab is revealed: closing another
            // tab leaves the strip where the pointer had it.
            if previous_tabs.0 != self.active {
                self.reveal_active_tab()
            } else {
                Task::none()
            },
            if refresh {
                self.refresh_visible()
            } else {
                Task::none()
            },
            review_shown,
            session,
            self.sync_window_title(),
            if find_closed {
                // The find input just vanished; hand the keyboard to the
                // buffer the user switched to.
                self.focus_active_editor()
            } else {
                Task::none()
            },
        ])
    }

    fn subscription(&self) -> Subscription<Message> {
        let events = iced::event::listen_with(|event, status, window| match event {
            iced::Event::Mouse(iced::mouse::Event::ButtonPressed(iced::mouse::Button::Back)) => {
                Some(Message::Navigate(Direction::Back))
            }
            iced::Event::Mouse(iced::mouse::Event::ButtonPressed(iced::mouse::Button::Forward)) => {
                Some(Message::Navigate(Direction::Forward))
            }
            iced::Event::ClipboardReadFailed => Some(Message::ClipboardReadFailed),
            iced::Event::Keyboard(event) => Some(Message::Key(
                event,
                matches!(status, iced::event::Status::Captured),
            )),
            iced::Event::Window(window::Event::CloseRequested) => Some(Message::CloseWindow),
            iced::Event::Window(window::Event::Focused) => {
                Some(Message::WindowFocused(window, true))
            }
            iced::Event::Window(window::Event::Unfocused) => {
                Some(Message::WindowFocused(window, false))
            }
            iced::Event::Window(event) => window_geometry(&event)
                .map(|(size, resized)| Message::WindowResized(window, size, resized)),
            _ => None,
        });
        let refresh = if self.can_refresh_visible() {
            iced::time::every(std::time::Duration::from_secs(10)).map(|_| Message::RefreshVisible)
        } else {
            Subscription::none()
        };
        let frames = if self.sidebar_transition.is_some() {
            window::frames().map(|(_, now)| Message::Frame(now))
        } else {
            Subscription::none()
        };
        let review_requests = if self.watches_review_requests() {
            iced::time::every(pull_request_review::request_ui::monitor::tick_interval(
                self.window_focused,
            ))
            .map(|_| {
                Message::ReviewRequests(pull_request_review::request_ui::monitor::Action::Tick)
            })
        } else {
            Subscription::none()
        };
        Subscription::batch([
            events,
            refresh,
            frames,
            review_requests,
            Subscription::run(cagents_ui_kit::code_fence::updates)
                .map(|()| Message::MarkdownFencesReady),
            Subscription::run(cagents_ui_kit::math::updates).map(|()| Message::FormulasDrawn),
            self.document_tone_subscription(),
            Subscription::batch(
                self.tabs
                    .iter()
                    .map(|tab| tab.runtime.document_subscription(tab.id)),
            )
            .map(Message::Repository),
        ])
    }

    fn header_start(&self) -> Vec<Element<'_, Message>> {
        vec![
            icon_button(
                Icon::Sidebar,
                if self.sidebar_open {
                    "Hide sidebar"
                } else {
                    "Show sidebar"
                },
            )
            .chord(self.shortcuts.chord(EditorShortcut::ToggleSidebar))
            .selected(self.sidebar_open)
            .on_press_maybe((!self.modal_open()).then_some(Message::ToggleSidebar))
            .into(),
            self.navigation_button(Direction::Back),
            self.navigation_button(Direction::Forward),
            icon_button(Icon::OpenFile, "Open file")
                .chord(self.shortcuts.chord(EditorShortcut::OpenFile))
                .on_press_maybe((!self.modal_open()).then_some(Message::Choose(false)))
                .into(),
            icon_button(Icon::OpenFolder, "Open folder")
                .chord(self.shortcuts.chord(EditorShortcut::OpenFolder))
                .on_press_maybe((!self.modal_open()).then_some(Message::Choose(true)))
                .into(),
        ]
    }
    fn header_end(&self) -> Vec<Element<'_, Message>> {
        self.notices_control().into_iter().collect()
    }
    fn header_center(&self) -> Vec<Element<'_, Message>> {
        vec![self.tab_strip()]
    }
    fn view(&self) -> Element<'_, Message> {
        let mut body = Vec::new();
        // The COSMIC header above has no separator of its own: always rule
        // off the content below it, tabs or placeholder alike.
        body.push(design::horizontal_rule());
        body.extend(self.operation_recovery_strip());
        if let Some(tab) = self.current() {
            let mut editor = Vec::new();
            let mut toolbar_controls = Vec::new();
            if tab.review.is_open()
                && let Some(control) = tab
                    .review
                    .file_comment_control(self.modal_open(), tab.runtime.can_show_file_discussion())
            {
                toolbar_controls.push(
                    toolbar_actions(vec![control])
                        .map(move |action| Message::PullRequestReview(tab.id, action)),
                );
            }
            // Both act at the caret, which only Edit shows.
            if tab.attachment.document.is_some() && tab.runtime.editable_surface_visible() {
                toolbar_controls.push(toolbar_actions(vec![
                    // Completion is a fixed chord; see `interaction::completion_chord`.
                    icon_button(Icon::InsertText, "Complete")
                        .chord(Some("Ctrl+Space"))
                        .on_press_maybe((!self.modal_open()).then_some(Message::Complete))
                        .into(),
                    icon_button(Icon::Info, "Show symbol information")
                        .on_press_maybe((!self.modal_open()).then_some(Message::Hover))
                        .into(),
                ]));
            }
            let findable = tab.runtime.find_available();
            let mut find = icon_button(Icon::Search, "Find in file")
                .chord(self.shortcuts.chord(EditorShortcut::FindInFile))
                .selected(tab.runtime.find_is_open())
                .on_press_maybe((!self.modal_open() && findable).then_some(Message::FindInFile));
            if !findable {
                // A comparison, a picture or a diagram has no text to find.
                find = find.disabled_reason("There's no text to find in this view");
            }
            toolbar_controls.push(find.into());
            // Where the caret is, which opens Go to line like the chord does.
            // Last, so its changing width moves none of the controls.
            if let Some(caret) = tab.runtime.caret_status() {
                toolbar_controls.push(cagents_ui_kit::interaction::tooltip(
                    widget::button::custom(design::caption(caret.label()))
                        .class(cosmic::theme::Button::Text)
                        .padding([4, 8])
                        .on_press_maybe((!self.modal_open()).then_some(Message::GoToLine)),
                    cagents_ui_kit::interaction::TipBody::from("Go to line")
                        .shortcut(self.shortcuts.chord(EditorShortcut::GoToLine)),
                ));
            }
            let trailing = widget::row::with_children(toolbar_controls)
                .spacing(design::TOOLBAR_GROUP_SPACING)
                .align_y(iced::Alignment::Center)
                .into();
            // Let the shared toolbar own its height: its Find/replace strip
            // is a complete row below the file and shell action groups.
            if let Some(toolbar) = repository_widget::selected_file_chrome_mapped_with(
                tab.id,
                &tab.runtime,
                Some(trailing),
                &self.shortcuts.chords(),
                self.shortcuts.tab_focus(self.tab_moves_focus),
                tab.runtime
                    .shows_diff()
                    .then(|| repository_widget::DiffReview {
                        files: [false, true]
                            .map(|forward| tab.review.goes_past_changes(&tab.runtime, forward)),
                        ..Default::default()
                    }),
                Message::Repository,
            ) {
                editor.push(toolbar);
                editor.push(design::horizontal_rule());
            }
            let tab_id = tab.id;
            editor.push(
                repository_widget::view_with_review(
                    tab_id,
                    &tab.runtime,
                    tab.review.is_open().then_some(&tab.review),
                    self.shortcuts.tab_focus(self.tab_moves_focus),
                )
                .map(move |action| match action {
                    repository_widget::DiffViewAction::Repository(action) => {
                        Message::Repository(*action)
                    }
                    repository_widget::DiffViewAction::Review(action) => {
                        Message::PullRequestReview(tab_id, action)
                    }
                }),
            );
            // The review's own list says so while it is on screen.
            let listed = self.sidebar_mounted()
                && tab.git
                && self.sidebar_panel == WorktreePanel::PullRequests;
            if !listed
                && let Some(left) = tab
                    .review
                    .left_draft_notice(self.modal_open(), tab.review.draft_room(&tab.runtime))
            {
                editor.push(left.map(move |action| Message::PullRequestReview(tab.id, action)));
            }
            let locations = language::location_rows(tab);
            // A file with no problems gives the panel no room; one that has
            // had some keeps it until the file closes.
            // A Reload that lands as something other than text leaves no
            // file for the panel to be about.
            if !locations.is_empty()
                || !tab.attachment.results.diagnostics.is_empty()
                || (tab.problems_shown
                    && (tab.attachment.document.is_some() || tab.runtime.retains_reload_buffer()))
            {
                let listed = !locations.is_empty();
                let mut results = locations;
                if listed && !tab.attachment.results.diagnostics.is_empty() {
                    results.push(
                        widget::container(design::caption("Problems"))
                            .padding(language::ROW_TEXT_INSET)
                            .into(),
                    );
                }
                let presented = cagents_ui_kit::inspector::diagnostic_rows(
                    &tab.attachment.results.diagnostics,
                    cagents_ui_kit::inspector::LSP_ROW_LIMIT,
                );
                let stale = !presented.rows.is_empty() && !self.diagnostics_are_current(tab.id);
                let withheld = presented.withheld;
                for row in presented.rows {
                    let copy =
                        icon_button(Icon::Copy, format!("Copy full diagnostic: {}", row.label))
                            .compact()
                            .on_press(Message::Repository(RepositoryAction::CopyDiagnostic {
                                card: tab.id,
                                diagnostic: row.diagnostic.clone(),
                            }));
                    results.push(
                        widget::row::with_children(vec![
                            widget::button::custom(
                                widget::column::with_children(vec![
                                    design::caption(row.label).into(),
                                    design::body(row.message.into_owned())
                                        .wrapping(iced::widget::text::Wrapping::Word)
                                        .into(),
                                ])
                                .spacing(2),
                            )
                            .class(cosmic::theme::Button::Text)
                            .width(Length::Fill)
                            .on_press(Message::Jump(tab.id, row.at))
                            .into(),
                            copy.into(),
                        ])
                        .spacing(design::space::XS)
                        .align_y(iced::Alignment::Start)
                        .into(),
                    );
                }
                if withheld > 0 {
                    results.push(
                        design::caption(cagents_ui_kit::inspector::withheld_diagnostics_label(
                            withheld,
                        ))
                        .into(),
                    );
                }
                if results.is_empty() {
                    // Only a publication says the file is clean, which a
                    // reopened file waits for again.
                    let published = tab.attachment.diagnostics_version().is_some();
                    results.push(
                        design::caption(if published {
                            "No problems"
                        } else {
                            "Checking for problems\u{2026}"
                        })
                        .into(),
                    );
                }
                if stale {
                    // Say so where the rows are, rather than only refusing the
                    // jump once the user has already clicked one.
                    results.push(
                        design::caption(
                            "these diagnostics describe an earlier version of the file",
                        )
                        .wrapping(iced::widget::text::Wrapping::Word)
                        .into(),
                    );
                }
                editor.push(design::horizontal_rule());
                editor.push(
                    widget::scrollable(
                        widget::column::with_children(results)
                            .spacing(4)
                            .padding(design::with_vertical_rail(iced::Padding::ZERO)),
                    )
                    .direction(iced::widget::scrollable::Direction::Vertical(
                        design::scrollbar(),
                    ))
                    .height(if listed { 210 } else { 150 })
                    .into(),
                );
            }
            let mut workspace = Vec::new();
            let progress = self.sidebar_progress();
            if self.sidebar_mounted() {
                let width = self.sidebar_width();
                let panel = if tab.git {
                    self.sidebar_panel
                } else {
                    WorktreePanel::Files
                };
                let sidebar = if panel == WorktreePanel::PullRequests {
                    let id = tab.id;
                    sidebar::worktree_sidebar_with_body(
                        &tab.sidebar,
                        &tab.navigation,
                        width,
                        self.modal_open(),
                        panel,
                        tab.git,
                        review_panel(
                            &tab.review,
                            self.modal_open(),
                            tab.review.draft_room(&tab.runtime),
                            &self.shortcuts.chords(),
                        )
                        .map(move |action| Message::PullRequestReview(id, action)),
                        self.settings_footer(),
                        Message::Sidebar,
                    )
                } else {
                    sidebar::worktree_sidebar_with_footer(
                        &tab.sidebar,
                        &tab.navigation,
                        width,
                        self.modal_open(),
                        panel,
                        tab.git,
                        self.settings_footer(),
                        Message::Sidebar,
                    )
                };
                workspace.push(cagents_ui_kit::interaction::reveal_leading_width(
                    sidebar, width, progress,
                ));
                // The files panel carries no trailing rule of its own: the
                // splitter draws the single sidebar border and the drag
                // handle. A second divider here would double the border.
                workspace.push(
                    Splitter::new(
                        iced::id::Id::new("ceditor.sidebar-splitter"),
                        "Resize sidebar",
                        width,
                        sidebar::EXPANDED_WIDTH_MIN,
                        sidebar::EXPANDED_WIDTH_MAX,
                        splitter::Edge::Trailing,
                        self.modal_open(),
                        |width| Message::Sidebar(SidebarAction::Resize { width }),
                        || Message::Sidebar(SidebarAction::ResizeFinished),
                    )
                    .into(),
                );
            }
            workspace.push(
                widget::column::with_children(editor)
                    .width(Length::Fill)
                    .height(Length::Fill)
                    .into(),
            );
            body.push(cagents_ui_kit::interaction::drive_animation(
                widget::row::with_children(workspace).height(Length::Fill),
                self.sidebar_transition.is_some(),
            ));
        } else {
            body.push(
                widget::column::with_children(vec![
                    widget::container(
                        widget::column::with_children(vec![
                            widget::text::title1("Nothing open").into(),
                            widget::text::body("Write a note, or open a file or folder. Notes are kept as you type; save one as a file whenever you like.").into(),
                            self.empty_actions(),
                        ])
                        .spacing(16),
                    )
                    .padding(32)
                    .height(Length::Fill)
                    .into(),
                    design::horizontal_rule(),
                    self.settings_footer(),
                ])
                .height(Length::Fill)
                .into(),
            );
        }
        if self.clipboard_read_failed {
            body.push(
                widget::container(
                    widget::row::with_children(vec![
                        design::body(iced::runtime::clipboard::ReadError::MESSAGE)
                            .width(Length::Fill)
                            .into(),
                        icon_button(Icon::Close, "Dismiss clipboard error")
                            .on_press_maybe(
                                (!self.modal_open()).then_some(Message::DismissClipboardRead),
                            )
                            .into(),
                    ])
                    .align_y(iced::Alignment::Center),
                )
                .padding(design::space::S)
                .class(cosmic::theme::Container::Dialog(false))
                .into(),
            );
        }
        let content = cagents_ui_kit::interaction::reserve_tab_history(
            widget::column::with_children(body).height(Length::Fill),
            !self.modal_open(),
            [&self.shortcuts.back, &self.shortcuts.forward]
                .map(|chord| cagents::settings::parse_shortcut(chord).ok()),
        );
        // Every press in the window, so the editor knows whether the reader
        // reached it from the keyboard, and Tab after Escape moves on from
        // the editor rather than from the window's first control.
        cagents_ui_kit::interaction::window_input(
            content,
            self.core.keyboard_nav() && !self.modal_open(),
        )
    }

    fn dialog(&self) -> Option<Element<'_, Message>> {
        if self.checkout_dialog.is_some() || self.checkout_history_open {
            return self.checkout_view();
        }
        if let Some(pending) = self.pending_discard() {
            return Some(dialog_overlay(
                sidebar::discard_confirmation_dialog(
                    pending,
                    widget::Id::new("dialog.question.DiscardChanges"),
                )
                .map(Message::Sidebar),
                Message::Sidebar(SidebarAction::CancelDiscard),
            ));
        }
        if let Some(pending) = self.pending_git_confirmation() {
            return Some(dialog_overlay(
                sidebar::git_confirmation_dialog(
                    pending,
                    self.current()
                        .and_then(|tab| tab.sidebar.source_control.as_ref()),
                    pending.question().surface_id(),
                )
                .map(Message::Sidebar),
                Message::Sidebar(SidebarAction::CancelGitConfirmation),
            ));
        }
        if let Some(dialog) = &self.file_dialog {
            return Some(self.file_dialog_view(dialog));
        }
        if let Some(id) = self.closing {
            let tab = self.tab(id)?;
            let untitled_note = self.tab_is_untitled(tab) && self.untitled_has_content(id);
            let deleted = tab.deleted && tab.runtime.blocks_navigation();
            let overwrites = self.closing_overwrites(tab);
            let newer = tab.runtime.newer_on_disk().filter(|_| overwrites);
            let notice: Option<std::borrow::Cow<'_, str>> = match (newer, tab.runtime.save_error())
            {
                (Some(newer), Some(error)) => Some(format!("{newer} {error}").into()),
                (newer, error) => newer.or(error).map(Into::into),
            };
            let ready =
                !tab.runtime.blocks_navigation() && tab.mutation.is_none() && !untitled_note;
            let mut controls = vec![
                widget::button::standard("Cancel")
                    .id(widget::Id::new("ceditor.close.cancel"))
                    .on_press(Message::CancelClose)
                    .into(),
            ];
            if ready {
                controls.push(
                    widget::button::standard("Close")
                        .id(widget::Id::new("ceditor.close.confirm"))
                        .on_press(Message::ConfirmClose)
                        .into(),
                );
            } else {
                if (tab.runtime.can_abandon_unsaved_changes() || untitled_note)
                    && tab.mutation.is_none()
                {
                    controls.push(
                        widget::button::destructive("Discard and close")
                            .id(widget::Id::new("ceditor.close.discard"))
                            .on_press(Message::DiscardClose)
                            .into(),
                    );
                }
                if tab.runtime.can_save() || untitled_note || deleted {
                    controls.push(
                        widget::button::standard(if untitled_note {
                            "Save and close"
                        } else if deleted {
                            "Save as"
                        } else {
                            tab.runtime.closing_save().label()
                        })
                        // Its own control, so that a second Enter meant for
                        // Save doesn't press what takes its place.
                        .id(widget::Id::new(if overwrites {
                            "ceditor.close.overwrite"
                        } else {
                            "ceditor.close.save"
                        }))
                        .on_press(if overwrites {
                            Message::OverwriteClose
                        } else {
                            Message::SaveClose
                        })
                        .into(),
                    );
                }
            }
            return Some(dialog_overlay(
                dialog_surface(
                    widget::column::with_children(vec![
                        widget::text::title3(if untitled_note {
                            "Save this note?"
                        } else if deleted {
                            "Keep your unsaved edits?"
                        } else if ready {
                            "Close tab?"
                        } else if overwrites {
                            "Overwrite the file on disk?"
                        } else {
                            "Finish saving before closing"
                        })
                        .into(),
                        widget::text::body(notice.unwrap_or_else(|| {
                            if tab.mutation.is_some() {
                                "A Git operation is still running."
                            } else if untitled_note {
                                "This note has not been saved to a file yet."
                            } else if deleted {
                                "This file was deleted, but its tab has unsaved edits. Save them as a new file, or discard them."
                            } else if ready {
                                "The tab is ready to close."
                            } else {
                                "This file has unsaved changes or an unfinished save."
                            }
                            .into()
                        }))
                        .into(),
                        widget::row::with_children(controls).spacing(8).into(),
                    ])
                    .spacing(16),
                    520.0,
                ),
                Message::CancelClose,
            ));
        }
        if let Some(palette) = &self.quick_open {
            return Some(self.quick_open_view(palette));
        }
        if !self.settings_open {
            return None;
        }
        Some(self.settings_dialog(self.window_size))
    }
}

/// What to tell of a finished Git action, if anything.
fn mutation_notice(result: Result<MutationOutcome, String>) -> Option<String> {
    match result {
        Ok(MutationOutcome::Applied { .. }) => None,
        Ok(MutationOutcome::NotApplied { failure }) => Some(sidebar::failure_text(&failure)),
        Ok(MutationOutcome::OutcomeUnknown { failure }) => {
            let why = sidebar::failure_text(&failure);
            Some(format!("Git outcome is uncertain: {why}"))
        }
        Ok(MutationOutcome::PartiallyApplied { failures, .. }) => Some(format!(
            "Some paths were not changed: {}",
            failures
                .iter()
                .map(sidebar::failure_text)
                .collect::<Vec<_>>()
                .join("; ")
        )),
        Err(error) => Some(error),
    }
}

/// Where the files from before an abort are, for whoever wants one back.
fn abort_snapshot_text(kind: OperationKind, refname: &str) -> String {
    format!(
        "Your files as they were before aborting the {} are saved in {refname}. To read one: git show '{refname}:path/to/file'",
        kind.noun()
    )
}
