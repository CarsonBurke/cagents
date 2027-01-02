use super::*;
use notify::Watcher as _;

/// Settings pane editor, draft, validation, search, and reset-confirmation
/// state owned by [`Cagents`].
pub(super) struct State {
    pub(super) category: SettingsCategory,
    pub(super) search: String,
    pub(super) shortcut_conflict_layout: cagents_ui_settings::ConflictLayout,
    pub(super) draft: SettingsDraft,
    pub(super) feedback: Option<SettingsFeedback>,
    /// Whether the settings pane held focus after the last update, so the
    /// update that moves focus away can flush the drafts typed into it.
    pub(super) pane_focused: bool,
    pub(super) pending: HashMap<SettingsField, (u64, String)>,
    pub(super) generation: u64,
    pub(super) invalid: HashMap<SettingsField, String>,
    pub(super) font_picker: cagents_ui_settings::FontPicker,
    pub(super) composer_status_bar:
        crate::ui_controls::MultiSelectState<settings::ComposerStatusBarItem>,
    pub(super) trusted_projects: crate::ui_controls::MultiSelectState<String>,
    pub(super) dictation_confirm_remove: Option<&'static str>,
    pub(super) save_error: Option<String>,
    /// Resetting settings discards every customization at once, so it
    /// confirms first like every other destructive action in the shell.
    pub(super) reset_confirm: bool,
    pub(super) reset_keyboard_nav: Option<bool>,
    /// The trusted projects of the device this window works with. `None` when
    /// it works with this computer, whose settings hold them.
    pub(super) device_trust: Option<device_project_trust::State>,
    pub(super) project_trust: chat_ui::TrustAnswers,
    /// Automatic finished-worktree deletion policy of the device this window
    /// works with. `None` when it works with this computer.
    pub(super) device_worktree_cleanup: Option<device_worktree_cleanup::State>,
    /// What the background service of the device this window works with goes
    /// by. `None` when it works with this computer, whose settings hold it.
    pub(super) device_daemon_settings: Option<device_daemon_settings::State>,
    /// On-demand finished-worktree deletion status of other saved computers
    /// when this window works with this computer.
    pub(super) fleet_worktree_cleanup: device_worktree_cleanup::FleetState,
    /// This computer's Git was asked its version since the Projects page, or
    /// a search, came into view.
    git_asked: bool,
    /// The version it has, when that is too old to credit cagents in commits.
    pub(super) outdated_git: Option<String>,
}

impl State {
    pub(super) fn from_settings(settings: &AppSettings) -> Self {
        Self {
            category: SettingsCategory::Appearance,
            search: String::new(),
            shortcut_conflict_layout: cagents_ui_settings::ConflictLayout::Active,
            draft: SettingsDraft::from_settings(settings),
            feedback: None,
            pane_focused: false,
            pending: HashMap::new(),
            generation: 0,
            invalid: HashMap::new(),
            font_picker: cagents_ui_settings::FontPicker::default(),
            composer_status_bar: crate::ui_controls::MultiSelectState::default(),
            trusted_projects: crate::ui_controls::MultiSelectState::default(),
            dictation_confirm_remove: None,
            save_error: None,
            reset_confirm: false,
            reset_keyboard_nav: None,
            device_trust: None,
            project_trust: Default::default(),
            device_worktree_cleanup: None,
            device_daemon_settings: None,
            fleet_worktree_cleanup: Default::default(),
            git_asked: false,
            outdated_git: None,
        }
    }

    /// Closes ephemeral pickers and inline confirmations inside the Settings
    /// pane when switching pages, searching, blurring, or resetting.
    pub(super) fn close_popups(&mut self) {
        self.font_picker.close();
        self.composer_status_bar.close();
        self.trusted_projects.close();
        self.dictation_confirm_remove = None;
    }

    /// Reports how the last change stands. While there was none to report,
    /// nothing is said to have been saved.
    pub(super) fn refresh_feedback(&mut self, has_in_flight_save: bool) {
        self.feedback = if let Some(error) = &self.save_error {
            Some(SettingsFeedback::Error(error.clone()))
        } else if !self.invalid.is_empty() {
            Some(SettingsFeedback::Invalid)
        } else if !self.pending.is_empty() || has_in_flight_save {
            Some(SettingsFeedback::Pending)
        } else {
            self.feedback.is_some().then_some(SettingsFeedback::Saved)
        };
    }

    /// Withdraws a report that a change was saved, as the person moves on
    /// from it. One of a change that isn't saved stays.
    pub(super) fn dismiss_saved(&mut self) {
        if matches!(self.feedback, Some(SettingsFeedback::Saved)) {
            self.feedback = None;
        }
    }
}

#[cfg(test)]
mod settings_state_tests {
    use super::*;

    #[test]
    fn refresh_feedback_prioritizes_save_error_invalid_pending_and_saved() {
        let mut state = State::from_settings(&AppSettings::default());
        state.refresh_feedback(false);
        assert!(state.feedback.is_none(), "nothing was changed yet");

        state.refresh_feedback(true);
        assert!(matches!(state.feedback, Some(SettingsFeedback::Pending)));
        state.dismiss_saved();
        assert!(matches!(state.feedback, Some(SettingsFeedback::Pending)));

        state.invalid.insert(SettingsField::UiScale, "bad".into());
        state.refresh_feedback(true);
        assert!(matches!(state.feedback, Some(SettingsFeedback::Invalid)));

        state.save_error = Some("disk full".into());
        state.refresh_feedback(true);
        assert!(matches!(
            state.feedback,
            Some(SettingsFeedback::Error(ref message)) if message == "disk full"
        ));

        state.save_error = None;
        state.invalid.clear();
        state.refresh_feedback(false);
        assert!(matches!(state.feedback, Some(SettingsFeedback::Saved)));
        state.dismiss_saved();
        assert!(state.feedback.is_none());
    }
}

const SHARED_PREFERENCES_EVENT_KINDS: notify::EventKindMask = notify::EventKindMask::CREATE
    .union(notify::EventKindMask::REMOVE)
    .union(notify::EventKindMask::MODIFY_DATA)
    .union(notify::EventKindMask::MODIFY_NAME);
const SHARED_PREFERENCES_WATCH_RETRY: Duration = Duration::from_secs(10);
/// How long the file is left alone after a change before it is read. An
/// editor may empty it, write it in parts, or move it aside first, and a read
/// in between would find a file nobody saved.
const SHARED_PREFERENCES_SETTLE: Duration = Duration::from_millis(150);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum SharedPreferencesWake {
    Reload,
    Rearm,
}

fn shared_preferences_wake(
    event: &notify::Result<notify::Event>,
    watched: &Path,
    parent: &Path,
) -> Option<SharedPreferencesWake> {
    let event = match event {
        Ok(event) => event,
        Err(_) => return Some(SharedPreferencesWake::Rearm),
    };
    if event.need_rescan() || event.paths.iter().any(|changed| changed == parent) {
        return Some(SharedPreferencesWake::Rearm);
    }
    (SHARED_PREFERENCES_EVENT_KINDS.matches(&event.kind)
        && event.paths.iter().any(|changed| changed == watched))
    .then_some(SharedPreferencesWake::Reload)
}

async fn load_shared_preferences(path: PathBuf) -> Option<settings::FileRead> {
    tokio::task::spawn_blocking(move || settings::read_file(&path))
        .await
        .ok()
}

/// Which step of arming a watch a test makes fail.
#[cfg(test)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum WatchRefusal {
    /// No inotify instance, as when the user's instances are exhausted.
    Create,
    /// No watch on the directory, as when the user's watches are exhausted.
    Watch,
}

/// What a test observes or forces inside the shared-preferences stream.
#[cfg(test)]
#[derive(Default)]
struct SharedPreferencesProbe {
    load_count: Option<std::sync::Arc<std::sync::atomic::AtomicUsize>>,
    /// Attempts to arm a watch that failed, at either step.
    arm_failures: std::sync::Arc<std::sync::atomic::AtomicUsize>,
    refuse: Option<WatchRefusal>,
}

fn shared_preferences_stream_inner(
    path: Option<PathBuf>,
    #[cfg(test)] probe: SharedPreferencesProbe,
) -> impl cosmic::iced::futures::Stream<Item = settings::FileRead> {
    use std::sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    };

    use cosmic::iced::futures::SinkExt;
    cosmic::iced::stream::channel(1, async move |mut output| {
        let Some(path) = path else {
            return;
        };
        // Watch the parent rather than the file: settings saves replace the
        // file atomically, which otherwise drops an inotify watch. One bounded
        // signal coalesces a burst of write, rename, and close events into one
        // off-thread read. This stream used to stat the file every second in
        // every open UI process even when no other window had changed it.
        let Some(parent) = path
            .parent()
            .filter(|parent| !parent.as_os_str().is_empty())
            .map(Path::to_path_buf)
        else {
            return;
        };
        let mut previous = None;
        // Exhausted watch resources would otherwise log every retry.
        let mut warned = false;
        macro_rules! load_and_emit {
            () => {
                #[cfg(test)]
                if let Some(load_count) = &probe.load_count {
                    load_count.fetch_add(1, Ordering::Relaxed);
                }
                if let Some(read) = load_shared_preferences(path.clone()).await
                    && previous.as_ref() != Some(&read)
                {
                    previous = Some(read.clone());
                    if output.send(read).await.is_err() {
                        return;
                    }
                }
            };
        }
        loop {
            let (changed, receiver) = async_channel::bounded(1);
            let rearm_requested = Arc::new(AtomicBool::new(false));
            let watched = path.clone();
            let watch_parent = parent.clone();
            let rearm_signal = Arc::clone(&rearm_requested);
            let create = || {
                cagents::path_watch::PathWatcher::new(
                    move |event: notify::Result<notify::Event>| {
                        if let Some(wake) = shared_preferences_wake(&event, &watched, &watch_parent)
                        {
                            if wake == SharedPreferencesWake::Rearm {
                                // A directory replacement must not be lost behind
                                // an already queued reload in this one-slot channel.
                                rearm_signal.store(true, Ordering::Release);
                            }
                            let _ = changed.try_send(wake);
                        }
                    },
                    notify::Config::default().with_event_kinds(SHARED_PREFERENCES_EVENT_KINDS),
                )
            };
            #[cfg(test)]
            let watcher = if probe.refuse == Some(WatchRefusal::Create) {
                Err(notify::Error::generic(
                    "inotify instance refused by the test",
                ))
            } else {
                create()
            };
            #[cfg(not(test))]
            let watcher = create();
            let watcher = match watcher {
                Ok(mut watcher) => {
                    #[cfg(test)]
                    let watching = if probe.refuse == Some(WatchRefusal::Watch) {
                        Err(notify::Error::generic(
                            "directory watch refused by the test",
                        ))
                    } else {
                        watcher.watch(&parent, notify::RecursiveMode::NonRecursive)
                    };
                    #[cfg(not(test))]
                    let watching = watcher.watch(&parent, notify::RecursiveMode::NonRecursive);
                    match watching {
                        Ok(()) => Some(watcher),
                        Err(error) => {
                            #[cfg(test)]
                            probe.arm_failures.fetch_add(1, Ordering::Relaxed);
                            if !std::mem::replace(&mut warned, true) {
                                tracing::warn!(%error, path = %parent.display(), "could not watch shared preferences directory");
                            }
                            None
                        }
                    }
                }
                Err(error) => {
                    #[cfg(test)]
                    probe.arm_failures.fetch_add(1, Ordering::Relaxed);
                    if !std::mem::replace(&mut warned, true) {
                        tracing::warn!(%error, path = %path.display(), "could not watch shared preferences");
                    }
                    None
                }
            };

            load_and_emit!();

            let Some(_watcher) = watcher else {
                // Watching can fail when native watch resources are exhausted.
                // Poll slowly until a fresh watcher can be armed.
                tokio::time::sleep(SHARED_PREFERENCES_WATCH_RETRY).await;
                continue;
            };
            // `recv` sleeps until the kernel reports the one file we care
            // about. The watcher lives across the await, so it also covers a
            // save which races the initial read above. A parent-directory
            // replacement or callback failure ends the loop to re-arm it.
            while let Ok(wake) = receiver.recv().await {
                if rearm_requested.swap(false, Ordering::AcqRel)
                    || wake == SharedPreferencesWake::Rearm
                {
                    break;
                }
                tokio::time::sleep(SHARED_PREFERENCES_SETTLE).await;
                // What arrived meanwhile is covered by the read below.
                while receiver.try_recv().is_ok() {}
                if rearm_requested.swap(false, Ordering::AcqRel) {
                    break;
                }
                load_and_emit!();
            }
        }
    })
}

/// Reads the settings file off the UI thread, now and whenever another window
/// or the person's editor changes it: what it holds and what is wrong with it.
/// The subscription restarts after a local save, so a skipped observation
/// during that save is read again.
pub(super) fn shared_preferences_stream(
    path: Option<PathBuf>,
) -> impl cosmic::iced::futures::Stream<Item = settings::FileRead> {
    shared_preferences_stream_inner(
        path,
        #[cfg(test)]
        SharedPreferencesProbe::default(),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    /// How long a test waits for the stream to publish. A busy shared host can
    /// run out of inotify instances; the stream then reads the file again
    /// after [`SHARED_PREFERENCES_WATCH_RETRY`], and a shorter wait would fail
    /// that correct, degraded stream.
    const OBSERVE: Duration = SHARED_PREFERENCES_WATCH_RETRY.saturating_mul(2);

    /// The production stream, with a count of its failed watch arming.
    fn watched_stream(
        path: &Path,
    ) -> (
        impl cosmic::iced::futures::Stream<Item = settings::FileRead>,
        std::sync::Arc<std::sync::atomic::AtomicUsize>,
    ) {
        let probe = SharedPreferencesProbe::default();
        let arm_failures = probe.arm_failures.clone();
        (
            shared_preferences_stream_inner(Some(path.to_path_buf()), probe),
            arm_failures,
        )
    }

    /// Says on a timeout whether the watch failed to arm, so a recurrence
    /// tells a refused watch apart from a stalled process.
    async fn observe<S>(
        stream: &mut std::pin::Pin<&mut S>,
        arm_failures: &std::sync::atomic::AtomicUsize,
    ) -> AppSettings
    where
        S: cosmic::iced::futures::Stream<Item = settings::FileRead>,
    {
        loop {
            // A read between two writes may find no file.
            if let Some(settings) = observe_file(stream, arm_failures).await.settings {
                return settings;
            }
        }
    }

    async fn observe_file<S>(
        stream: &mut std::pin::Pin<&mut S>,
        arm_failures: &std::sync::atomic::AtomicUsize,
    ) -> settings::FileRead
    where
        S: cosmic::iced::futures::Stream<Item = settings::FileRead>,
    {
        use cosmic::iced::futures::StreamExt;
        match tokio::time::timeout(OBSERVE, stream.next()).await {
            Ok(read) => read.expect("the stream stays open"),
            Err(_) => panic!(
                "the stream published nothing within {OBSERVE:?}; {} attempts to arm its watch failed",
                arm_failures.load(std::sync::atomic::Ordering::Relaxed)
            ),
        }
    }

    #[tokio::test(flavor = "current_thread", start_paused = true)]
    async fn shared_preferences_read_again_without_an_inotify_instance() {
        read_again_when_the_watch_cannot_be_armed(WatchRefusal::Create).await;
    }

    #[tokio::test(flavor = "current_thread", start_paused = true)]
    async fn shared_preferences_read_again_without_a_directory_watch() {
        read_again_when_the_watch_cannot_be_armed(WatchRefusal::Watch).await;
    }

    async fn read_again_when_the_watch_cannot_be_armed(refusal: WatchRefusal) {
        use cosmic::iced::futures::pin_mut;
        use std::sync::atomic::Ordering;
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("settings.toml");
        let initial = AppSettings::default();
        settings::save(&path, &initial).unwrap();
        let probe = SharedPreferencesProbe {
            refuse: Some(refusal),
            ..SharedPreferencesProbe::default()
        };
        let arm_failures = probe.arm_failures.clone();
        let stream = shared_preferences_stream_inner(Some(path.clone()), probe);
        pin_mut!(stream);
        assert_eq!(observe(&mut stream, &arm_failures).await, initial);
        assert_eq!(arm_failures.load(Ordering::Relaxed), 1);

        let started = tokio::time::Instant::now();
        let mut changed = initial;
        changed.account_usage_display = settings::AccountUsageDisplay::Used;
        settings::save(&path, &changed).unwrap();
        let observed = observe(&mut stream, &arm_failures).await;
        assert_eq!(
            observed.account_usage_display,
            settings::AccountUsageDisplay::Used
        );
        assert!(
            started.elapsed() >= SHARED_PREFERENCES_WATCH_RETRY,
            "without a watch, the change is read on the retry"
        );
        assert_eq!(
            arm_failures.load(Ordering::Relaxed),
            2,
            "the retry tries to arm the watch again"
        );
    }

    #[tokio::test]
    async fn shared_preferences_observes_account_usage_display_changes_without_sidebar_changes() {
        use cosmic::iced::futures::pin_mut;
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("settings.toml");
        let mut settings = AppSettings::default();
        settings::save(&path, &settings).unwrap();
        let (stream, arm_failures) = watched_stream(&path);
        pin_mut!(stream);
        let initial = observe(&mut stream, &arm_failures).await;
        assert_eq!(
            initial.account_usage_display,
            settings::AccountUsageDisplay::Left
        );
        settings.account_usage_display = settings::AccountUsageDisplay::Used;
        settings::save(&path, &settings).unwrap();
        let observed = observe(&mut stream, &arm_failures).await;
        assert_eq!(
            observed.account_usage_display,
            settings::AccountUsageDisplay::Used
        );
        assert_eq!(observed.sidebar_worktrees, initial.sidebar_worktrees);
        assert_eq!(
            observed.sidebar_worktree_overrides,
            initial.sidebar_worktree_overrides
        );
    }

    #[tokio::test]
    async fn shared_preferences_observes_provider_only_changes() {
        use cosmic::iced::futures::pin_mut;

        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("settings.toml");
        let mut settings = AppSettings::default();
        let provider = crate::agent::Provider::Muse;
        settings::save(&path, &settings).unwrap();
        let (stream, arm_failures) = watched_stream(&path);
        pin_mut!(stream);
        assert!(
            observe(&mut stream, &arm_failures)
                .await
                .uses_provider(provider)
        );

        for enabled in [false, true] {
            settings.set_uses_provider(provider, enabled);
            settings::save(&path, &settings).unwrap();
            let observed = observe(&mut stream, &arm_failures).await;
            assert_eq!(observed.uses_provider(provider), enabled);
        }
    }

    #[tokio::test]
    async fn shared_preferences_observes_usage_history_only_changes() {
        use cosmic::iced::futures::pin_mut;
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("settings.toml");
        let mut settings = AppSettings::default();
        settings::save(&path, &settings).unwrap();
        let (stream, arm_failures) = watched_stream(&path);
        pin_mut!(stream);
        let initial = observe(&mut stream, &arm_failures).await;
        assert_eq!(
            initial.usage_history_shown(crate::agent::Provider::Codex),
            None
        );
        settings.set_usage_history_shown(crate::agent::Provider::Codex, Some(false));
        settings::save(&path, &settings).unwrap();
        let observed = observe(&mut stream, &arm_failures).await;
        assert_eq!(
            observed.usage_history_shown(crate::agent::Provider::Codex),
            Some(false)
        );
    }

    #[tokio::test]
    async fn shared_preferences_observes_experiment_only_changes() {
        use cosmic::iced::futures::pin_mut;

        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("settings.toml");
        let mut settings = AppSettings::default();
        let experiment = settings::Experiment::WorkspaceView;
        settings::save(&path, &settings).unwrap();
        let (stream, arm_failures) = watched_stream(&path);
        pin_mut!(stream);
        assert!(
            !observe(&mut stream, &arm_failures)
                .await
                .experiment(experiment)
        );

        for enabled in [true, false] {
            settings.set_experiment(experiment, enabled);
            settings::save(&path, &settings).unwrap();
            let observed = observe(&mut stream, &arm_failures).await;
            assert_eq!(observed.experiment(experiment), enabled);
        }
    }

    #[tokio::test]
    async fn shared_preferences_ignores_metadata_changes_after_initial_load() {
        use cosmic::iced::futures::{StreamExt, pin_mut};
        use std::{
            os::unix::fs::PermissionsExt,
            sync::{Arc, atomic::AtomicUsize},
        };

        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("settings.toml");
        let settings = AppSettings::default();
        settings::save(&path, &settings).unwrap();
        // `read_private_file` restores this to 0600 after the watch is armed.
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o644)).unwrap();
        let load_count = Arc::new(AtomicUsize::new(0));
        let probe = SharedPreferencesProbe {
            load_count: Some(load_count.clone()),
            ..SharedPreferencesProbe::default()
        };
        let arm_failures = probe.arm_failures.clone();
        let stream = shared_preferences_stream_inner(Some(path.clone()), probe);
        pin_mut!(stream);
        let initial = observe(&mut stream, &arm_failures).await;
        assert_eq!(initial, settings);

        let metadata = notify::Event::new(notify::EventKind::Modify(
            notify::event::ModifyKind::Metadata(notify::event::MetadataKind::Permissions),
        ))
        .add_path(path.clone());
        assert_eq!(
            shared_preferences_wake(&Ok(metadata), &path, directory.path()),
            None,
            "reading settings chmods the file; that must not schedule another load"
        );
        // Change the mode again, and drive the stream meanwhile: it runs only
        // while polled, and a reload would emit nothing new to wait for.
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o644)).unwrap();
        assert!(
            tokio::time::timeout(Duration::from_millis(500), stream.next())
                .await
                .is_err()
        );
        // FSEvents can deliver the fixture's initial save after the watch is
        // armed. It may cause a read without publishing changed preferences.
        #[cfg(target_os = "linux")]
        assert_eq!(
            load_count.load(std::sync::atomic::Ordering::Relaxed),
            1,
            "a mode change, such as the one each settings read makes, schedules no reload"
        );
    }

    #[tokio::test]
    async fn shared_preferences_rearms_after_parent_directory_replacement() {
        use cosmic::iced::futures::pin_mut;

        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("settings.toml");
        let initial = AppSettings::default();
        settings::save(&path, &initial).unwrap();
        let (stream, arm_failures) = watched_stream(&path);
        pin_mut!(stream);
        drop(observe(&mut stream, &arm_failures).await);

        let removed_parent =
            notify::Event::new(notify::EventKind::Remove(notify::event::RemoveKind::Folder))
                .add_path(directory.path().to_path_buf());
        assert_eq!(
            shared_preferences_wake(&Ok(removed_parent), &path, directory.path()),
            Some(SharedPreferencesWake::Rearm)
        );

        std::fs::remove_dir_all(directory.path()).unwrap();
        std::fs::create_dir(directory.path()).unwrap();
        let mut after_replacement = initial;
        after_replacement.account_usage_display = settings::AccountUsageDisplay::Used;
        settings::save(&path, &after_replacement).unwrap();
        let observed = observe(&mut stream, &arm_failures).await;
        assert_eq!(
            observed.account_usage_display,
            settings::AccountUsageDisplay::Used
        );

        let mut later_edit = after_replacement;
        later_edit.account_usage_display = settings::AccountUsageDisplay::Left;
        settings::save(&path, &later_edit).unwrap();
        let observed = observe(&mut stream, &arm_failures).await;
        assert_eq!(
            observed.account_usage_display,
            settings::AccountUsageDisplay::Left,
            "the re-armed watcher observes edits after the directory was replaced"
        );
    }

    #[tokio::test]
    async fn shared_preferences_observes_in_place_settings_writes() {
        use cosmic::iced::futures::pin_mut;
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("settings.toml");
        let initial = AppSettings::default();
        settings::save(&path, &initial).unwrap();
        let (stream, arm_failures) = watched_stream(&path);
        pin_mut!(stream);
        drop(observe(&mut stream, &arm_failures).await);

        let mut changed = initial;
        changed.account_usage_display = settings::AccountUsageDisplay::Used;
        std::fs::write(&path, toml::to_string(&changed).unwrap()).unwrap();
        let observed = observe(&mut stream, &arm_failures).await;
        assert_eq!(
            observed.account_usage_display,
            settings::AccountUsageDisplay::Used
        );
    }

    /// A file moved into place, as most editors save, is read once settled;
    /// one that breaks is reported with its line, and mended says so.
    #[tokio::test]
    async fn an_editors_save_a_broken_file_and_its_repair_are_each_published() {
        use cosmic::iced::futures::pin_mut;
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("settings.toml");
        settings::save(&path, &AppSettings::default()).unwrap();
        let (stream, arm_failures) = watched_stream(&path);
        pin_mut!(stream);
        drop(observe(&mut stream, &arm_failures).await);

        let replace = |text: &str| {
            let draft = directory.path().join(".settings.toml.swp");
            std::fs::write(&draft, text).unwrap();
            std::fs::rename(&draft, &path).unwrap();
        };
        replace("schema_version = 3\nterminal_font_size = 18.0\n");
        let read = observe_file(&mut stream, &arm_failures).await;
        assert_eq!(read.settings.unwrap().terminal_font_size, 18.0);
        replace("schema_version = 3\nterminal_font_size =\n");
        let read = observe_file(&mut stream, &arm_failures).await;
        assert_eq!(read.settings, None);
        assert!(read.problem.unwrap().details.starts_with("Line 2: "));
        // Emptied and then written, the file is read only as it ends up.
        std::fs::write(&path, "").unwrap();
        std::fs::write(&path, "schema_version = 3\nterminal_font_size = 16.0\n").unwrap();
        let read = observe_file(&mut stream, &arm_failures).await;
        assert_eq!(read.problem, None);
        assert_eq!(read.settings.unwrap().terminal_font_size, 16.0);
    }

    #[tokio::test]
    async fn shared_preferences_observes_delete_then_recreate() {
        use cosmic::iced::futures::pin_mut;
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("settings.toml");
        let initial = AppSettings::default();
        settings::save(&path, &initial).unwrap();
        let (stream, arm_failures) = watched_stream(&path);
        pin_mut!(stream);
        drop(observe(&mut stream, &arm_failures).await);

        std::fs::remove_file(&path).unwrap();
        let mut changed = initial;
        changed.account_usage_display = settings::AccountUsageDisplay::Used;
        settings::save(&path, &changed).unwrap();
        let observed = observe(&mut stream, &arm_failures).await;
        assert_eq!(
            observed.account_usage_display,
            settings::AccountUsageDisplay::Used
        );
    }

    #[tokio::test]
    async fn sidebar_preferences_observes_global_and_project_changes() {
        use cosmic::iced::futures::pin_mut;
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("settings.toml");
        let initial = AppSettings::default();
        settings::save(&path, &initial).unwrap();
        let (stream, arm_failures) = watched_stream(&path);
        pin_mut!(stream);
        let first = observe(&mut stream, &arm_failures).await;
        assert_eq!(first.sidebar_worktrees, settings::SidebarWorktrees::Hidden);
        let mut changed = initial;
        let project = ProjectId::new();
        changed.sidebar_worktrees = settings::SidebarWorktrees::Grouped;
        changed
            .sidebar_worktree_overrides
            .insert(project, settings::SidebarWorktrees::Expanded);
        settings::save(&path, &changed).unwrap();
        let observed = observe(&mut stream, &arm_failures).await;
        assert_eq!(
            observed.sidebar_worktrees,
            settings::SidebarWorktrees::Grouped
        );
        assert_eq!(
            observed.sidebar_worktree_overrides.get(&project),
            Some(&settings::SidebarWorktrees::Expanded)
        );
    }
}

impl Cagents {
    /// Whether the person can see the Projects settings, on their page or in
    /// a search.
    pub(super) fn projects_settings_visible(&self) -> bool {
        (self.settings_ui.category == SettingsCategory::Projects
            || !self.settings_ui.search.trim().is_empty())
            && self.settings_visible()
    }

    /// Asks this computer's Git its version each time the Projects settings
    /// come into view, for an upgrade to be noticed. In a device's window its
    /// background service tells of the device's.
    pub(super) fn sync_settings_git(&mut self) -> Task<Message> {
        let visible = self.projects_settings_visible() && !crate::device::is_remote();
        if std::mem::replace(&mut self.settings_ui.git_asked, visible) || !visible {
            return Task::none();
        }
        cosmic::task::future(async {
            let asked = tokio::task::spawn_blocking(crate::agent::coauthor::outdated_git);
            Message::SettingsGitAsked(asked.await.ok().flatten())
        })
    }

    pub(super) fn settings_pane(&self) -> Element<'_, Message> {
        if let Some(page) = self.project_page_view() {
            return page;
        }
        #[cfg(target_os = "linux")]
        let browser_frames = crate::browser::frame_mode_diagnostic().map(std::borrow::Cow::Owned);
        #[cfg(not(target_os = "linux"))]
        let browser_frames = None;
        cagents_ui_settings::settings_pane(
            self.settings_ui.category,
            &self.settings_ui.draft,
            &self.settings_ui.search,
            cagents_ui_settings::SettingsContext {
                feedback: self.settings_ui.feedback.as_ref(),
                invalid: &self.settings_ui.invalid,
                font_picker: &self.settings_ui.font_picker,
                composer_status_bar: &self.settings_ui.composer_status_bar,
                trusted_projects: &self.settings_ui.trusted_projects,
                pressed_key: self.palette.pressed_key_filter(),
                keys: self.palette.key_listener(),
                active_layout: self.keyboard_layout.as_deref(),
                conflict_layout: self.settings_ui.shortcut_conflict_layout,
                device: crate::device::selected().map(|device| device.name.as_str()),
                device_stale_after_days: self.work_ui.board().map(|board| board.stale_after_days),
                accounts: self.default_account_choices(),
                providers: crate::account::Account::REPORTED
                    .into_iter()
                    .map(|provider| (provider, self.account_ui.provider_settings_status(provider)))
                    .collect(),
                project_trust: self.project_trust(),
                trust_unreadable: self.trust_unreadable(),
                daemon_settings: self.daemon_settings(),
                worktree_cleanup: self.worktree_cleanup_settings(),
                outdated_git: self.outdated_git(),
                updates: self.update_summary(),
                browser_frames,
                testing_notification: self.notification_ui.testing,
                device_notifications: self.notification_ui.device_explanation(),
                dictation: self.dictation_settings(),
                workspace_width: self.workspace.viewport_width(),
            },
        )
        .map(message)
    }
}

pub(super) fn message(action: cagents_ui_settings::Action) -> Message {
    use cagents_ui_settings::Action;
    match action {
        Action::SelectSettingsCategory(category) => Message::SelectSettingsCategory(category),
        Action::SettingsSearchChanged(query) => Message::SettingsSearchChanged(query),
        Action::SelectConflictLayout(layout) => Message::SelectConflictLayout(layout),
        Action::SettingsChanged { field, value } => Message::SettingsChanged { field, value },
        Action::TrustProject { project, trusted } => Message::TrustProject { project, trusted },
        Action::Project(command) => Message::ProjectPage(project_page::Action::Asked(command)),
        Action::ReadDeviceTrust => Message::DeviceProjectTrust(device_project_trust::Action::Retry),
        Action::ReadDeviceDaemonSettings => {
            Message::DeviceDaemonSettings(device_daemon_settings::Action::Retry)
        }
        Action::ReadDeviceWorktreeCleanup => {
            Message::DeviceWorktreeCleanup(device_worktree_cleanup::Action::Retry)
        }
        Action::CheckOtherComputersWorktreeCleanup => {
            Message::DeviceWorktreeCleanup(device_worktree_cleanup::Action::CheckOtherComputers)
        }
        Action::SetOtherComputerWorktreeCleanupEnabled { device, enabled } => {
            Message::DeviceWorktreeCleanup(
                device_worktree_cleanup::Action::SetOtherComputerEnabled { device, enabled },
            )
        }
        Action::SetOtherComputerWorktreeCleanupAfterHours {
            device,
            after_hours,
        } => Message::DeviceWorktreeCleanup(
            device_worktree_cleanup::Action::SetOtherComputerAfterHours {
                device,
                after_hours,
            },
        ),
        Action::ApplyWorktreeCleanupToAllComputers => {
            Message::DeviceWorktreeCleanup(device_worktree_cleanup::Action::ApplyToAllComputers)
        }
        Action::SettingsDraftChanged { field, value } => {
            Message::SettingsDraftChanged { field, value }
        }
        Action::FontPicker(action) => Message::SettingsFontPicker(action),
        Action::ComposerStatusBar(action) => Message::SettingsComposerStatusBar(action),
        Action::TrustedProjects(action) => Message::SettingsTrustedProjects(action),
        Action::ResetSettings => Message::ResetSettings,
        Action::SetDefaultAccount(id) => Message::AccountUi(account_ui::Action::SetDefault(id)),
        Action::SetAutomaticAccount(provider) => {
            Message::AccountUi(account_ui::Action::SetAutomatic(provider))
        }
        Action::OpenAccounts => Message::AccountUi(account_ui::Action::OpenPane),
        Action::TestNotification => Message::NotificationUi(notification_ui::Action::Test),
        Action::OpenReleaseNotes(url) => {
            Message::UpdateUi(update_ui::Action::OpenReleaseNotes(url))
        }
        Action::CopyInstallerCommand => Message::UpdateUi(update_ui::Action::CopyInstallerCommand),
        Action::ReviewUpdate => Message::UpdateUi(update_ui::Action::Apply),
        Action::CheckForUpdates => Message::UpdateUi(update_ui::Action::CheckNow),
        Action::UpdateTo(version) => Message::UpdateUi(update_ui::Action::UpdateTo(version)),
        Action::GoBack(version) => Message::UpdateUi(update_ui::Action::GoBack(version)),
        Action::OpenUpdateLog => Message::UpdateUi(update_ui::Action::OpenUpdateLog),
        #[cfg(target_os = "linux")]
        Action::ImportBrowserLogins => Message::BrowserImport(browser_import_ui::Action::Open),
        Action::CancelDictationDownload => {
            Message::ChatUi(chat_ui::Action::DictationCancelDownload)
        }
        Action::AskRemoveDictationModel(id) => Message::SettingsDictationConfirmRemove(Some(id)),
        Action::CancelRemoveDictationModel => Message::SettingsDictationConfirmRemove(None),
        Action::RemoveDictationModel(id) => Message::ChatUi(chat_ui::Action::DictationRemove(id)),
        Action::InstallDictationModel(id) => Message::ChatUi(chat_ui::Action::DictationInstall(id)),
        Action::FilterByKey => Message::Palette(palette_ui::Action::FilterKey),
        Action::RecordShortcut(recording) => {
            Message::Palette(palette_ui::Action::Record(recording))
        }
        Action::ReassignShortcut => Message::Palette(palette_ui::Action::Reassign),
        Action::CancelKeys => Message::Palette(palette_ui::Action::CancelKeys),
        Action::LeaveKeys(listening) => Message::Palette(palette_ui::Action::LeaveKeys(listening)),
    }
}

#[cfg(test)]
#[test]
fn keyboard_conflict_preview_keeps_tracking_the_main_windows_layout() {
    use cagents_ui_settings::{Action, ConflictLayout};
    use iced::core::keyboard::{Layout, LayoutKey};
    use keyboard::key::{Code, Physical};

    let mut app = super::tests::context_inspector_test_app(false);
    let main = window::Id::unique();
    app.core.set_main_window_id(Some(main));
    let layout = |base, shifted| -> Option<Layout> {
        Some(Arc::from([LayoutKey {
            physical: Physical::Code(Code::Digit6),
            base: Some(base),
            shifted: Some(shifted),
        }]))
    };
    let us = layout('6', '^');
    drop(app.update(Message::KeyboardLayoutChanged(main, us.clone())));
    drop(app.update(message(Action::SelectConflictLayout(
        ConflictLayout::French,
    ))));
    assert_eq!(
        app.settings_ui.shortcut_conflict_layout,
        ConflictLayout::French
    );
    assert_eq!(app.settings_ui.category, SettingsCategory::Keyboard);
    assert_eq!(app.settings_ui.search, "conflicts");

    let french = layout('-', '6');
    drop(app.update(Message::KeyboardLayoutChanged(
        window::Id::unique(),
        french.clone(),
    )));
    assert_eq!(app.keyboard_layout, us);
    drop(app.update(Message::KeyboardLayoutChanged(main, french.clone())));
    assert_eq!(app.keyboard_layout, french);
    assert_eq!(
        app.settings_ui.shortcut_conflict_layout,
        ConflictLayout::French
    );

    drop(app.update(message(Action::SettingsSearchChanged(String::new()))));
    assert_eq!(
        app.settings_ui.shortcut_conflict_layout,
        ConflictLayout::Active
    );
    assert_eq!(app.keyboard_layout, french);
}

#[cfg(all(test, target_os = "linux"))]
#[test]
fn settings_pressed_key_filter_keeps_its_keys_until_search_or_category_changes() {
    let mut app = super::tests::context_inspector_test_app(false);
    let press = |value: &str, modified: &str, code, modifiers| keyboard::Event::KeyPressed {
        key: keyboard::Key::Character(value.into()),
        modified_key: keyboard::Key::Character(modified.into()),
        physical_key: keyboard::key::Physical::Code(code),
        location: keyboard::Location::Standard,
        modifiers,
        text: None,
        repeat: false,
    };
    let shifted = press(
        "1",
        "!",
        keyboard::key::Code::Digit1,
        keyboard::Modifiers::CTRL | keyboard::Modifiers::SHIFT,
    );
    let filter = |event: &keyboard::Event, chord: &str| cagents_ui_settings::PressedKey {
        event: event.clone(),
        chord: chord.into(),
    };
    app.settings_ui.search = "conflicts".into();
    drop(app.update_palette(palette_ui::Action::FilterKey));
    drop(app.palette_key_event(&shifted));
    assert!(
        app.settings_ui.search.is_empty(),
        "it looks through them all"
    );
    assert_eq!(app.settings_ui.category, SettingsCategory::Keyboard);
    assert_eq!(
        app.palette.pressed_key_filter(),
        Some(&filter(&shifted, "Ctrl+Shift+1"))
    );

    drop(app.update_palette(palette_ui::Action::FilterKey));
    drop(app.palette_key_event(&keyboard::Event::KeyPressed {
        key: keyboard::Key::Named(keyboard::key::Named::Escape),
        modified_key: keyboard::Key::Named(keyboard::key::Named::Escape),
        physical_key: keyboard::key::Physical::Code(keyboard::key::Code::Escape),
        location: keyboard::Location::Standard,
        modifiers: keyboard::Modifiers::CTRL | keyboard::Modifiers::SHIFT,
        text: None,
        repeat: false,
    }));
    assert!(!app.palette_records_keys());
    assert_eq!(
        app.palette.pressed_key_filter(),
        Some(&filter(&shifted, "Ctrl+Shift+1"))
    );

    let numpad = press(
        "1",
        "1",
        keyboard::key::Code::Numpad1,
        keyboard::Modifiers::CTRL | keyboard::Modifiers::SHIFT,
    );
    let keypad_reset = press(
        "0",
        "0",
        keyboard::key::Code::Numpad0,
        keyboard::Modifiers::CTRL,
    );
    let non_latin = press(
        "à",
        "à",
        keyboard::key::Code::Digit0,
        keyboard::Modifiers::CTRL,
    );
    for (event, chord) in [
        (&numpad, "Ctrl+Shift+1"),
        (&keypad_reset, "Ctrl+0"),
        (&non_latin, "Ctrl+0"),
    ] {
        drop(app.update_palette(palette_ui::Action::FilterKey));
        drop(app.palette_key_event(event));
        assert_eq!(
            app.palette.pressed_key_filter(),
            Some(&filter(event, chord))
        );
    }

    drop(app.update(Message::SettingsSearchChanged("typed query".into())));
    assert!(app.palette.pressed_key_filter().is_none());
    drop(app.update_palette(palette_ui::Action::FilterKey));
    drop(app.palette_key_event(&shifted));
    drop(app.update(Message::SelectSettingsCategory(SettingsCategory::Keyboard)));
    assert!(app.palette.pressed_key_filter().is_none());
}

#[cfg(test)]
#[test]
fn settings_dictation_confirm_remove_clears_on_category_change_and_reset() {
    let mut app = super::tests::context_inspector_test_app(false);
    let model = "parakeet-tdt-0.6b-v2";
    drop(app.update(message(
        cagents_ui_settings::Action::AskRemoveDictationModel(model),
    )));
    assert_eq!(app.settings_ui.dictation_confirm_remove, Some(model));

    drop(app.update(message(
        cagents_ui_settings::Action::CancelRemoveDictationModel,
    )));
    assert_eq!(app.settings_ui.dictation_confirm_remove, None);

    drop(app.update(message(
        cagents_ui_settings::Action::AskRemoveDictationModel(model),
    )));
    drop(app.update(Message::SelectSettingsCategory(SettingsCategory::General)));
    assert_eq!(app.settings_ui.dictation_confirm_remove, None);

    drop(app.update(message(
        cagents_ui_settings::Action::AskRemoveDictationModel(model),
    )));
    drop(app.update(Message::ResetSettings));
    assert_eq!(app.settings_ui.dictation_confirm_remove, None);
}
