//! Utility cards, window-view persistence, theme appearance, and settings drafts for [`Cagents`].

use super::*;
use crate::new_agents::Defaults;
use cosmic::app::Task;
use std::sync::atomic::{AtomicU64, Ordering};

/// Settings save-generation tracking, chat-preference dirty set, and
/// serialized disk save lanes for both settings and window-view state.
pub(super) struct State {
    /// The settings last saved or adopted, shared with the save lane rather
    /// than copied into every save.
    pub(super) base: Arc<AppSettings>,
    pub(super) save_generation: u64,
    pub(super) pending_chat_preferences: HashMap<settings::ChatPreference, u64>,
    pub(super) ack_generation: u64,
    /// The newest save that failed, written by the save itself whichever
    /// part of the app asked for it; see [`Self::is_settled_at`].
    pub(super) failed_generation: Arc<AtomicU64>,
    pub(super) reset_generation: Option<u64>,
    /// The newest reset a save has made, written by the save itself, so a
    /// later save that fails is not mistaken for the reset failing.
    pub(super) made_reset: Arc<AtomicU64>,
    /// The newest save that would make the pending reset.
    reset_carried: u64,
    /// The last reset the person was told of. A later save can finish it, or
    /// be heard of before it.
    told_reset: u64,
    /// The copy of the settings file made for the reset under way.
    pub(super) kept_copy: Option<PathBuf>,
    /// The settings the reset under way took out of force, and whether they
    /// could be saved, for a reset that doesn't go through.
    before_reset: Option<(Box<AppSettings>, bool)>,
    /// What the last read found wrong with the settings file, as reported
    /// under [`NoticeKey::SettingsFile`].
    pub(super) file_problem: Option<settings::FileProblem>,
    /// Whether the file was mended, so changes that could not be saved to it
    /// are saved once it is adopted.
    pub(super) file_mended: bool,
    pub(super) save_lane: Arc<std::sync::Mutex<Option<SettingsSaved>>>,
    pub(super) window_view_save_lane: Arc<std::sync::Mutex<u64>>,
    pub(super) window_view_save_pending: bool,
    /// What the view this window opened with held that only another version
    /// of cagents knows.
    pub(super) unknown_view: Option<Arc<serde_json::Value>>,
    pub(super) merged_worktree_reload_generation: Option<u64>,
    /// Terminal cards that refused the last theme pass when several did,
    /// backing the shared [`NoticeKey::TerminalThemes`] summary until each
    /// starts, reconnects, or closes.
    pub(super) refused_terminal_themes: HashSet<CardId>,
}

impl State {
    pub(super) fn new(settings: &AppSettings) -> Self {
        Self {
            base: Arc::new(settings.clone()),
            save_generation: 0,
            pending_chat_preferences: HashMap::new(),
            ack_generation: 0,
            failed_generation: Default::default(),
            reset_generation: None,
            made_reset: Default::default(),
            reset_carried: 0,
            told_reset: 0,
            kept_copy: None,
            before_reset: None,
            file_problem: None,
            file_mended: false,
            save_lane: Arc::new(std::sync::Mutex::new(None)),
            window_view_save_lane: Default::default(),
            window_view_save_pending: false,
            unknown_view: None,
            merged_worktree_reload_generation: None,
            refused_terminal_themes: HashSet::new(),
        }
    }

    pub(super) fn has_in_flight_save(&self) -> bool {
        self.ack_generation < self.save_generation
    }

    /// Whether a read of the file made at `generation` is newer than every
    /// save: the last one is acknowledged, or failed and changed nothing.
    pub(super) fn is_settled_at(&self, generation: u64) -> bool {
        generation == self.ack_generation
            && (self.save_generation == self.ack_generation
                || self.save_generation == self.failed_generation())
    }

    pub(super) fn failed_generation(&self) -> u64 {
        self.failed_generation.load(Ordering::Acquire)
    }

    /// Whether the pending reset was not made and no save can still make it:
    /// every one that carried it failed.
    fn reset_failed(&self) -> bool {
        self.reset_generation.is_some_and(|reset| {
            self.failed_generation() >= self.reset_carried
                && self.made_reset.load(Ordering::Acquire) < reset
        })
    }

    pub(super) fn record_chat_preference(&mut self, preference: settings::ChatPreference) {
        self.pending_chat_preferences
            .insert(preference, self.save_generation + 1);
    }

    pub(super) fn mark_reset_pending(&mut self) {
        self.reset_generation = Some(self.save_generation + 1);
        self.reset_carried = self.save_generation + 1;
    }

    pub(super) fn advance_save_generation(&mut self) -> u64 {
        self.save_generation += 1;
        self.save_generation
    }

    /// Monotonically records a completed settings save, returning its saved
    /// path when this generation supersedes or matches the latest ack.
    pub(super) fn acknowledge_save(&mut self, saved: SettingsSaved) -> Option<PathBuf> {
        if saved.generation < self.ack_generation {
            return None;
        }
        self.ack_generation = saved.generation;
        self.pending_chat_preferences
            .retain(|_, generation| *generation > saved.generation);
        self.base = saved.settings;
        if self
            .reset_generation
            .is_some_and(|generation| saved.generation >= generation)
            // One that failed is undone instead.
            && !self.reset_failed()
        {
            self.reset_generation = None;
            self.kept_copy = None;
            self.before_reset = None;
        } else if saved.reset.is_some()
            && let Some((before, write_blocked)) = &mut self.before_reset
        {
            // Another reset is under way. If it fails, the file is as this
            // one left it.
            **before = (*self.base).clone();
            *write_blocked = false;
        }
        Some(saved.path)
    }

    pub(super) fn mark_window_view_save_pending(&mut self) -> bool {
        !std::mem::replace(&mut self.window_view_save_pending, true)
    }

    pub(super) fn take_window_view_save_pending(&mut self) -> bool {
        std::mem::take(&mut self.window_view_save_pending)
    }
}

impl Cagents {
    pub(super) fn utility_card(&self, kind: &CardKind) -> Option<CardId> {
        self.card_indices.utility_card(&self.durable.cards, kind)
    }

    /// Whether an open utility pane of `kind` is currently visible on screen.
    pub(super) fn utility_pane_visible(&self, kind: &CardKind) -> bool {
        let Some(card) = self.utility_card(kind) else {
            return false;
        };
        if self.workspace.visibility(card) == Some(VisibilityClass::Visible) {
            return true;
        }
        if !self.card_indices.has_duplicate_utility(&self.durable.cards) {
            return false;
        }
        self.workspace.mounted_visibility().any(|(id, class)| {
            class == VisibilityClass::Visible
                && self
                    .card_state(id)
                    .is_some_and(|state| state.existence.is_open() && state.kind == *kind)
        })
    }

    /// Whether the settings pane is the focused card, and shows the settings.
    pub(super) fn settings_card_focused(&self) -> bool {
        self.project_page.project().is_none()
            && self
                .workspace
                .focused()
                .is_some_and(|card| matches!(self.cards.get(&card), Some(CardRuntime::Settings)))
    }

    pub(super) fn work_card_focused(&self) -> bool {
        self.workspace
            .focused()
            .is_some_and(|card| matches!(self.cards.get(&card), Some(CardRuntime::Work)))
    }

    /// Shows the window's one pane of a utility `kind` where the user is.
    ///
    /// A utility pane shows application state, not a place, so like a browser
    /// it is nobody's worktree: in a worktree it joins every worktree's strip,
    /// and in a channel it joins that channel. Asking for it again from
    /// somewhere it is not visible moves it here instead of taking the user
    /// away from their work to wherever it was last opened.
    pub(super) fn open_utility_card(&mut self, kind: CardKind) -> Task<Message> {
        if kind == CardKind::Settings {
            self.leave_project_page();
        }
        self.show_utility_card(kind)
    }

    /// [`Self::open_utility_card`], whatever the pane shows.
    pub(super) fn show_utility_card(&mut self, kind: CardKind) -> Task<Message> {
        debug_assert!(kind.is_utility());
        let Some(id) = self.utility_card(&kind) else {
            return self.add_utility_card(kind);
        };
        // The pane is on its way out and cannot take focus; asking for it
        // again means the user wants it after all, so it comes back as soon
        // as the close lands rather than the request being lost.
        if self
            .workspace
            .pending_close()
            .is_some_and(|handoff| handoff.unmounting == id)
        {
            self.reopen_utility = Some(kind);
            return Task::none();
        }
        let rehome = if self.workspace.order().any(|card| card == id) {
            Task::none()
        } else {
            self.rehome_utility_card(id)
        };
        let focus = match self.workspace.focus(id) {
            // Focusing also hands the pane the keyboard, even when it was
            // already the focused card.
            Ok(update) => self.apply_viewport(update, true, DurableChange::None),
            Err(error) => {
                self.report_strip_error(StripAttempt::Focus, Some(id), &error);
                Task::none()
            }
        };
        let read = self.note_chosen(id);
        Task::batch([rehome, focus, read])
    }

    pub(super) fn add_utility_card(&mut self, kind: CardKind) -> Task<Message> {
        let id = CardId::new();
        let title = card_kind_labels(Some(&kind)).type_label.to_owned();
        let runtime = CardRuntime::utility(&kind);
        let card = CardState {
            id,
            generation: self.durable.generation,
            title: title.clone(),
            width_fraction: self.new_pane_fraction(self.settings.default_column_fraction),
            existence: Existence::Open,
            kind,
        };
        let (index, durable_index) = self.pane_insertion_indices();
        let update = match self.workspace.add_card(
            WorkspaceCard::new(id, title, CardWidth::Fraction(card.width_fraction))
                .expect("utility card has a valid width"),
            index,
            true,
        ) {
            Ok(update) => update,
            Err(error) => {
                self.report_strip_error(StripAttempt::Open, Some(id), &error);
                return Task::none();
            }
        };
        let durable = Arc::make_mut(&mut self.durable);
        durable.cards.insert(durable_index, card);
        durable.focused = Some(id);
        self.set_presence(id, Exposure::Visible, Residency::Hot);
        self.register_channel_card(id);
        self.cards.insert(id, runtime);
        // No shared view holds a utility pane, so showing one is saved like
        // any other move of where this window is.
        self.apply_viewport(update, true, DurableChange::Navigation)
    }

    /// Moves an open utility pane into the strip on screen, beside the
    /// focused card, out of whichever channel held it.
    pub(super) fn rehome_utility_card(&mut self, id: CardId) -> Task<Message> {
        let (index, durable_index) = self.pane_insertion_indices();
        let given_name = self.given_pane_name(id).map(str::to_owned);
        let durable = Arc::make_mut(&mut self.durable);
        let Some(from) = durable.cards.iter().position(|card| card.id == id) else {
            return Task::none();
        };
        let card = durable.cards.remove(from);
        let (title, width) = (
            given_name.unwrap_or_else(|| {
                browser_host::presentation_title(&card.kind, &card.title).to_owned()
            }),
            card.width_fraction,
        );
        let durable_index = if from < durable_index {
            durable_index - 1
        } else {
            durable_index
        };
        durable
            .cards
            .insert(durable_index.min(durable.cards.len()), card);
        durable.card_scopes.remove(&id);
        self.worktree_owners.remove(&id);
        for channel in &mut durable.channels {
            channel.cards.retain(|card| *card != id);
            if channel.focused == Some(id) {
                channel.focused = channel.cards.first().copied();
            }
        }
        self.register_channel_card(id);
        let update =
            match self
                .workspace
                .add_card(WorkspaceCard::from_saved(id, &title, width), index, true)
            {
                Ok(update) => update,
                Err(error) => {
                    self.report_strip_error(StripAttempt::Open, Some(id), &error);
                    return Task::none();
                }
            };
        // Leaving a channel takes nothing out of its view, which never held
        // the pane: this moves only where the window shows it.
        self.apply_viewport(update, true, DurableChange::Navigation)
    }

    pub(super) fn prune_pane_title_overrides(&mut self) {
        if self.chrome_ui.user_titles.is_empty() {
            self.chrome_ui.published_titles.clear();
            if self.chrome_ui.agent_names.is_empty() {
                return;
            }
        }
        let retained: HashSet<_> = self
            .durable
            .cards
            .iter()
            .map(|card| card.id)
            .chain(self.recently_closed.iter().map(|(card, _)| card.id))
            .collect();
        if !self.chrome_ui.user_titles.is_empty() {
            self.chrome_ui
                .user_titles
                .retain(|id, _| retained.contains(id));
            let user_titles = &self.chrome_ui.user_titles;
            self.chrome_ui
                .published_titles
                .retain(|id| user_titles.contains_key(id));
        }
        // Only a change bumps the names' revision, which republishes them.
        if self
            .chrome_ui
            .agent_names
            .keys()
            .any(|id| !retained.contains(id))
        {
            self.chrome_ui
                .agent_names
                .retain(|id, _| retained.contains(id));
        }
    }

    #[cfg(test)]
    pub(super) fn capture_window_view(&self) -> WindowView {
        let mut view = self.capture_view_but_strip();
        self.scroll_captured_view(&mut view);
        view
    }

    fn scroll_captured_view(&self, view: &mut WindowView) {
        // The workspace's camera is not the scope's under it.
        view.scroll_strip(
            self.slots_ui.installed,
            self.durable.active_channel,
            self.active_workspace.as_deref(),
            self.workspace.resting_offset(),
        );
    }

    /// The window's view, but for how far the strip it shows is scrolled now.
    pub(super) fn capture_view_but_strip(&self) -> WindowView {
        let view = WindowView {
            user_titles: (*self.chrome_ui.user_titles).clone(),
            published_titles: self.chrome_ui.published_titles.clone(),
            titles_separated: self.chrome_ui.forgotten_titles.is_empty(),
            projects_sidebar_collapsed: self.chrome_ui.projects_collapsed,
            sidebar_width: self.settings.sidebar_width,
            inspector_width: self.settings.inspector_width,
            inspector_fit: self.settings.inspector_fit,
            context_inspector_open: self
                .workspace
                .focused()
                .is_some_and(|card| self.pane_inspectors.is_open(card)),
            open_inspectors: Some(self.saved_open_inspectors()),
            inspector_choices: Some(self.saved_inspector_choices()),
            context_sections: self.context_sections,
            sidebar: self.sidebar_state.saved_view(),
            sidebar_binding: Some(WindowSidebarBinding {
                worktree: self.sidebar_state.active_worktree().cloned(),
            }),
            worktree_offsets: self.worktree_offsets.clone(),
            channel_offsets: self.channel_offsets.clone(),
            settings_category: Some(self.settings_ui.category),
            settings_search: self.settings_ui.search.clone(),
            acknowledged_merged_worktree_notices: self
                .project_ui
                .acknowledged_merged_worktree_notices
                .clone(),
            saw_disk_is_full: self.device_ui.disk_notice.seen,
            slots: self.slots_ui.slots.clone(),
            put_away: self.put_away.cards().collect(),
            frame: self.window_geometry.frame(),
            slots_offset: None,
            unknown: self.settings_persistence.unknown_view.clone(),
        };
        #[cfg(test)]
        terminal_output_tests::record_captured_view(&view.sidebar);
        view
    }

    /// What [`Self::capture_view_but_strip`] would find now, and the place it
    /// shows, as a number that stays the same while none of it changes. Asked
    /// after every update, so it copies nothing.
    pub(super) fn window_view_stamp(&self) -> u64 {
        use std::hash::{BuildHasher, Hash, Hasher};
        let mut stamp = foldhash::fast::FixedState::default().build_hasher();
        crate::revision::Revisioned::revision(&self.chrome_ui.user_titles).hash(&mut stamp);
        for card in &self.chrome_ui.published_titles {
            card.hash(&mut stamp);
        }
        self.chrome_ui.forgotten_titles.is_empty().hash(&mut stamp);
        self.chrome_ui.projects_collapsed.hash(&mut stamp);
        self.settings.sidebar_width.to_bits().hash(&mut stamp);
        self.settings.inspector_width.to_bits().hash(&mut stamp);
        let fit = self.settings.inspector_fit;
        for width in [
            fit.narrow_width,
            fit.medium_width,
            fit.wide_width,
            fit.wider_width,
            fit.floating_width,
        ] {
            width.map(f32::to_bits).hash(&mut stamp);
        }
        let focused = self.workspace.focused();
        focused.hash(&mut stamp);
        focused
            .is_some_and(|card| self.pane_inspectors.is_open(card))
            .hash(&mut stamp);
        self.inspector_choices_stamp().hash(&mut stamp);
        self.context_sections.hash(&mut stamp);
        self.sidebar_state.hash_saved_view(&mut stamp);
        self.sidebar_state.active_worktree().hash(&mut stamp);
        for (path, offset) in &self.worktree_offsets {
            // The bytes: hashing a path takes it apart first.
            path.as_os_str().hash(&mut stamp);
            offset.to_bits().hash(&mut stamp);
        }
        for (channel, offset) in &self.channel_offsets {
            channel.hash(&mut stamp);
            offset.to_bits().hash(&mut stamp);
        }
        self.settings_ui.category.hash(&mut stamp);
        self.settings_ui.search.hash(&mut stamp);
        self.project_ui
            .acknowledged_merged_worktree_notices
            .hash(&mut stamp);
        self.device_ui.disk_notice.seen.hash(&mut stamp);
        self.slots_ui.slots.hash_saved(&mut stamp);
        for card in self.put_away.cards() {
            card.hash(&mut stamp);
        }
        self.window_geometry.frame().hash(&mut stamp);
        self.slots_ui.installed.hash(&mut stamp);
        self.durable.active_channel.hash(&mut stamp);
        self.active_workspace.hash(&mut stamp);
        self.returns_to().hash(&mut stamp);
        stamp.finish()
    }

    /// The window's view as it is now, to be written off the event loop.
    /// `None` when the window has no store to keep it in.
    pub(super) fn capture_window_view_save(&mut self) -> Option<WindowViewSave> {
        let mut view = self.capture_view_but_strip();
        self.carry_view_snapshot(&view);
        self.scroll_captured_view(&mut view);
        Some(WindowViewSave {
            store: self.session.as_ref()?.operation_store(),
            view,
            carried: self.carried.view_changes(),
            revision: crate::revision::next_revision(),
            committed: Arc::clone(&self.settings_persistence.window_view_save_lane),
        })
    }

    pub(super) fn checkpoint_window_view(&mut self) -> Task<Message> {
        if !self.settings_persistence.take_window_view_save_pending() {
            return Task::none();
        }
        self.save_window_view_task()
    }

    pub(super) fn save_window_view_task(&mut self) -> Task<Message> {
        let Some(save) = self.capture_window_view_save() else {
            return Task::none();
        };
        cosmic::task::future(async move {
            let result = tokio::task::spawn_blocking(move || save.write())
                .await
                .map_err(|error| error.to_string())
                .and_then(|result| result);
            Message::WindowViewSaved(result)
        })
    }

    pub(super) fn capture_settings_save(&mut self) -> Result<SettingsSave, String> {
        #[cfg(test)]
        terminal_output_tests::record_settings_capture();
        self.prune_pane_title_overrides();
        if self.settings_write_blocked {
            return Err(
                "settings were not loaded successfully; use Reset all settings to replace them"
                    .to_owned(),
            );
        }
        let path = match self.settings_path.clone() {
            Some(path) => path,
            None => settings::default_path().map_err(|error| error.to_string())?,
        };
        let generation = self.settings_persistence.advance_save_generation();
        // A save must not write the defaults of a reset that failed, nor
        // reset the file after all, before the window hears of the failure.
        // The save lane can fail it at any moment, so this is asked once.
        let reset_failed = self.settings_persistence.reset_failed();
        let undone = reset_failed
            .then(|| self.settings_without_reset())
            .flatten();
        let reset_generation = self
            .settings_persistence
            .reset_generation
            .filter(|_| !reset_failed);
        if reset_generation.is_some() {
            self.settings_persistence.reset_carried = generation;
        }
        Ok(SettingsSave {
            generation,
            path,
            base: Arc::clone(&self.settings_persistence.base),
            desired: undone.unwrap_or_else(|| self.settings.clone()),
            lane: Arc::clone(&self.settings_persistence.save_lane),
            failed: Arc::clone(&self.settings_persistence.failed_generation),
            made_reset: Arc::clone(&self.settings_persistence.made_reset),
            chat_preferences: self.settings_persistence.pending_chat_preferences.clone(),
            reset_generation,
            kept_copy: self.settings_persistence.kept_copy.clone(),
            keeps_trust: self.settings_ui.device_trust.is_some(),
        })
    }

    pub(super) fn acknowledge_settings_save(&mut self, saved: SettingsSaved) {
        if let Some(reset) = &saved.reset
            && reset.generation > self.settings_persistence.told_reset
        {
            self.settings_persistence.told_reset = reset.generation;
            self.report_settings_reset(reset.kept.as_deref());
        }
        if let Some(path) = self.settings_persistence.acknowledge_save(saved) {
            self.settings_path = Some(path);
        }
    }

    /// Why an update would lose a setting the person changed in this window,
    /// which starts again from settings.toml. Those are what Settings shows
    /// and what "Make default" made one, so changing it back ends the wait. A
    /// choice made anywhere else, such as a filter or what was used last,
    /// isn't worth going without updates.
    pub(super) fn unsaved_setting(&self) -> Option<&'static str> {
        let saved: &AppSettings = &self.settings_persistence.base;
        let shown = SettingsDraft::from_settings(&AppSettings {
            // The window's layout keeps this one too.
            inspector_width: saved.inspector_width,
            ..self.settings.clone()
        });
        // Settings lists these beside its draft, as trusted or not.
        let trusts = |settings: &AppSettings, project: &str| {
            settings.trusts_project(Path::new(project)) == Some(true)
        };
        let changed = shown != SettingsDraft::from_settings(saved)
            || self
                .settings
                .project_trust
                .keys()
                .chain(saved.project_trust.keys())
                .any(|project| trusts(&self.settings, project) != trusts(saved, project))
            || Defaults::of(&self.settings).set_choices() != Defaults::of(saved).set_choices();
        let refused = self.settings_write_blocked
            || self
                .settings_persistence
                .file_problem
                .as_ref()
                .is_some_and(settings::FileProblem::refuses_file);
        changed.then_some(if refused {
            "A setting you changed isn't saved, because settings.toml can't be read. Fix the file, or change the setting back, then update."
        } else {
            "A setting you changed couldn't be saved. Try the update again, or change the setting back first."
        })
    }

    /// Takes in how a save of the settings beside the workspace's ended. The
    /// workspace doesn't depend on it, and one that failed was told of by the
    /// change it was for.
    pub(super) fn settle_settings_save(&mut self, saved: Result<SettingsSaved, String>) {
        match saved {
            Ok(saved) => self.acknowledge_settings_save(saved),
            Err(error) => tracing::warn!(%error, "saved the workspace without the settings"),
        }
    }

    pub(super) fn save_chat_preference(
        &mut self,
        preference: settings::ChatPreference,
    ) -> Task<Message> {
        // An unreadable settings file still permits a local choice.
        if self.settings_path.is_none() || self.settings_write_blocked {
            return Task::none();
        }
        self.settings_persistence.record_chat_preference(preference);
        self.save_settings_task(false)
    }

    /// Saves what new chats start with, changed on purpose with "Make
    /// default": a failure to is said, unlike one to remember a choice made in
    /// a chat.
    pub(super) fn save_new_chat_choices(
        &mut self,
        choices: impl IntoIterator<Item = settings::ChatPreference>,
    ) -> Task<Message> {
        for choice in choices {
            self.settings_persistence.record_chat_preference(choice);
        }
        self.save_settings_task(false)
    }

    pub(super) fn save_settings_now(&mut self) -> Result<(), String> {
        let save = self.capture_settings_save();
        // The final SQLite view does not need a writable settings file or
        // the settings writer's lock.
        if let Some(view) = self.capture_window_view_save()
            && let Err(error) = view.write()
        {
            tracing::error!(%error, "failed to persist the final window view");
        }
        let saved = save?.run()?;
        self.acknowledge_settings_save(saved);
        Ok(())
    }

    pub(super) fn save_settings_task(&mut self, reset: bool) -> Task<Message> {
        if reset {
            self.settings_persistence.mark_reset_pending();
        }
        let save = self.capture_settings_save();
        let generation = self.settings_persistence.save_generation;
        // Each is written, and reported, whatever becomes of the other.
        let view = self.save_window_view_task();
        let settings = cosmic::task::future(async move {
            let result = tokio::task::spawn_blocking(move || save?.run())
                .await
                .map_err(|error| error.to_string())
                .and_then(|result| result);
            Message::SettingsSaved { generation, result }
        });
        Task::batch([view, settings])
    }

    pub(super) fn capture_workspace_save(&mut self) -> Result<WorkspaceSave, String> {
        self.materialize_replica_snapshot();
        let flush = self
            .session
            .as_ref()
            .ok_or_else(|| "this window has nowhere to save".to_owned())?
            .request_flush()?;
        Ok(WorkspaceSave {
            edits: Vec::new(),
            settings: self.capture_settings_save(),
            view: self.capture_window_view_save(),
            flush,
        })
    }

    /// [`Self::capture_workspace_save`] for a window whose process is about to
    /// be replaced, with the unsaved text of its open files.
    pub(super) fn capture_update_save(&mut self) -> Result<WorkspaceSave, String> {
        let edits = self
            .cards
            .values()
            .filter_map(|runtime| match runtime {
                CardRuntime::Repository(editor) => editor.unwritten_edits(),
                _ => None,
            })
            .collect();
        self.capture_workspace_save()
            .map(|save| WorkspaceSave { edits, ..save })
    }

    pub(super) fn synchronize_lifecycle_budget(&mut self) {
        self.lifecycle.update_budget(LifecycleBudget {
            max_hot_cards: self.settings.max_hot_cards,
            offscreen_grace: Duration::from_millis(self.settings.hibernation_delay_ms),
        });
    }

    /// Re-derives the pending sweep from the manager's own view of the grace,
    /// so the wakeup lands exactly when the earliest hot offscreen card
    /// exhausts it.
    ///
    /// The pending deadline is kept as a ceiling rather than discarded: a card
    /// the workspace has already moved offscreen is not counted until a
    /// reconcile records its exposure, and dropping that wakeup would leave the
    /// card hot until some unrelated event happened to arm another sweep.
    pub(super) fn reschedule_offscreen_lifecycle_sweep(&mut self) -> Task<Message> {
        let now = Instant::now();
        let derived = self
            .lifecycle
            .next_offscreen_sweep_delay(now)
            .and_then(|delay| now.checked_add(delay));
        let Some(derived) = derived else {
            return Task::none();
        };
        if sweep_needs_rearming(self.lifecycle_sweep.deadline, derived) {
            self.arm_lifecycle_sweep(derived)
        } else {
            Task::none()
        }
    }

    pub(super) fn synchronize_terminal_theme(&mut self) {
        self.apply_terminal_theme(self.effective_terminal_theme());
    }

    pub(super) fn apply_terminal_theme(&mut self, theme: crate::terminal::TerminalTheme) {
        let minimum_contrast = self.settings.terminal_minimum_contrast;
        // One report however many terminals refused it, naming the pane
        // when only one did. This pass's outcome replaces every earlier
        // report: a pane it reached is fine, and the panes it didn't are
        // named again, or summed up, below.
        let mut tried = Vec::new();
        let mut refused = Vec::new();
        let mut first_error = None;
        for (card, runtime) in &self.cards {
            if let CardRuntime::Terminal(surface) = runtime {
                tried.push(*card);
                if let Err(error) = surface.set_theme(theme, minimum_contrast) {
                    refused.push(*card);
                    first_error.get_or_insert(error);
                }
            }
        }
        for card in tried {
            self.resolve_notice(NoticeKey::Terminal(card, TerminalTopic::Theme));
        }
        self.resolve_notice(NoticeKey::TerminalThemes);
        if let Some(error) = first_error {
            let pane = match refused.as_slice() {
                [card] => Some((*card, self.terminal_notice_pane(*card))),
                _ => {
                    self.settings_persistence.refused_terminal_themes =
                        refused.iter().copied().collect();
                    None
                }
            };
            self.status = Some(terminal_theme_failure(
                Raised::Background,
                pane.as_ref().map(|(card, pane)| (*card, pane.as_str())),
                error,
            ));
        }
    }

    pub(super) fn effective_terminal_theme(&self) -> crate::terminal::TerminalTheme {
        self.settings.effective_terminal_theme(|| {
            let theme =
                crate::theme::resolve_theme(self.settings.app_theme, self.core.system_theme());
            terminal_pane_colors(theme.cosmic())
        })
    }

    pub(super) fn synchronize_appearance(&mut self, previous_scale: f32) -> Task<Message> {
        self.synchronize_terminal_theme();
        // COSMIC applies its scale action asynchronously. Use the previous
        // persisted preference, not Core's possibly not-yet-updated value.
        self.window_geometry
            .apply_ui_scale_change(previous_scale, self.settings.ui_scale);
        #[cfg(target_os = "linux")]
        for runtime in self.cards.values() {
            if let CardRuntime::Browser(browser) = runtime {
                let _ = browser.handle.set_scale_factor(effective_surface_scale(
                    self.window_geometry.scale_factor,
                    self.settings.ui_scale,
                ));
            }
        }
        let system_theme = self.core.system_theme().clone();
        crate::theme::apply_window_appearance(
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
        Task::batch(self.cards.iter_mut().filter_map(|(&card, runtime)| {
            match runtime {
                CardRuntime::Repository(runtime) => {
                    Some(repository_task(runtime.retone_document(card, theme)))
                }
                #[cfg(target_os = "linux")]
                CardRuntime::Browser(browser) => browser
                    .document
                    .as_mut()
                    .map(|document| document.retone(card, theme)),
                _ => None,
            }
        }))
    }

    /// Renders the open document pages again for the theme now in force.
    ///
    /// The theme is read from the global here, which is the one case where
    /// that is the right source: the shell's change has already been applied
    /// to it by the time anything asks this, and the notice that it changed
    /// carried no theme this application is allowed to keep.
    ///
    /// Terminals that follow the app theme are drawn on the pane's surface,
    /// which the shell can change without going from light to dark, so they
    /// take the theme now in force too.
    pub(super) fn flush_document_tone(&mut self) -> Task<Message> {
        let Some(theme) = self.document_tone.take_stale_theme() else {
            return Task::none();
        };
        if self.settings.terminal_theme == crate::terminal::TerminalTheme::Auto {
            self.synchronize_terminal_theme();
        }
        self.retone_documents(&theme)
    }

    pub(super) fn document_tone_subscription(&self) -> Subscription<Message> {
        crate::theme::watch_system_theme_mode(&self.core, || Message::DocumentToneStale)
    }

    pub(super) fn refresh_settings_feedback(&mut self) {
        let on_device = self
            .settings_ui
            .device_daemon_settings
            .as_ref()
            .is_some_and(|state| state.asking.changing());
        self.settings_ui
            .refresh_feedback(on_device || self.settings_persistence.has_in_flight_save());
    }

    pub(super) fn queue_setting_input(
        &mut self,
        field: SettingsField,
        value: String,
    ) -> Task<Message> {
        match &mut self.settings_ui.device_daemon_settings {
            Some(state) if SettingsField::OF_THE_DAEMON.contains(&field) => {
                state.draft.set(field, value.clone());
            }
            _ => self.settings_ui.draft.set(field, value.clone()),
        }
        self.settings_ui.generation = self.settings_ui.generation.wrapping_add(1);
        let generation = self.settings_ui.generation;
        self.settings_ui.pending.insert(field, (generation, value));
        self.refresh_settings_feedback();
        cosmic::task::future(async move {
            tokio::time::sleep(Duration::from_millis(600)).await;
            Message::SettingsAutosave { field, generation }
        })
    }

    pub(super) fn autosave_setting(
        &mut self,
        field: SettingsField,
        generation: u64,
    ) -> Task<Message> {
        if !self
            .settings_ui
            .pending
            .get(&field)
            .is_some_and(|pending| pending.0 == generation)
        {
            return Task::none();
        }
        let (_, value) = self
            .settings_ui
            .pending
            .remove(&field)
            .expect("matched pending draft");
        self.apply_setting_input(field, value)
    }

    pub(super) fn settings_blur_pending(&self) -> bool {
        self.settings_ui.pane_focused
            && !self.settings_card_focused()
            && !self.settings_ui.pending.is_empty()
    }

    /// Commits the pane's drafts when focus leaves it, so an edit is never
    /// left pending behind a pane the user has moved on from. A change
    /// reported as saved is old news on leaving the pane or coming back.
    pub(super) fn flush_settings_on_blur(&mut self) -> Task<Message> {
        let focused = self.settings_card_focused();
        let was_focused = std::mem::replace(&mut self.settings_ui.pane_focused, focused);
        if was_focused != focused {
            self.settings_ui.dismiss_saved();
        }
        let blurred = was_focused && !focused;
        if blurred {
            // The keys are for the pane that has the keyboard now.
            self.palette.stop_listening();
            self.settings_ui.close_popups();
            self.flush_settings_drafts()
        } else {
            Task::none()
        }
    }

    pub(super) fn flush_settings_drafts(&mut self) -> Task<Message> {
        let mut pending: Vec<_> = self.settings_ui.pending.drain().collect();
        pending.sort_by_key(|(_, (generation, _))| *generation);
        Task::batch(
            pending
                .into_iter()
                .map(|(field, (_, value))| self.apply_setting_input(field, value))
                .collect::<Vec<_>>(),
        )
    }

    /// Folds drafts still waiting out their debounce into the settings the
    /// window is about to save on its way out, without the live effects -
    /// lifecycle sweeps, theme changes, editor auto-saves - that applying
    /// them normally triggers, since nothing is left to show them.
    pub(super) fn fold_settings_drafts(&mut self) {
        let mut pending: Vec<_> = self.settings_ui.pending.drain().collect();
        pending.sort_by_key(|(_, (generation, _))| *generation);
        for (field, (_, value)) in pending {
            if self.held_by_device(field) {
                continue;
            }
            if let SettingsDecision::Persist(settings) =
                settings_update(&self.settings, field, &value)
            {
                self.settings = settings;
            }
        }
    }

    /// Retry refused shortcut drafts against the newly saved table. A different
    /// row may have released the chord they were waiting for.
    pub(super) fn retry_shortcut_drafts(&mut self) {
        loop {
            let mut progressed = false;
            let fields: Vec<_> = SettingsField::SHORTCUTS
                .into_iter()
                .filter(|field| self.settings_ui.invalid.contains_key(field))
                .collect();
            for field in fields {
                let action = field.shortcut_action().expect("shortcut field");
                let value = self
                    .settings_ui
                    .draft
                    .shortcut_value(action)
                    .expect("registered shortcut")
                    .to_owned();
                match settings_update(&self.settings, field, &value) {
                    SettingsDecision::Persist(settings) => {
                        self.settings = settings;
                        self.settings_ui.invalid.remove(&field);
                        progressed = true;
                    }
                    SettingsDecision::Unchanged => {
                        self.settings_ui.invalid.remove(&field);
                        progressed = true;
                    }
                    SettingsDecision::Invalid(reason) => {
                        self.settings_ui.invalid.insert(field, reason);
                    }
                }
            }
            if !progressed {
                break;
            }
        }
    }

    /// Shows the chords of each shortcut row whose binding changed from
    /// `previous` without being typed there, as turning an experiment on or
    /// off gives its shortcut its default or takes a clashing chord from it.
    /// A row `typed` names, or whose draft is waiting to apply or for a
    /// chord, keeps what was typed.
    pub(super) fn adopt_changed_shortcuts(
        &mut self,
        previous: &AppSettings,
        typed: impl Fn(SettingsField) -> bool,
    ) {
        let (before, after) = (
            previous.keyboard_shortcuts.as_listed(),
            self.settings.keyboard_shortcuts.as_listed(),
        );
        let (before, after) = (before.actions(), after.actions());
        for (index, field) in SettingsField::SHORTCUTS.into_iter().enumerate() {
            if before[index] != after[index]
                && !typed(field)
                && !self.settings_ui.invalid.contains_key(&field)
                && !self.settings_ui.pending.contains_key(&field)
            {
                self.settings_ui
                    .draft
                    .set(field, cagents::settings::format_chords(after[index]));
            }
        }
    }

    /// Commits refused shortcut drafts the settings now allow, then shows
    /// what the edit to `edited` and those commits changed in other rows, as
    /// turning the sidebar's worktrees on also changes how they show.
    pub(super) fn settle_drafts(&mut self, previous: &AppSettings, edited: SettingsField) {
        let waiting: HashSet<SettingsField> = self.settings_ui.invalid.keys().copied().collect();
        self.retry_shortcut_drafts();
        self.adopt_changed_shortcuts(previous, |field| {
            field == edited || waiting.contains(&field)
        });
        self.settings_ui.draft.set(
            SettingsField::SidebarWorktrees,
            self.settings.sidebar_worktrees.key().into(),
        );
    }

    pub(super) fn apply_setting_input(
        &mut self,
        field: SettingsField,
        value: String,
    ) -> Task<Message> {
        if field == SettingsField::TrustProjectsInChats
            && let Some(change) = self.trust_projects_on_device(value == "true")
        {
            return change;
        }
        if matches!(
            field,
            SettingsField::DeleteFinishedWorktrees
                | SettingsField::DeleteFinishedWorktreesAfterHours
        ) && let Some(change) = self.worktree_cleanup_on_device(field, &value)
        {
            return change;
        }
        if let Some(change) = self.change_daemon_setting_on_device(field, &value) {
            return change;
        }
        self.settings_ui.pending.remove(&field);
        self.settings_ui.draft.set(field, value.clone());
        // An engine replaces the address being written.
        if field == SettingsField::BrowserSearchEngine
            && !self
                .settings_ui
                .draft
                .offers(SettingsField::BrowserSearchUrl)
        {
            self.settings_ui
                .pending
                .remove(&SettingsField::BrowserSearchUrl);
            self.settings_ui
                .invalid
                .remove(&SettingsField::BrowserSearchUrl);
        }
        match settings_update(&self.settings, field, &value) {
            SettingsDecision::Invalid(message) => {
                self.settings_ui.invalid.insert(field, message);
                self.refresh_settings_feedback();
                Task::none()
            }
            SettingsDecision::Unchanged => {
                self.settings_ui.invalid.remove(&field);
                let previous = self.settings.clone();
                self.settle_drafts(&previous, field);
                let changed = previous != self.settings;
                let save = if changed || self.settings_ui.save_error.is_some() {
                    self.save_settings_task(false)
                } else {
                    Task::none()
                };
                self.refresh_settings_feedback();
                let effect = if changed {
                    self.synchronize_settings(&previous)
                } else {
                    Task::none()
                };
                Task::batch([save, effect])
            }
            SettingsDecision::Persist(settings) => {
                let previous = std::mem::replace(&mut self.settings, settings);
                self.settings_ui.invalid.remove(&field);
                self.settle_drafts(&previous, field);
                let mut save = self.save_settings_task(false);
                if field == SettingsField::EarlyUpdates {
                    // The background service reads the choice from the file.
                    save = save.chain(Task::done(cosmic::Action::App(Message::UpdateUi(
                        update_ui::Action::NightliesChosen,
                    ))));
                }
                self.refresh_settings_feedback();
                let effect = self.synchronize_settings(&previous);
                Task::batch([save, effect])
            }
        }
    }

    /// Reports what a read of the settings file found wrong, once, and
    /// withdraws the report when a later read finds it mended.
    pub(super) fn settings_file_checked(
        &mut self,
        generation: u64,
        problem: Option<settings::FileProblem>,
    ) {
        if !self.settings_persistence.is_settled_at(generation) {
            return;
        }
        let refused = |problem: &Option<settings::FileProblem>| {
            problem
                .as_ref()
                .is_some_and(settings::FileProblem::refuses_file)
        };
        let was_refused =
            self.settings_write_blocked || refused(&self.settings_persistence.file_problem);
        if was_refused && !refused(&problem) {
            // Nothing could be saved while the file could not be read.
            self.settings_persistence.file_mended = true;
            self.settings_write_blocked = false;
            self.settings_ui.save_error = None;
            self.refresh_settings_feedback();
            self.resolve_notice(NoticeKey::SettingsFile);
        }
        if problem == self.settings_persistence.file_problem {
            return;
        }
        self.resolve_notice(NoticeKey::SettingsFile);
        if let Some(problem) = &problem {
            self.status = Some(settings_file_notice(
                problem,
                "this window keeps the settings it has",
            ));
        }
        self.settings_persistence.file_problem = problem;
    }

    /// Brings the window in step with the settings file as another window, or
    /// the person's editor, left it. What this window changed and has not
    /// saved stays, by the same rule a save merges by.
    pub(super) fn adopt_settings_file(
        &mut self,
        generation: u64,
        file: &AppSettings,
    ) -> Task<Message> {
        // A local edit owns the settings until its save is acknowledged. A
        // read queued by an earlier subscription can arrive after that
        // acknowledgment; only the current save generation may apply.
        if !self.settings_persistence.is_settled_at(generation) {
            return Task::none();
        }
        let lane = Arc::clone(&self.settings_persistence.save_lane);
        // Never wait for a disk save on the event loop. The end of the save
        // restarts this observation.
        let Ok(mut lane) = lane.try_lock() else {
            return Task::none();
        };
        let mended = std::mem::take(&mut self.settings_persistence.file_mended);
        if *file == self.settings && *file == *self.settings_persistence.base {
            return Task::none();
        }
        let unused = self
            .settings_persistence
            .file_problem
            .as_ref()
            .and_then(|problem| problem.unused.clone())
            .unwrap_or_default();
        let (adopted, base) = match settings::adopt_file(
            file,
            &self.settings_persistence.base,
            &self.settings,
            &unused,
        ) {
            Ok(adopted) => adopted,
            Err(error) => {
                tracing::warn!(%error, "settings.toml does not fit this window's unsaved changes");
                return Task::none();
            }
        };
        let base = Arc::new(base);
        if let Some(saved) = lane.as_mut() {
            saved.settings = Arc::clone(&base);
        }
        drop(lane);
        self.settings_persistence.base = base;

        let mut tasks = Vec::new();
        if adopted != self.settings {
            let new_chats = self.new_chat_defaults();
            let previous = std::mem::replace(&mut self.settings, adopted);
            self.refresh_settings_draft();
            tasks.push(self.synchronize_settings(&previous));
            if previous.notify_merged_worktrees != self.settings.notify_merged_worktrees {
                // The file already says so; no save of this window's will.
                self.settings_persistence.merged_worktree_reload_generation = None;
                self.notification_ui
                    .preferences(self.settings.notifications);
            }
            tasks.push(self.new_chat_defaults_changed(&new_chats));
        }
        if mended && self.settings != *self.settings_persistence.base {
            tasks.push(self.save_settings_task(false));
            self.refresh_settings_feedback();
        }
        tasks.push(self.settle_project_trust(None));
        Task::batch(tasks)
    }

    /// Shows the settings now in force in the Settings pane, except in a
    /// field whose text is still being typed or was refused.
    pub(super) fn refresh_settings_draft(&mut self) {
        let mut draft = SettingsDraft::from_settings(&self.settings);
        for field in self
            .settings_ui
            .pending
            .keys()
            .chain(self.settings_ui.invalid.keys())
        {
            draft.keep_typed(*field, &self.settings_ui.draft);
        }
        draft.keep_writing_search_address(&self.settings_ui.draft);
        self.settings_ui.draft = draft;
    }

    /// Opens the settings file where the person edits files, making it first
    /// from the settings in force when there is none.
    pub(super) fn open_settings_file(&mut self) -> Task<Message> {
        let Some(path) = self.settings_path.clone() else {
            self.status = Some(TransientNotice::error(
                Raised::Asked,
                "Couldn’t find where to keep your settings, so there is no settings.toml to open.",
            ));
            return Task::none();
        };
        let settings = self.settings.clone();
        cosmic::task::future(async move {
            let ready = tokio::task::spawn_blocking(move || {
                settings::save_if_missing(&path, &settings).map(|()| path)
            })
            .await
            .map_err(|error| error.to_string())
            .and_then(|made| made.map_err(|error| error.to_string()));
            Message::SettingsFileReady(ready)
        })
    }

    pub(super) fn settings_file_ready(&mut self, ready: Result<PathBuf, String>) -> Task<Message> {
        match ready {
            // A pane of a device window reads the device's files.
            Ok(path) if crate::device::is_remote() => self.open_file_in_system(path),
            Ok(path) => self.open_file_in_pane(None, path, None),
            Err(error) => {
                self.status = Some(TransientNotice::failure(
                    Raised::Asked,
                    "Couldn’t make settings.toml.",
                    error,
                ));
                Task::none()
            }
        }
    }

    /// Applies every live effect of the settings changing from `previous` to
    /// the ones now in force.
    ///
    /// Effects are derived from what changed rather than from which control
    /// changed it, so a single edit and a wholesale reset reach the same
    /// state: a reset that skipped one leaves the pane showing a value the
    /// rest of the application - or the daemon - is not using.
    pub(super) fn synchronize_settings(&mut self, previous: &AppSettings) -> Task<Message> {
        self.synchronize_lifecycle_budget();
        for runtime in self.cards.values_mut() {
            if let CardRuntime::Chat(runtime) = runtime {
                runtime.set_tool_groups_expanded(self.settings.chat_expand_tool_groups);
            }
        }
        let mut tasks = Vec::new();
        if previous.inspector_open_by_default != self.settings.inspector_open_by_default {
            // Panes whose inspector the user never opened or closed follow
            // the default; the rest keep what was chosen for them.
            self.set_inspectors_open_by_default(self.settings.inspector_open_by_default);
            self.sync_pane_inspectors();
            tasks.push(self.rebind_source_control());
        }
        if previous.interface_font_family != self.settings.interface_font_family
            || previous.interface_font_size != self.settings.interface_font_size
            || previous.chat_font_family != self.settings.chat_font_family
            || previous.chat_font_size != self.settings.chat_font_size
        {
            design::set_typography(design::TypographyConfig::from_settings(&self.settings));
            // Each tab's title was measured in the font before.
            self.card_chrome.clear();
            self.measure_update_chips_again();
        }
        if previous.editor_font_family() != self.settings.editor_font_family()
            || previous.editor_font_size() != self.settings.editor_font_size()
        {
            let font = cagents_ui_terminal::monospace_font(self.settings.editor_font_family());
            let size = self.settings.editor_font_size();
            for (&card, runtime) in self.cards.iter_mut() {
                let runtime = match runtime {
                    CardRuntime::Repository(runtime) => runtime,
                    CardRuntime::PullRequests(pane) => &mut pane.runtime,
                    _ => continue,
                };
                runtime.set_editor_font(font, size);
                tasks.push(repository_task(runtime.refresh_diff_presentation(card)));
            }
        }
        if previous.editor_find_options != self.settings.editor_find_options
            || previous.editor_replace_preserve_case != self.settings.editor_replace_preserve_case
        {
            for (card, runtime) in &mut self.cards {
                let task = match runtime {
                    CardRuntime::Repository(runtime) => runtime.update_find_preferences(
                        *card,
                        self.settings.editor_find_options,
                        self.settings.editor_replace_preserve_case,
                    ),
                    CardRuntime::PullRequests(pane) => pane.runtime.update_find_preferences(
                        *card,
                        self.settings.editor_find_options,
                        self.settings.editor_replace_preserve_case,
                    ),
                    _ => iced::Task::none(),
                };
                tasks.push(repository_task(task));
            }
        }
        if previous.keyboard_shortcuts != self.settings.keyboard_shortcuts {
            self.card_chrome.clear();
        }
        if previous.worktree_sort != self.settings.worktree_sort {
            self.sidebar_state
                .set_worktree_sort(self.settings.worktree_sort);
        }
        self.sync_sidebar_checkouts();
        self.sidebar_state
            .set_show_worktree_changes_icons(self.settings.show_worktree_changes_icons);
        if previous.app_theme != self.settings.app_theme
            || previous.ui_scale != self.settings.ui_scale
        {
            // Also re-applies the terminal theme.
            tasks.push(self.synchronize_appearance(previous.ui_scale));
        } else if previous.terminal_theme != self.settings.terminal_theme
            || previous.terminal_minimum_contrast != self.settings.terminal_minimum_contrast
        {
            self.synchronize_terminal_theme();
        }
        // A named app theme colours code under Match app, so changing the app
        // theme can change the palette too.
        let (wrap, syntax_theme) = (self.settings.editor_wrap(), self.settings.syntax_theme());
        if previous.editor_wrap() != wrap || previous.syntax_theme() != syntax_theme {
            for (&card, runtime) in self.cards.iter_mut() {
                let runtime = match runtime {
                    CardRuntime::Repository(runtime) => runtime,
                    CardRuntime::PullRequests(pane) => {
                        pane.review.set_syntax_theme(syntax_theme);
                        if let Some(branch) = &mut pane.branch {
                            let effects = branch.set_theme(syntax_theme);
                            tasks.push(candidates_pane::read_branch(branch.visit(), effects));
                        }
                        &mut pane.runtime
                    }
                    CardRuntime::Chat(runtime) => {
                        tasks.push(runtime.change_syntax_theme(syntax_theme));
                        continue;
                    }
                    _ => continue,
                };
                tasks.push(repository_task(runtime.set_wrap(wrap)));
                runtime.set_syntax_theme(syntax_theme);
                // A comparison recoloured in the new palette is requested
                // again rather than left empty until the next refresh.
                tasks.push(repository_task(runtime.refresh_diff_presentation(card)));
            }
            tasks.push(self.chat_ui.set_parked_syntax_theme(syntax_theme));
            self.automation_ui.set_syntax_theme(syntax_theme);
            self.project_page.set_syntax_theme(syntax_theme);
        }
        if previous.diff_hide_unchanged != self.settings.diff_hide_unchanged {
            for runtime in self.cards.values_mut() {
                let runtime = match runtime {
                    CardRuntime::Repository(runtime) => runtime,
                    CardRuntime::PullRequests(pane) => &mut pane.runtime,
                    _ => continue,
                };
                tasks.push(repository_task(
                    runtime.set_diff_hide_unchanged(self.settings.diff_hide_unchanged),
                ));
            }
        }
        if previous.diff_ignore_whitespace != self.settings.diff_ignore_whitespace {
            tasks.extend(self.update_diff_ignore_whitespace());
        }
        if previous.expand_description_sections != self.settings.expand_description_sections {
            self.synchronize_descriptions();
        }
        if previous.editor_auto_close != self.settings.editor_auto_close {
            for runtime in self.cards.values_mut() {
                if let CardRuntime::Repository(runtime) = runtime {
                    runtime.set_auto_close(self.settings.editor_auto_close);
                }
            }
        }
        if previous.editor_auto_save != self.settings.editor_auto_save {
            let auto_save = self.settings.editor_auto_save;
            tasks.extend(self.cards.iter_mut().filter_map(|(&card, runtime)| {
                let CardRuntime::Repository(runtime) = runtime else {
                    return None;
                };
                runtime.set_auto_save(auto_save);
                Some(repository_task(runtime.auto_save_task(card)))
            }));
        }
        if previous.show_status_bar != self.settings.show_status_bar {
            self.account_ui.set_turned_off(&self.settings);
            self.chrome_ui.close_popup(chrome_ui::Popup::Device);
            self.chrome_ui.close_popup(chrome_ui::Popup::Phone);
            tasks.push(self.accounts_surface_changed());
            tasks.push(self.sync_device_load_watch());
        } else if self.account_ui.set_turned_off(&self.settings) {
            // A provider turned back on is read again at once, rather than
            // showing what it last reported until the next check.
            tasks.push(self.accounts_surface_changed());
        }
        if previous.notifications != self.settings.notifications {
            self.notification_ui
                .preferences(self.settings.notifications);
        }
        if previous.notify_merged_worktrees != self.settings.notify_merged_worktrees {
            self.settings_persistence.merged_worktree_reload_generation =
                Some(self.settings_persistence.save_generation);
        }
        if previous.hibernation_delay_ms != self.settings.hibernation_delay_ms {
            // Reconciled here rather than through a queued `LifecycleSweep`,
            // so the manager's exposure is current before the new grace is
            // re-derived from it.
            tasks.push(self.lifecycle_sweep());
            tasks.push(self.reschedule_offscreen_lifecycle_sweep());
        } else if previous.max_hot_cards != self.settings.max_hot_cards {
            tasks.push(cosmic::task::message(Message::LifecycleSweep));
        }
        // A no-op unless the configured list changed; a reset restores the
        // built-in list, a different set of processes whenever the user had
        // configured their own.
        tasks.push(self.synchronize_language_servers());
        Task::batch(tasks)
    }

    /// Rebuilds the language-server manager when the configured list no longer
    /// describes the processes it is running.
    ///
    /// A manager's server set is fixed at construction and its shutdown is
    /// one-way, so a changed list is a new manager. Every open buffer is
    /// re-announced to the replacement: leaving them would show the user files
    /// that look checked and are not.
    pub(super) fn synchronize_language_servers(&mut self) -> Task<Message> {
        if self.lsp_ui.manager.matches_settings(&self.settings) {
            return Task::none();
        }
        // `shutdown` alone moves the sessions into the outgoing manager's own
        // retiring list and kills nothing, and dropping that manager drops
        // them unreaped - after which no exit path can reach them, because
        // every exit path addresses the manager that replaced it.
        // `replace_from_settings` spawns the reap via `begin_shutdown` and
        // gates new launches behind it so admission caps never overlap.
        self.lsp_ui.replace_from_settings(&self.settings);
        let cards: Vec<CardId> = self.cards.keys().copied().collect();
        let mut tasks = Vec::with_capacity(cards.len());
        for card in cards {
            if let Some(CardRuntime::Repository(runtime)) = self.cards.get_mut(&card) {
                runtime.set_lsp_document(None);
                runtime.resync_lsp();
            }
            tasks.push(self.drain_lsp_intents(card));
        }
        Task::batch(tasks)
    }

    pub(super) fn close_settings_reset(&mut self) -> Task<Message> {
        if !std::mem::take(&mut self.settings_ui.reset_confirm) {
            return Task::none();
        }
        if let Some(restore) = self.settings_ui.reset_keyboard_nav.take() {
            self.core.set_keyboard_nav(restore);
        }
        if self.settings_card_focused() && !self.modal_is_open() {
            return iced::widget::operation::focus(widget::Id::new("settings.reset"))
                .map(cosmic::Action::App);
        }
        self.focus_after_dialog()
    }

    /// Takes over Tab again from a popup that closed under the reset
    /// confirmation and recorded its suppressed traversal: `restore` is the
    /// reader's choice.
    pub(super) fn adopt_settings_reset_keyboard_nav(&mut self, restore: bool) -> bool {
        if !self.settings_ui.reset_confirm {
            return false;
        }
        self.settings_ui.reset_keyboard_nav = Some(restore);
        self.core.set_keyboard_nav(false);
        true
    }

    /// Resets every setting once the file they are in has a copy beside it.
    /// Without the copy nothing is reset.
    pub(super) fn reset_settings(&mut self) -> Task<Message> {
        let Some(path) = self.settings_path.clone() else {
            return self.reset_settings_keeping(None);
        };
        cosmic::task::future(async move {
            let kept = tokio::task::spawn_blocking(move || settings::keep_copy(path))
                .await
                .map_err(|error| error.to_string())
                .and_then(|kept| kept.map_err(|error| error.to_string()));
            Message::SettingsCopyKept(kept)
        })
    }

    pub(super) fn settings_copy_kept(
        &mut self,
        kept: Result<Option<PathBuf>, String>,
    ) -> Task<Message> {
        match kept {
            Ok(kept) => self.reset_settings_keeping(kept),
            Err(error) => {
                self.status = Some(
                    TransientNotice::failure(
                        Raised::Asked,
                        "Couldn’t keep a copy of settings.toml, so your settings were not reset.",
                        error,
                    )
                    .with_key(NoticeKey::SettingsReset),
                );
                Task::none()
            }
        }
    }

    /// Says a saved reset is done, and where the settings it replaced are.
    fn report_settings_reset(&mut self, kept: Option<&Path>) {
        let notice = match kept {
            Some(copy) => {
                let name = copy
                    .file_name()
                    .unwrap_or(copy.as_os_str())
                    .to_string_lossy();
                TransientNotice::success(
                    Raised::Asked,
                    format!(
                        "Settings reset. Your previous ones are in {name}, beside settings.toml."
                    ),
                )
                .with_details(copy.display().to_string())
                // The name is the way back, so it waits to be read.
                .until_dismissed()
            }
            None => TransientNotice::success(Raised::Asked, "Settings reset."),
        };
        self.status = Some(notice.with_key(NoticeKey::SettingsReset));
    }

    /// The settings in force before the pending reset, with what the person
    /// has changed since.
    fn settings_without_reset(&self) -> Option<AppSettings> {
        let (before, _) = self.settings_persistence.before_reset.as_ref()?;
        settings::apply_changes(&AppSettings::default(), &self.settings, before)
            .inspect_err(|error| tracing::warn!(%error, "changes made after a reset were dropped"))
            .ok()
            .or_else(|| Some((**before).clone()))
    }

    /// Puts the settings in force before a reset back when the file could not
    /// be replaced, so the window doesn't show defaults that nobody has.
    /// `None` while a save may still make the reset, or when none failed.
    pub(super) fn undo_failed_reset(&mut self) -> Option<Task<Message>> {
        if !self.settings_persistence.reset_failed() {
            return None;
        }
        let settings = self.settings_without_reset();
        self.settings_persistence.reset_generation = None;
        self.settings_persistence.kept_copy = None;
        let (_, write_blocked) = self.settings_persistence.before_reset.take()?;
        self.settings_write_blocked = write_blocked;
        let new_chats = self.new_chat_defaults();
        let previous = std::mem::replace(&mut self.settings, settings?);
        self.refresh_settings_draft();
        let effects = self.synchronize_settings(&previous);
        let chats = self.new_chat_defaults_changed(&new_chats);
        Some(Task::batch([effects, chats]))
    }

    pub(super) fn reset_settings_keeping(&mut self, kept: Option<PathBuf>) -> Task<Message> {
        self.settings_persistence.kept_copy = kept;
        let new_chats = self.new_chat_defaults();
        let previous = std::mem::take(&mut self.settings);
        // What this computer's background service goes by isn't shown in a
        // device's window, so nothing there may change it.
        if self.settings_ui.device_trust.is_some() {
            self.settings.trust_projects_in_chats = previous.trust_projects_in_chats;
            self.settings
                .project_trust
                .clone_from(&previous.project_trust);
            self.settings.delete_finished_worktrees = previous.delete_finished_worktrees;
            self.settings.delete_finished_worktrees_after_hours =
                previous.delete_finished_worktrees_after_hours;
            self.settings.keep_daemon_settings(&previous);
        }
        // A second reset asked for while the first is still being saved goes
        // back to what was there before either.
        self.settings_persistence
            .before_reset
            .get_or_insert_with(|| (Box::new(previous.clone()), self.settings_write_blocked));
        self.settings_ui.draft = SettingsDraft::from_settings(&self.settings);
        self.settings_ui.pending.clear();
        self.settings_ui.invalid.clear();
        self.redraft_device_daemon_settings();
        self.settings_ui.close_popups();
        self.settings_write_blocked = false;
        let save = self.save_settings_task(true);
        self.refresh_settings_feedback();
        let effects = self.synchronize_settings(&previous);
        let chats = self.new_chat_defaults_changed(&new_chats);
        Task::batch([save, effects, chats])
    }
}

/// What the person is told of a settings file cagents could not fully use.
/// `kept` is what stands in for the values it could not.
pub(super) fn settings_file_notice(problem: &settings::FileProblem, kept: &str) -> TransientNotice {
    let message = if problem.refuses_file() {
        format!("settings.toml can’t be read, so {kept}.")
    } else {
        format!("Some of settings.toml can’t be used, so {kept} for that.")
    };
    TransientNotice::warning(Raised::Background, message)
        .with_details(problem.details.clone())
        .with_key(NoticeKey::SettingsFile)
}

/// A terminal theme that didn't reach one pane, named with its card, or some
/// terminals when it is `None`. The terminal keeps the colors it had. A
/// single pane's report is filed under it, so the theme reaching it later, or
/// the pane closing, withdraws it; the summary of several is filed under
/// [`NoticeKey::TerminalThemes`], which the next theme applied replaces and
/// which withdraws once each refusing terminal starts or closes.
pub(super) fn terminal_theme_failure(
    raised: Raised,
    pane: Option<(CardId, &str)>,
    cause: impl std::fmt::Display,
) -> TransientNotice {
    let (subject, outcome) = match pane {
        Some((_, pane)) => (pane, "it keeps its previous colors"),
        None => ("some terminals", "they keep their previous colors"),
    };
    let notice = TransientNotice::failure(
        raised,
        format!("Couldn't apply the terminal theme to {subject}, so {outcome}."),
        cause,
    );
    notice.with_key(match pane {
        Some((card, _)) => NoticeKey::Terminal(card, TerminalTopic::Theme),
        None => NoticeKey::TerminalThemes,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The typography is the whole process's, and other tests measure text in
    /// it, so this comes back to the default from another size.
    #[test]
    fn a_font_change_measures_the_tabs_titles_again() {
        let mut app = crate::app::tests::context_inspector_test_app(true);
        drop(app.sync_chrome());
        let card = app.workspace.focused().unwrap();
        let measured = app.card_chrome[&card].title_width;
        assert!(measured > 0.0);

        app.card_chrome.get_mut(&card).unwrap().title_width = 1.0;
        drop(app.sync_chrome());
        assert_eq!(app.card_chrome[&card].title_width, 1.0);

        let previous = AppSettings {
            interface_font_size: *settings::INTERFACE_FONT_SIZE_RANGE.end(),
            ..app.settings.clone()
        };
        drop(app.synchronize_settings(&previous));
        drop(app.sync_chrome());
        assert_eq!(app.card_chrome[&card].title_width, measured);
    }

    /// A theme that didn't reach a terminal names it when it is one, keeps
    /// the client's error beneath, and is filed under that pane.
    #[test]
    fn a_refused_terminal_theme_names_the_pane_and_how_to_retry() {
        let card = CardId::new();
        let notice = terminal_theme_failure(
            Raised::Background,
            Some((card, "“Terminal 2”")),
            "terminal worker has closed",
        );
        assert_eq!(
            notice.message,
            "Couldn't apply the terminal theme to “Terminal 2”, so it keeps its previous colors."
        );
        assert_eq!(
            notice.key,
            Some(NoticeKey::Terminal(card, TerminalTopic::Theme))
        );
        assert_eq!(
            notice.details.as_deref(),
            Some("terminal worker has closed")
        );
        let several = terminal_theme_failure(Raised::Background, None, "x");
        assert!(
            several
                .message
                .contains("some terminals, so they keep their previous colors")
        );
        assert_eq!(several.key, Some(NoticeKey::TerminalThemes));
    }

    #[test]
    fn settings_persistence_state_tracks_monotonic_generations_and_reset_cleanup() {
        let defaults = AppSettings::default();
        let mut state = State::new(&defaults);
        assert!(state.is_settled_at(0));
        assert!(!state.has_in_flight_save());

        state.mark_reset_pending();
        assert_eq!(state.reset_generation, Some(1));
        let gen1 = state.advance_save_generation();
        assert_eq!(gen1, 1);
        assert!(state.has_in_flight_save());
        assert!(!state.is_settled_at(0));

        let gen2 = state.advance_save_generation();
        assert_eq!(gen2, 2);

        let path = PathBuf::from("/tmp/settings.toml");
        assert_eq!(
            state.acknowledge_save(SettingsSaved {
                generation: 2,
                path: path.clone(),
                settings: Arc::new(defaults.clone()),
                reset: None,
            }),
            Some(path.clone())
        );
        assert!(state.is_settled_at(2));
        assert_eq!(state.reset_generation, None);

        // Stale ack for generation 1 is ignored.
        assert_eq!(
            state.acknowledge_save(SettingsSaved {
                generation: 1,
                path: PathBuf::from("/tmp/stale.toml"),
                settings: Arc::new(defaults),
                reset: None,
            }),
            None
        );
        assert_eq!(state.ack_generation, 2);

        assert!(state.mark_window_view_save_pending());
        assert!(!state.mark_window_view_save_pending());
        assert!(state.take_window_view_save_pending());
        assert!(!state.take_window_view_save_pending());
    }

    fn attach_test_terminal(app: &mut Cagents, dir: &std::path::Path, stopped: bool) -> CardId {
        let state = super::super::tests::terminal_card_state();
        let card = state.id;
        let terminal_id = match &state.kind {
            CardKind::Terminal(session) => session.id,
            _ => unreachable!(),
        };
        std::sync::Arc::make_mut(&mut app.durable).cards.push(state);
        let handle = HostedTerminalHandle::connect_at(
            dir.join(format!("{terminal_id}.sock")),
            terminal_id,
            None,
            |_| {},
        )
        .expect("terminal client starts before the socket accepts");
        let surface = TerminalSurface::from(handle);
        if stopped {
            surface.stop_for_test();
        }
        app.cards.insert(card, CardRuntime::Terminal(surface));
        card
    }

    #[test]
    fn terminal_theme_summary_withdraws_once_every_refusing_terminal_starts_or_closes() {
        let mut app = super::super::tests::context_inspector_test_app(false);
        let dir = tempfile::tempdir().unwrap();
        let card_a = attach_test_terminal(&mut app, dir.path(), true);
        let card_b = attach_test_terminal(&mut app, dir.path(), true);
        let card_c = attach_test_terminal(&mut app, dir.path(), false);

        app.synchronize_terminal_theme();
        app.report_status_notice();
        assert!(app.notices.has(NoticeKey::TerminalThemes));
        assert_eq!(
            app.settings_persistence.refused_terminal_themes,
            HashSet::from([card_a, card_b])
        );

        // An unrelated terminal starting does not clear the summary.
        app.resolve_terminal_notices(card_c);
        assert!(app.notices.has(NoticeKey::TerminalThemes));

        // The first refusing terminal reconnecting leaves the summary up until
        // the remaining refusing terminal also recovers.
        app.resolve_terminal_notices(card_a);
        assert!(app.notices.has(NoticeKey::TerminalThemes));
        assert_eq!(
            app.settings_persistence.refused_terminal_themes,
            HashSet::from([card_b])
        );

        app.resolve_terminal_notices(card_b);
        assert!(!app.notices.has(NoticeKey::TerminalThemes));
        assert!(app.settings_persistence.refused_terminal_themes.is_empty());

        // Closing (including tombstoned Existence::Closed) or switching away
        // from every refusing terminal also withdraws the summary, even while
        // the notice is still unlogged in `status`.
        app.synchronize_terminal_theme();
        assert_eq!(
            app.status.as_ref().and_then(|notice| notice.key.as_ref()),
            Some(&NoticeKey::TerminalThemes)
        );
        app.card_state_mut(card_a).unwrap().existence = Existence::Closed {
            tombstone: crate::model::Tombstone {
                operation_id: None,
                closed_at_unix_ms: 1,
                reason: None,
            },
        };
        app.resolve_card_notices();
        assert!(
            app.notice_stands(NoticeKey::TerminalThemes),
            "one refusing terminal is still open"
        );
        app.card_state_mut(card_b).unwrap().kind = CardKind::Settings;
        app.resolve_card_notices();
        assert!(!app.notice_stands(NoticeKey::TerminalThemes));
        assert!(app.settings_persistence.refused_terminal_themes.is_empty());

        // Replacing a multi-refusal summary with a single-pane refusal clears
        // the summary tracking set.
        app.cards.remove(&card_a);
        app.cards.remove(&card_b);
        let card_d = attach_test_terminal(&mut app, dir.path(), true);
        let card_e = attach_test_terminal(&mut app, dir.path(), true);
        app.synchronize_terminal_theme();
        app.report_status_notice();
        assert_eq!(
            app.settings_persistence.refused_terminal_themes,
            HashSet::from([card_d, card_e])
        );
        app.cards.remove(&card_e);
        app.synchronize_terminal_theme();
        app.report_status_notice();
        assert!(!app.notices.has(NoticeKey::TerminalThemes));
        assert!(app.settings_persistence.refused_terminal_themes.is_empty());
        assert!(
            app.notices
                .has(NoticeKey::Terminal(card_d, TerminalTopic::Theme))
        );
    }

    #[test]
    fn apply_terminal_theme_clears_unlogged_per_pane_theme_notice_in_status() {
        let mut app = super::super::tests::context_inspector_test_app(false);
        let dir = tempfile::tempdir().unwrap();
        let card = attach_test_terminal(&mut app, dir.path(), false);
        let pane = app.terminal_notice_pane(card);

        // Raised earlier in the same update and not yet drained into the log.
        app.status = Some(terminal_theme_failure(
            Raised::Background,
            Some((card, &pane)),
            "stale failure",
        ));
        app.synchronize_terminal_theme();
        assert!(
            app.status.is_none(),
            "a succeeding theme pass must withdraw an unlogged per-pane failure"
        );
        assert!(
            !app.notices
                .has(NoticeKey::Terminal(card, TerminalTopic::Theme))
        );
    }
}
