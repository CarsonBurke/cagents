use super::*;

impl Worker {
    pub(super) fn prepare(
        session: TerminalSession,
        config: TerminalConfig,
        execution_recipe: Option<LaunchRecipe>,
        commands: Receiver<Command>,
        events: Sender<TerminalEvent>,
        published: Arc<PublishedState>,
        parked: bool,
    ) -> Result<Self, String> {
        if config
            .holder_recovery
            .as_ref()
            .is_some_and(|recovery| recovery.execution_recipe.as_ref() != execution_recipe.as_ref())
        {
            return Err("Terminal execution does not match its retained holder context".into());
        }
        let current_size = TerminalSize {
            columns: config.columns.max(1),
            rows: config.rows.max(1),
            cell_width_px: config.cell_width_px.max(1),
            cell_height_px: config.cell_height_px.max(1),
        };
        let mut terminal = Terminal::new(TerminalOptions {
            cols: current_size.columns,
            rows: current_size.rows,
            max_scrollback: config.max_scrollback_bytes,
        })
        .map_err(|error| format!("create Ghostty terminal: {error}"))?;
        // What a handover needs to continue a sequence its last read cut in
        // two. An image or a copied text can be longer than is worth keeping.
        terminal
            .keep_unfinished_input(64 << 10)
            .map_err(|error| format!("configure terminal parser: {error}"))?;
        apply_theme(&mut terminal, config.theme)
            .map_err(|error| format!("configure terminal theme: {error}"))?;
        let scrollback_compression = scrollback_compression::IdleCompression::new(&terminal);
        let theme = Rc::new(Cell::new(config.theme));
        terminal
            .on_color_scheme({
                let theme = Rc::clone(&theme);
                move |_| Some(theme_scheme(theme.get()))
            })
            .map_err(|error| format!("register color scheme query: {error}"))?;

        let effects = Rc::new(RefCell::new(Effects::default()));
        terminal
            .on_pty_write({
                let effects = Rc::clone(&effects);
                move |_terminal, bytes| {
                    let mut effects = effects.borrow_mut();
                    if !effects.replaying {
                        effects.push(Effect::PtyWrite(bytes.to_vec()));
                    }
                }
            })
            .map_err(|error| format!("register PTY response effect: {error}"))?;
        terminal
            .on_bell({
                let effects = Rc::clone(&effects);
                move |_terminal| effects.borrow_mut().push(Effect::Bell)
            })
            .map_err(|error| format!("register bell effect: {error}"))?;
        // A program that asks for a notification wants the person's eye, as
        // one that rings the bell does.
        terminal
            .on_desktop_notification({
                let effects = Rc::clone(&effects);
                move |_terminal| effects.borrow_mut().push(Effect::Bell)
            })
            .map_err(|error| format!("register notification effect: {error}"))?;
        terminal
            .on_title_changed({
                let effects = Rc::clone(&effects);
                move |terminal| {
                    let title = terminal.title().unwrap_or_default().to_owned();
                    effects.borrow_mut().push(Effect::Title(title));
                }
            })
            .map_err(|error| format!("register title effect: {error}"))?;

        terminal
            .on_pwd_changed({
                let effects = Rc::clone(&effects);
                move |_| effects.borrow_mut().push(Effect::WorkingDirectoryChanged)
            })
            .map_err(|error| format!("register working directory effect: {error}"))?;

        terminal
            .on_clipboard_write({
                let effects = Rc::clone(&effects);
                move |_, clipboard, text| {
                    if text.len() > PROGRAM_CLIPBOARD_BYTES {
                        return false;
                    }
                    let clipboard = match clipboard {
                        Clipboard::Standard => ProgramClipboard::Standard,
                        Clipboard::Primary => ProgramClipboard::Primary,
                    };
                    effects
                        .borrow_mut()
                        .push(Effect::ClipboardWrite(clipboard, text.to_owned()));
                    true
                }
            })
            .map_err(|error| format!("register clipboard effect: {error}"))?;

        let execution = execution_recipe.unwrap_or_else(|| session.launch.clone());
        let mut command = match &config.execution_environment {
            Some(environment) => command_from_execution(&execution, environment),
            None => {
                let mut command = command_from_recipe(&execution);
                // Read now, not at startup: a graphical login may have come
                // since. An adopted terminal is already running.
                if config.adoption.is_none() {
                    manager_environment::refresh(&mut command, &execution);
                }
                command
            }
        };
        for name in crate::account::launch_credential_overrides(&execution) {
            command.env_remove(name);
        }
        command.env_remove(crate::model::agent_recovery::CLAUDE_ATTRIBUTION_OVERLAY);
        if config.adoption.is_none()
            && crate::agent::Provider::from_program(&execution.program)
                == Some(crate::agent::Provider::Claude)
        {
            let mut launch = execution.clone();
            for name in ["HOME", "CLAUDE_CONFIG_DIR"] {
                if let Some(value) = command.get_env(name).and_then(|value| value.to_str()) {
                    launch.unset_environment.remove(name);
                    launch.environment.insert(name.into(), value.into());
                } else {
                    launch.unset_environment.insert(name.into());
                }
            }
            if let Some(overlay) = crate::model::agent_recovery::claude_attribution_overlay(&launch)
                && let Ok(marker) = serde_json::to_string(&overlay)
            {
                let start = overlay.position + 1;
                command.get_argv_mut().splice(
                    start..start + overlay.original.len(),
                    [overlay.argument.into()],
                );
                command.env(
                    crate::model::agent_recovery::CLAUDE_ATTRIBUTION_OVERLAY,
                    marker,
                );
            }
        }
        if config.adoption.is_none() {
            apply_commit_credit(&mut command, &execution, crate::agent::coauthor::enabled);
            apply_subagent_cache(&mut command, &execution);
            create_default_codex_home(&command, &execution);
        }
        for name in [
            reports::REPORTER_ENV,
            reports::SOCKET_ENV,
            reports::TOKEN_ENV,
        ] {
            command.env_remove(name);
        }
        let reporter = if config.adoption.is_none() {
            crate::process::current_executable().ok()
        } else {
            None
        };
        if let Some(executable) = &reporter {
            // Use the daemon's installed path. The holder can be running a
            // private copy of that image that a provider cannot execute.
            command.env(reports::REPORTER_ENV, executable);
        }
        command.env("CAGENTS_TERMINAL_ID", session.id.to_string());
        match crate::instance::development_instance() {
            Some(instance) => command.env(crate::instance::DEVELOPMENT_INSTANCE_ENV, instance),
            None => command.env_remove(crate::instance::DEVELOPMENT_INSTANCE_ENV),
        };
        // A cagents process started in this terminal must not take the
        // account selected for it for the system account.
        let home_of = |name: &str| command.get_env(name)?.to_str().map(str::to_owned);
        let selection = crate::account::registry::selection_marker(home_of);
        // It must keep the Claude home the reader started cagents with,
        // though, rather than take it for the default earlier cagents
        // exported to every launch.
        let system = crate::account::system_home_marker(home_of, selection.as_deref(), |name| {
            std::env::var(name).ok()
        });
        for (marker, value) in [
            (crate::account::SELECTION_MARKER, selection),
            (crate::account::SYSTEM_HOME_MARKER, system),
        ] {
            match value {
                Some(value) => command.env(marker, value),
                None => command.env_remove(marker),
            }
        }
        command.env_remove(crate::agent_execution::AUTHORITY_ENV);
        command.env_remove(crate::agent_execution::CONSOLE_STARTUP_OWNER_ENV);
        if let Some(proof) = &config.console_startup_owner {
            command.env(
                crate::agent_execution::CONSOLE_STARTUP_OWNER_ENV,
                serde_json::to_string(proof).map_err(|error| error.to_string())?,
            );
        }
        if let Some(token) = config.agent_authority.token() {
            command.env(crate::agent_execution::AUTHORITY_ENV, token);
        }
        command.env(
            "CAGENTS_RECOVERY_ORIGIN",
            session.recovery_origin.unwrap_or(session.id).to_string(),
        );
        let executable = execution
            .is_interactive_shell()
            .then(|| RootIdentity::launch_executable(&command))
            .flatten();
        let (child_exit_tx, child_exit_rx) = crossbeam_channel::bounded(1);
        let mut applied_parser_size = current_size;
        let mut recorder = None;
        let mut pending_crash_history = None;
        let mut adopted_detached_len = 0;
        let mut crash_adopted = false;
        let mut unrecorded = None;
        let (mut held, output, redraw_on_promotion) = match &config.adoption {
            Some(socket) => {
                let mut adopted = if parked {
                    holder::attach_parked(socket, child_exit_tx, config.holder_recovery.clone())?
                        .prepare_worker()
                } else {
                    holder::attach(socket, child_exit_tx, config.holder_recovery.clone())?
                        .into_worker()
                };
                adopted_detached_len = adopted.output.len();
                crash_adopted = adopted.screen_lost || adopted.replay_history;
                // Drawing the screen again is not news, except for the title
                // and working directory it sets: whatever it provoked, a reply
                // or a bell, happened when its predecessor drew it.
                effects.borrow_mut().replaying = true;
                let mut replay_failed = false;
                let replayed = adopted
                    .held
                    .history
                    .clone()
                    .filter(|_| adopted.replay_history)
                    .and_then(|history| {
                        match crash_history::Recorder::replay(Arc::clone(&history), &mut terminal) {
                            Ok(replayed) => Some(replayed),
                            Err(error) => {
                                tracing::warn!(%error, "terminal history could not be replayed");
                                replay_failed = true;
                                None
                            }
                        }
                    });
                if let Some((replayed, size, mut unread)) = replayed {
                    recorder = Some(replayed);
                    applied_parser_size = size;
                    if !unread.is_empty() {
                        unread.append(&mut adopted.output);
                        adopted.output = unread;
                    }
                } else {
                    if adopted.replay_history {
                        adopted.screen_lost = true;
                        terminal.vt_write(b"\x18\x1bc");
                        terminal
                            .resize(
                                current_size.columns,
                                current_size.rows,
                                current_size.cell_width_px,
                                current_size.cell_height_px,
                            )
                            .map_err(|error| {
                                format!("reset terminal after an unreplayable history: {error}")
                            })?;
                    }
                    terminal.vt_write(&adopted.screen);
                    if adopted.screen_lost
                        && (adopted.screen.is_empty() || adopted.held.child.unreaped())
                    {
                        lost_output_marker(&mut terminal, !adopted.screen.is_empty())?;
                    }
                    // Keep Worker::prepare strictly read-only on shared History;
                    // rebase and Recorder::new run in commit_start once custody
                    // is committed.
                    pending_crash_history = adopted.held.history.clone().map(|history| {
                        if replay_failed {
                            DeferredCrashHistory::Rebase(history)
                        } else {
                            DeferredCrashHistory::Adopt(history)
                        }
                    });
                }
                {
                    let mut effects = effects.borrow_mut();
                    effects.replaying = false;
                    effects.retain_replay_metadata();
                }
                if adopted.screen_lost && !parked {
                    // A crash has no emulator snapshot. Nudge full-screen
                    // clients to redraw on their surviving controlling PTY.
                    adopted
                        .held
                        .master
                        .request_redraw()
                        .map_err(|error| format!("request surviving terminal redraw: {error}"))?;
                }
                (adopted.held, adopted.output, adopted.screen_lost && parked)
            }
            None => {
                if config.launch_directory.is_none()
                    && let Some(directory) = prior_output::last_directory(&session)
                {
                    command.cwd(directory);
                }
                let environment = crate::account::Account::PROVIDERS
                    .into_iter()
                    .filter_map(|provider| {
                        let name = crate::account::home_variable(provider)?;
                        Some((name.to_owned(), command.get_env(name)?.to_str()?.to_owned()))
                    })
                    .collect();
                if let Some(path) = crate::agent_execution::bundled::matched_path(
                    command.get_env("PATH").and_then(|value| value.to_str()),
                ) {
                    command.env("PATH", path);
                }
                let agy_home = crate::agent::antigravity::launch_home(&execution)?;
                let agy_permissions = (crate::agent::Provider::from_program(&execution.program)
                    == Some(crate::agent::Provider::Antigravity))
                .then(|| {
                    crate::agent::antigravity::terminal_permission_override(&execution.arguments)
                })
                .flatten();
                if agy_home.is_some() || agy_permissions.is_some() {
                    crate::agent::antigravity::check_terminal_version(
                        &execution.program,
                        &execution.working_directory,
                        command.get_env("PATH"),
                        command.get_env("HOME"),
                    )
                    .map_err(|error| {
                        if agy_permissions.is_some() {
                            crate::agent::antigravity::TERMINAL_PERMISSION_UNSUPPORTED
                        } else {
                            error
                        }
                    })?;
                }
                if let Some(range) = agy_permissions {
                    use crate::agent::antigravity::{self, ToolPermission};
                    let home = command
                        .get_env("HOME")
                        .map(std::path::Path::new)
                        .filter(|home| home.is_absolute());
                    if let Some(home) = home.or(agy_home)
                        && antigravity::settings_permission(&antigravity::settings_path(
                            agy_home, home,
                        )) == Some(ToolPermission::Strict)
                    {
                        // Keep strict when the launch is pinned to a native
                        // permission mode. Read from the child's home on this
                        // device.
                        command.get_argv_mut().splice(
                            range.start + 1..range.end + 1,
                            [
                                "--settings".into(),
                                antigravity::TERMINAL_STRICT_SETTINGS.into(),
                            ],
                        );
                    }
                }
                let account_lease = crate::account::registry::authorize_spawn(
                    &environment,
                    None,
                    &execution.program,
                    &execution.arguments,
                )
                .map_err(|error| error.to_string())?;
                use crate::agent_execution::terminal_hook::launch as terminal_hook;
                command.env_remove(terminal_hook::OPTION_ENV);
                if reporter.is_some() && config.agent_authority.token().is_some() {
                    match terminal_hook::option(
                        &execution,
                        command.get_env("CODEX_HOME").map(std::path::Path::new),
                    ) {
                        Ok(Some(argument)) => {
                            command.env(terminal_hook::OPTION_ENV, &argument);
                            command.get_argv_mut().insert(1, argument.into());
                        }
                        Ok(None) => {}
                        Err(error) => {
                            tracing::debug!(%error, "Could not install the terminal message hook")
                        }
                    }
                }
                if reporter.is_some()
                    && account_lease.is_some()
                    && let Some(homes) = crate::account::home::Homes::installation()
                    && let Some(home) = environment.get("CLAUDE_CONFIG_DIR")
                {
                    match reports::terminal_plugin(
                        &homes,
                        std::path::Path::new(home),
                        command.get_env(reports::PLUGIN_DIRS_ENV),
                    ) {
                        Ok(Some((plugin, paths))) => {
                            command.env(reports::REPORT_PLUGIN_ENV, plugin);
                            command.env(reports::PLUGIN_DIRS_ENV, paths);
                        }
                        Ok(None) => {}
                        Err(error) => {
                            tracing::debug!(%error, "Could not prepare the managed Claude report plugin");
                        }
                    }
                }
                let mut skill_environment: std::collections::BTreeMap<String, String> = environment;
                if let Some(home) = command.get_env("HOME").and_then(|value| value.to_str()) {
                    skill_environment.insert("HOME".into(), home.into());
                }
                crate::agent_execution::bundled::install(
                    crate::agent::Provider::from_program(&execution.program),
                    &execution.arguments,
                    &skill_environment,
                    &execution.working_directory,
                );
                // Before the holder forks, so nothing this launch starts
                // predates its record.
                crate::lineage_birth::record_instance_launch(&session)?;
                let isolate_codex_tmp = matches!(
                    crate::agent::Provider::launched(&execution),
                    Some((crate::agent::Provider::Codex, _))
                );
                #[cfg(any(test, feature = "test-support"))]
                let reservation = published.test_holder_reservation.lock().unwrap().take();
                tracing::debug!(target: "cagents::pane_open", stage = "holder_start", terminal = %session.id);
                #[cfg(any(test, feature = "test-support"))]
                let held = if let Some(reservation) = reservation {
                    holder::spawn_reserved(
                        command,
                        pty_size(current_size),
                        child_exit_tx,
                        config.holder_recovery.clone(),
                        isolate_codex_tmp,
                        config.launch_directory.clone(),
                        reservation,
                    )?
                } else {
                    holder::spawn_recoverable(
                        command,
                        pty_size(current_size),
                        child_exit_tx,
                        config.holder_recovery.clone(),
                        isolate_codex_tmp,
                        config.launch_directory.clone(),
                    )?
                };
                #[cfg(not(any(test, feature = "test-support")))]
                let held = holder::spawn_recoverable(
                    command,
                    pty_size(current_size),
                    child_exit_tx,
                    config.holder_recovery.clone(),
                    isolate_codex_tmp,
                    config.launch_directory.clone(),
                )?;
                tracing::debug!(target: "cagents::pane_open", stage = "holder_ready", terminal = %session.id);
                let prior = prior_output::PriorOutput::read(
                    &session,
                    TerminalOptions {
                        cols: current_size.columns,
                        rows: current_size.rows,
                        max_scrollback: config.max_scrollback_bytes,
                    },
                );
                if let Some(prior) = prior {
                    terminal.vt_write(&prior.drawn);
                    if let Some(history) = &held.history {
                        // It starts from a blank screen until a checkpoint.
                        history.invalidate();
                    }
                    unrecorded = prior.unrecorded.then_some(prior.drawn);
                }
                (held, Vec::new(), false)
            }
        };
        let conversation_reports = held.conversation_reports.take().and_then(|(token, socket)| {
            match conversation_reports::Reports::new(token, socket, published.capture_tx.clone()) {
                Ok(reports) => Some(reports),
                Err(error) => {
                    tracing::debug!(%error, "Conversation reporting is unavailable for this terminal");
                    None
                }
            }
        });
        #[cfg(test)]
        {
            let before_transcript = published.test_before_transcript.lock().unwrap().take();
            if let Some(before_transcript) = before_transcript {
                before_transcript();
            }
        }
        // The holder reaps the root, so its pid identifies it only while the
        // pin still reaches an unreaped process: checked after the capture,
        // that proves the capture read the root and not a reused pid.
        let child_identity = RootIdentity::capture(
            held.child.pid(),
            executable,
            held.child.reaper(),
            held.child.freeze_scope().cloned(),
        )
        .ok()
        .filter(|_| held.child.unreaped());
        let mut startup = FreshWorkerStartup {
            held: &mut held,
            identity: child_identity.as_ref(),
            budget: published.shutdown_budget(),
            armed: config.adoption.is_none(),
        };
        let preparing = &*startup.held;
        let duplicate = |purpose: &str| {
            preparing
                .master
                .duplicate()
                .map_err(|error| format!("duplicate PTY descriptor for {purpose}: {error}"))
        };
        #[cfg(any(test, feature = "test-support"))]
        {
            // A second pin of the exact root, never a reopened PID. Quick
            // natural exits need no fallback.
            if let Ok(pin) = preparing.child.duplicate_pin()
                && preparing.child.unreaped()
            {
                let _ = published.test_input_root_pidfd.set(pin);
            }
        }
        let writer = File::from(duplicate("writing")?);
        if !parked {
            nonblocking_writer(&writer)?;
        }
        // Output an adopted terminal produced between daemons comes first, as
        // any other output would.
        let adopted_output_pending = config.adoption.is_some() && !output.is_empty();
        let reader = Reader::prepare(
            &preparing.master,
            config.pty_capacity,
            output,
            preparing.history.clone(),
        )?;

        let transcript_options = session.transcript_path.map(|path| TranscriptOptions {
            path,
            max_bytes: config.transcript_max_bytes.max(1),
        });
        let (transcript, startup_effects) = if parked {
            (
                None,
                Some(StartupEffects {
                    redraw: redraw_on_promotion,
                    transcript: transcript_options,
                }),
            )
        } else {
            (
                transcript_options
                    .map(|options| {
                        let printed = recorder.as_ref().map(crash_history::Recorder::printed);
                        options.start(session.id, &published, printed)
                    })
                    .transpose()?,
                None,
            )
        };
        if let Some(transcript) = &transcript {
            let _ = transcript.send_size(current_size);
            if let Some(prior) = unrecorded {
                let _ = transcript.send(prior);
            }
        }
        let visibility = if config.initially_visible {
            Visibility::Visible
        } else {
            Visibility::Hidden
        };
        let visual = if visibility == Visibility::Visible {
            Some(VisualResources::new().map_err(|error| format!("create render state: {error}"))?)
        } else {
            None
        };
        let key_encoder =
            KeyEncoder::new().map_err(|error| format!("create key encoder: {error}"))?;
        let mouse_encoder =
            MouseEncoder::new().map_err(|error| format!("create mouse encoder: {error}"))?;
        let original_holder_process = preparing
            .holder
            .original_process_descriptor()
            .map_err(|error| format!("retain original holder observation: {error}"))?;
        // Install only an already-held exact root identity, and allocate its
        // CLOEXEC clone before adoption commit can transfer replay custody.
        let launch_directory = preparing
            .launch_directory
            .as_ref()
            .map(|(identity, file)| {
                preparing
                    .child
                    .duplicate_pin()
                    .map(|root| ((*identity, Arc::clone(file)), root))
                    .map_err(|error| format!("pin original terminal root: {error}"))
            })
            .transpose()?;
        // Replay transfer and reader activation remain in commit_start, after
        // the complete original Worker has moved outside the panic guard.
        if let Some(original) = original_holder_process {
            let _ = published.original_holder_process.set(Arc::new(original));
        }
        if let Some(role) = preparing.holder.original_role() {
            let _ = published.original_holder_role.set(role.clone());
        }
        if let Some(record) = preparing.holder.record() {
            let _ = published.holder_identity.set(record.clone());
        }
        if let Some(pin) = launch_directory {
            let _ = published.launch_directory.set(pin);
        }

        let events = Arc::new(events);
        let _ = published.semantic_events.set(Arc::downgrade(&events));

        startup.armed = false;
        drop(startup);
        let mut pending_input = input_queue::PendingInput::default();
        if crash_adopted {
            pending_input.allow_adopted_releases();
        }
        let worker = Self {
            terminal_id: session.id,
            // An adopted terminal may have left its launch's conversation, and
            // after an update the host has the last one observed. Say nothing
            // until this worker observes one itself.
            resume_hint: if config.adoption.is_none() {
                crate::model::agent_recovery::observed_hint_from_launch(&execution)
            } else {
                None
            },
            last_named: None,
            conversation_reports,
            reported_session: None,
            resume_foreground: None,
            foreground_poll: FOREGROUND_POLL_MIN,
            last_foreground_observation: std::time::Instant::now(),
            agent_provider: None,
            agent_process: None,
            display_title: String::new(),
            reported_title: String::new(),
            agent_conversation_title: None,
            published_conversation_title: None,
            published_conversation_agent: None,
            title_activity: None,
            agent_left_title: None,
            agent_exited: false,
            exit_completion: None,
            pty_eof: false,
            natural_close: None,
            launch: execution,
            terminal,
            scrollback_compression,
            theme,
            minimum_contrast: config.minimum_contrast,
            key_encoder,
            mouse_encoder,
            effects,
            bell: Bell::default(),
            program_copies: ProgramCopies::default(),
            visual,
            visibility,
            generation: 0,
            capture_dirty: false,
            viewport_cache: visual::ViewportCache::default(),
            viewport_anchors: ViewportAnchors::default(),
            pruned_rows: pruned_rows::PrunedRows::default(),
            viewport_reads: Vec::new(),
            force_capture: false,
            synchronized_since: None,
            current_size,
            applied_pty_size: current_size,
            applied_parser_size,
            crash_history: recorder.or_else(|| {
                if pending_crash_history.is_some() {
                    None
                } else {
                    held.history
                        .clone()
                        .map(|history| crash_history::Recorder::new(history, 0))
                }
            }),
            pending_crash_history,
            adopted_detached_len,
            adopted_output_pending,
            commands,
            pty_rx: reader.output,
            events,
            transcript,
            startup_effects,
            published,
            master: held.master,
            writer,
            pending_input,
            writer_failed: false,
            #[cfg(any(test, feature = "test-support"))]
            test_write_budget: None,
            kernel_preservation_warned: false,
            retained_commands: VecDeque::new(),
            current_admission: None,
            current_input_claim: None,
            child: held.child,
            child_exit_rx,
            child_identity,
            checked_shutdown: false,
            checked_close_started: false,
            carried: false,
            holder: held.holder,
            pty_capacity: config.pty_capacity,
            input_handoff: None,
            reader_restart_pending: false,
            reply_backpressured: false,
            reader: Some(reader.task),
            #[cfg(any(test, feature = "test-support"))]
            test_startup_queue: Some(reader.test_queue),
        };
        Ok(worker)
    }

    fn record(&mut self, bytes: Vec<u8>) {
        if let Some(transcript) = &self.transcript
            && transcript.send(bytes).is_err()
        {
            self.error("write transcript", "transcript writer closed".into());
            self.transcript = None;
        }
    }

    /// Called only with the entire original Worker owned OUTSIDE the caller's
    /// panic guard. No error/panic can unwind its replay prefix out of custody.
    pub(super) fn commit_start(&mut self) -> Option<String> {
        let was_parked = self.startup_effects.is_some();
        if let Some(effects) = self.startup_effects.take() {
            if let Err(error) = nonblocking_writer(&self.writer) {
                return Some(error);
            }
            if effects.redraw
                && let Err(error) = self.master.request_redraw()
            {
                tracing::warn!(terminal = %self.terminal_id, %error, "surviving terminal could not be asked to redraw");
            }
            if let Some(options) = effects.transcript {
                let printed = self
                    .crash_history
                    .as_ref()
                    .map(crash_history::Recorder::printed);
                match options.start(self.terminal_id, &self.published, printed) {
                    Ok(transcript) => {
                        let _ = transcript.send_size(self.applied_parser_size);
                        self.transcript = Some(transcript);
                    }
                    Err(error) => self.error("open transcript", error),
                }
            }
        }
        if let Some(pending) = self.pending_crash_history.take() {
            let (history, force_rebase) = match pending {
                DeferredCrashHistory::Rebase(history) => (history, true),
                DeferredCrashHistory::Adopt(history) => (history, false),
            };
            if force_rebase || history.available().is_none() {
                history.rebase();
            }
            let written = history.written();
            self.crash_history = Some(crash_history::Recorder::new(history, written));
        }
        if let Some(recorder) = &mut self.crash_history {
            recorder.checkpoint_for_adoption(
                &self.terminal,
                self.applied_parser_size,
                self.adopted_detached_len,
            );
        }
        super::hit_torture_fault_if(
            self.holder.adoption_pending(),
            super::ADOPT_TERMINAL_BEFORE_COMMIT,
        );
        #[cfg(any(test, feature = "test-support"))]
        let retained = if self
            .published
            .test_fail_startup_commit
            .load(Ordering::Acquire)
        {
            self.holder.fail_after_actual_commit_for_test().err()
        } else {
            self.holder.commit_adoption().err()
        };
        #[cfg(not(any(test, feature = "test-support")))]
        let retained = self.holder.commit_adoption().err();
        let mut retained = retained;
        if retained.is_none() && self.applied_parser_size != self.current_size {
            // A daemon can die between resizing the PTY and its parser.
            // Replay the original geometry first, then match the live PTY
            // before processing any unread or detached output.
            self.resize(self.current_size);
        }
        if retained.is_none()
            && let Some(recorder) = &mut self.crash_history
        {
            // An adopter that could not replay starts its history here.
            recorder.checkpoint(&self.terminal, self.applied_parser_size);
        }
        if retained.is_none()
            && let Some(start) = self.reader.as_mut().and_then(|reader| reader.start.take())
            && start.send(()).is_err()
        {
            retained = Some(
                "The prepared reader did not accept activation; original replay is retained".into(),
            );
        }
        if retained.is_none() {
            if !was_parked && self.crash_history.is_none() {
                self.holder.clear_retained_replay();
            }
            if let Some(reports) = &mut self.conversation_reports {
                reports.resume();
            }
            #[cfg(any(test, feature = "test-support"))]
            drop(self.test_startup_queue.take());
            self.holder.finish_fresh_start();
            // Only now is no other daemon writing to this terminal.
            let execution = self.published.execution_instance;
            let typed = self
                .holder
                .typed(execution)
                .unwrap_or_else(|| typed::Ledger::memory(execution));
            let _ = self.published.typed.set(typed);
        }
        retained
    }

    #[cfg(any(test, feature = "test-support"))]
    pub fn start(
        session: TerminalSession,
        config: TerminalConfig,
        execution_recipe: Option<LaunchRecipe>,
        commands: Receiver<Command>,
        events: Sender<TerminalEvent>,
        published: Arc<PublishedState>,
    ) -> Result<(Self, Option<String>), String> {
        let mut worker = Self::prepare(
            session,
            config,
            execution_recipe,
            commands,
            events,
            published,
            false,
        )?;
        let retained =
            std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| worker.commit_start()))
                .unwrap_or_else(|_| {
                    Some("Commit panicked with its complete original owner retained".into())
                });
        Ok((worker, retained))
    }

    pub(super) fn run_retained_startup(mut self) {
        loop {
            #[cfg(any(test, feature = "test-support"))]
            {
                let probe = self.published.test_startup_probe.lock().unwrap().take();
                if let Some(probe) = probe {
                    // The reader is unactivated: this observes and reinstalls
                    // its actual sole replay message, not a second model/DTO.
                    let queued = self.pty_rx.try_iter().collect::<Vec<_>>();
                    let mut raw = Vec::new();
                    for message in queued {
                        if let PtyMessage::Bytes(bytes) = &message {
                            raw.extend_from_slice(bytes);
                        }
                        self.test_startup_queue
                            .as_ref()
                            .unwrap()
                            .try_send(message)
                            .unwrap();
                    }
                    let (pending, cleanup) = self.holder.startup_cleanup_state_for_test();
                    let _ = probe.send((raw, pending, cleanup));
                }
            }
            let close = self
                .published
                .priority_close
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .take();
            if let Some(command) = close {
                match command {
                    Command::CloseChecked {
                        allow_active,
                        deadline,
                        reply,
                    } => {
                        // A panicking observer/inspection cannot unwind this
                        // complete original owner out of its parked frame.
                        let outcome =
                            std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                                self.checked_close(allow_active, deadline)
                            }))
                            .unwrap_or_else(|_| {
                                super::super::ipc::TerminalCloseResult::Unknown(
                                "Checked close panicked; original startup custody remains retained"
                                    .into(),
                            )
                            });
                        let closed = outcome == super::super::ipc::TerminalCloseResult::Closed;
                        if closed {
                            // Only an explicit checked destructive close releases
                            // unresolved replay. Ordinary shutdown/Drop does not.
                            self.holder.prove_startup_cleanup();
                            drop(self.reader.as_mut().and_then(|reader| reader.start.take()));
                            self.published
                                .startup_unresolved
                                .store(false, Ordering::Release);
                            self.published.request_shutdown();
                            let _ = reply.send(outcome);
                            self.run();
                            return;
                        }
                        let _ = reply.send(outcome);
                    }
                    Command::AbandonExited { reply } => {
                        let _ = reply.send(super::super::ipc::TerminalCloseResult::Unknown(
                            "Terminal startup is unresolved".into(),
                        ));
                    }
                    _ => {}
                }
            }
            // The original reader remains unactivated. In particular, no raw
            // query can be parsed or answered before ownership is confirmed.
            // A dropped external observer is not an owner-release instruction.
            let _ = self.published.capture_rx.recv();
        }
    }

    #[cfg(any(test, feature = "test-support"))]
    pub fn disconnected_exit_report(&mut self) {
        let (sender, receiver) = crossbeam_channel::bounded(1);
        drop(sender);
        self.child_exit_rx = receiver;
    }

    pub(super) fn run(self) {
        let published = Arc::clone(&self.published);
        let events = self.events.clone();
        // Returning from the consuming frame drops the emulator, encoders and
        // render state after final capture and PTY cleanup. Only then may a
        // completion observer rely on ended continuity or retire the result.
        // A panic during teardown skips both publications and retains live
        // inventory rather than certifying unobserved cleanup.
        let completion = self.run_to_completion();
        let unconfirmed_session = completion
            .retained_holder
            .as_ref()
            .and_then(|retained| retained.natural_cleanup.as_ref())
            .map(|cleanup| cleanup.child.pid());
        if let Some(retained) = completion.retained_holder {
            *published
                .retained_holder
                .lock()
                .unwrap_or_else(|p| p.into_inner()) = Some(retained);
        }
        if completion.ownership_released
            && let Some(observer) = published.record_completed(completion.event.as_ref())
        {
            observer();
        }
        if let Some(completion) = completion.event {
            published.emit_event(&events, completion);
            #[cfg(target_os = "macos")]
            crate::daemon::wake();
        }
        if let Some((close, drained)) = completion.natural_close {
            use super::super::ipc::TerminalCloseResult;
            let result = if drained && Instant::now() < close.deadline {
                TerminalCloseResult::Closed
            } else {
                published
                    .input_order
                    .lock()
                    .unwrap_or_else(|p| p.into_inner())
                    .handoff = false;
                if let Some(session) = unconfirmed_session {
                    let processes = close_processes::inspect_session_processes(
                        session,
                        Instant::now() + Duration::from_secs(1),
                    );
                    TerminalCloseResult::Unconfirmed {
                        reason: "Terminal process cleanup remains unconfirmed".into(),
                        processes,
                    }
                } else {
                    TerminalCloseResult::Unknown(
                        "Terminal process cleanup remains unconfirmed".into(),
                    )
                }
            };
            let _ = close.reply.send(result);
        }
    }

    pub(super) fn run_to_completion(mut self) -> WorkerCompletion {
        // Dropped before `self` and its unwritten input, also by a panic.
        let _typed = FreezeTyped(Arc::clone(&self.published));
        // An adopted terminal's title, set by drawing its screen again.
        self.drain_effects();
        self.publish_fallback_title();
        if self.visibility == Visibility::Visible {
            self.publish_snapshot(true);
        }

        let mut pty_open = true;
        let mut exited = false;
        let mut shutting_down = false;
        let mut carried_command = None;
        let deferred_commands = crossbeam_channel::never();
        while !shutting_down && (pty_open || !exited) {
            if self
                .natural_close
                .as_ref()
                .is_some_and(|close| Instant::now() >= close.deadline)
            {
                self.refuse_natural_close();
            }
            if self.resume_cancelled_input_handoff() || self.resume_reader_after_refusal() {
                pty_open = true;
            }
            if self.published.shutdown_requested.load(Ordering::Acquire) {
                shutting_down = true;
                break;
            }
            if self.published.interrupt_requested.load(Ordering::Acquire) {
                self.interrupt_input_with_carried(&mut carried_command);
            }
            let close = self
                .published
                .priority_close
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .take();
            if let Some(close) = close {
                if let Some(carried) = carried_command.take() {
                    self.retained_commands.push_back(carried);
                }
                if self.handle_command(close) {
                    shutting_down = true;
                    break;
                }
            }
            let cleanup_budget = if self.natural_close.is_some() {
                0
            } else {
                admission::CLEANUP_LIMIT
            };
            for _ in 0..cleanup_budget {
                let Some(command) = self.published.take_cleanup_command(true) else {
                    break;
                };
                let Some(command) = self.command_before_interrupt(command) else {
                    break;
                };
                if self.handle_command(command) {
                    shutting_down = true;
                    break;
                }
            }
            if shutting_down {
                break;
            }
            if self.natural_close.is_none() {
                self.flush_pty_input();
            }
            self.drain_effects();
            self.publish_bell();
            self.publish_program_copies();
            let viewport_expiration = self.viewport_cache.expire_idle(Instant::now);
            // Output or a busy input queue must not keep resetting discovery's
            // timeout: an agent can start in an existing shell's process group.
            if self
                .conversation_reports
                .as_ref()
                .is_some_and(conversation_reports::Reports::pending)
            {
                self.refresh_resume_hint(true);
            } else if self.last_foreground_observation.elapsed() >= self.foreground_poll {
                self.viewport_anchors.forget_dead();
                self.observe_foreground();
            }
            self.publish_input_settling(carried_command.is_some());
            let deferred = self.natural_close.is_some();
            let event = (!deferred)
                .then(|| {
                    self.retained_commands
                        .pop_front()
                        .or_else(|| carried_command.take())
                })
                .flatten()
                .map(|command| WorkerEvent::Command(Some(command)))
                .unwrap_or_else(|| {
                    let compression_after = self
                        .scrollback_compression
                        .as_mut()
                        .filter(|_| !deferred)
                        .and_then(|compression| compression.delay(&self.terminal, Instant::now()));
                    wait_for_worker_event(
                        if deferred {
                            &deferred_commands
                        } else {
                            &self.commands
                        },
                        &self.pty_rx,
                        &self.child_exit_rx,
                        &self.published.capture_rx,
                        pty_open && self.reader.is_some() && !self.reply_pending(),
                        !exited,
                        self.foreground_poll
                            .saturating_sub(self.last_foreground_observation.elapsed()),
                        self.synchronized_release_after()
                            .into_iter()
                            .chain(self.bell.release_after())
                            .chain(self.program_copies.release_after())
                            .chain(
                                (!deferred
                                    && (!self.pending_input.is_empty() || self.reply_pending()))
                                .then_some(PTY_WRITE_RETRY),
                            )
                            .chain(self.natural_close.as_ref().map(|close| {
                                close.deadline.saturating_duration_since(Instant::now())
                            }))
                            .chain(compression_after)
                            .chain(viewport_expiration)
                            .min(),
                    )
                });
            // Before the event, so a command queued after a visibility
            // request sees it applied, as it would had the request queued.
            self.apply_host_visibility();
            match event {
                WorkerEvent::Command(Some(command)) => {
                    // A command selected together with the priority wake must
                    // cross the cancellation boundary before it can write.
                    let Some(command) = self.command_before_interrupt(command) else {
                        continue;
                    };
                    self.retain_carried_for_handoff(&command, &mut carried_command);
                    // Wheel bursts otherwise queue one repaint per event. Fold
                    // adjacent viewport deltas before publishing a snapshot.
                    let command =
                        coalesce_scroll_command(command, &self.commands, &mut carried_command);
                    shutting_down = self.handle_command(command);
                }
                WorkerEvent::Command(None) => shutting_down = true,
                WorkerEvent::Capture => self.capture_if_ready(),
                // Foreground observation and pending bells run at the top of
                // the loop. An expired synchronized update is released here.
                WorkerEvent::Timer => {
                    self.capture_if_ready();
                    if !deferred {
                        self.compress_idle_scrollback();
                    }
                }
                WorkerEvent::Pty(message) => {
                    if let Some(reader) = &self.reader {
                        reader.consumed();
                    }
                    pty_open = self.handle_pty_message(message);
                }
                WorkerEvent::ChildExit(message) => {
                    self.handle_child_exit(
                        &mut exited,
                        message.unwrap_or_else(|| Err("child reaper closed".into())),
                    );
                    if self.exit_completion.is_none() {
                        self.refuse_natural_close();
                    }
                }
            }
        }

        // A last bell may still be waiting for its cadence deadline when the
        // PTY drains. Deliver its attention before completion, without holding
        // teardown open for a timer.
        if std::mem::take(&mut self.bell.pending) {
            self.emit(TerminalEvent::Bell);
        }
        for (clipboard, text) in std::mem::take(&mut self.program_copies.pending) {
            self.emit(TerminalEvent::ClipboardWrite { clipboard, text });
        }

        // The parser is about to disappear. Preserve its final grid even when
        // a consumer has not returned credit for the preceding frame.
        if self.capture_dirty {
            // A hidden terminal still needs a recoverable final grid once its
            // parser is destroyed. Do not re-enable its visual wake callback.
            if self.visual.is_none() {
                match VisualResources::new() {
                    Ok(visual) => self.visual = Some(visual),
                    Err(error) => self.error("build final terminal snapshot", error.to_string()),
                }
            }
            self.visibility = Visibility::Visible;
            self.published
                .acknowledged_generation
                .store(self.generation, Ordering::Release);
            // Nothing will end a synchronized update the child left open.
            self.capture_when_ready(false);
        }
        // Other session members can survive PTY EOF, whether they closed their
        // own slave descriptors or the kernel revoked the controlling tty.
        if !exited && let Ok(exit) = self.child_exit_rx.try_recv() {
            self.handle_child_exit(&mut exited, exit);
        }
        let exited_before_shutdown = exited;
        let natural_census = !shutting_down && self.pty_eof && self.exit_completion.is_some();
        let shutdown_cleanup_confirmed = if (shutting_down || natural_census) && !self.carried {
            #[cfg(target_os = "macos")]
            if shutting_down && let Some(reader) = &self.reader {
                // XNU drains the controlling tty before notifying the root's
                // exit. This worker has published its final grid and no longer
                // consumes the reader queue. Drain through that backpressure
                // until process cleanup has finished and the reader is cancelled.
                reader.discard_pending();
            }
            let budget = self.published.shutdown_budget();
            if exited {
                let cleanup = if self.checked_shutdown {
                    Ok(())
                } else {
                    confirm_exited_family(&self.child, Instant::now() + budget.deadline)
                };
                match cleanup {
                    Ok(()) => true,
                    Err(error) => {
                        // The program is done and its output is complete; only
                        // the release of the terminal waits. After a close that
                        // failed, its completion never comes.
                        self.error(
                            if natural_census && !self.checked_close_started {
                                "wait for processes left running"
                            } else {
                                "wait for child"
                            },
                            error,
                        );
                        false
                    }
                }
            } else {
                #[cfg(any(test, feature = "test-support"))]
                if self
                    .published
                    .shutdown_census_failure
                    .load(Ordering::Acquire)
                {
                    close_processes::fail_next_census_for_test();
                }
                #[cfg(any(test, feature = "test-support"))]
                if let Some(finished) = self.published.shutdown_census_delay.lock().unwrap().take()
                {
                    close_processes::delay_next_census_for_test(finished);
                }
                let result = shutdown_child_exit(
                    &self.child,
                    self.child_identity.as_ref(),
                    &self.child_exit_rx,
                    self.checked_shutdown,
                    budget,
                );
                let confirmed = result.is_ok();
                self.handle_child_exit(&mut exited, result);
                confirmed
            }
        } else {
            true
        };
        if let Some(transcript) = self.transcript.take() {
            transcript.finish();
        }

        if let Some(mut reader) = self.reader.take() {
            reader.discard_pending();
            reader.stop();
            if matches!(
                reader.done.recv_timeout(READER_SHUTDOWN_GRACE),
                Err(RecvTimeoutError::Timeout)
            ) {
                // The abandoned reader may still write the ring.
                if let Some(recorder) = self.crash_history.take() {
                    recorder.invalidate();
                }
                tracing::warn!(terminal_id = %self.terminal_id, "PTY reader cancellation timed out");
            }
        }
        // A failed destructive close retains its original family obligation.
        // Later root exit and EOF cannot substitute for successful family kill.
        // The shared input seal alone is insufficient: carry also uses it.
        let family_cleanup_confirmed =
            shutdown_cleanup_confirmed && (!self.checked_close_started || self.checked_shutdown);
        let natural_close = self.natural_close.take().map(|close| {
            let drained = !shutting_down
                && !self.checked_close_started
                && family_cleanup_confirmed
                && self.pty_eof
                && self.exit_completion.is_some();
            (close, drained)
        });
        let holder_lost = matches!(
            self.exit_completion,
            Some(TerminalEvent::CompletedWithoutStatus)
        );
        let exit_completion = self
            .exit_completion
            .take()
            .filter(|_| shutting_down || self.pty_eof);
        let (completion, pending_completion) = if family_cleanup_confirmed {
            (exit_completion, None)
        } else if natural_census && !self.checked_close_started {
            (None, exit_completion)
        } else {
            (None, None)
        };
        if !shutting_down && (completion.is_some() || pending_completion.is_some()) {
            {
                let mut phase = self
                    .published
                    .archive
                    .lock()
                    .unwrap_or_else(|p| p.into_inner());
                *phase = ArchivePhase::Preparing;
                // A request the loop did not reach goes to the retained
                // surface, as every later one does.
                if let Some(visibility) = self.published.host_visibility.take() {
                    self.published
                        .visible
                        .store(visibility == Visibility::Visible, Ordering::Release);
                }
            }
            let pruned = self.pruned_rows();
            let history = archive::History::capture(
                &mut self.terminal,
                pruned,
                holder::MAX_SCREEN,
                self.minimum_contrast,
            );
            if let Ok(history) = &history {
                if matches!(
                    self.terminal.active_screen(),
                    Ok(ghostty_vt::screen::Screen::Primary)
                ) {
                    self.viewport_anchors.freeze();
                }
                let generation = self
                    .published
                    .published_generation
                    .load(Ordering::Acquire)
                    .saturating_add(1);
                let snapshot = history.snapshot(generation);
                // Publish the coordinate origin before the first archived frame.
                let _ = self.published.archive_viewport.set(ArchiveViewport {
                    generation,
                    omitted: history.omitted,
                });
                self.published.snapshot.store(snapshot);
                self.published
                    .published_generation
                    .store(generation, Ordering::Release);
                if history.omitted > 0 {
                    self.error("retain completed terminal history", format!("The completed terminal retains its newest rows within 8 MiB; {} older rows are unavailable.", history.omitted));
                }
            } else if let Err(message) = &history {
                self.error("retain completed terminal history", message.clone());
            }
            self.published.freeze(history, self.events.clone());
            self.published
                .request_wake(self.published.published_generation.load(Ordering::Acquire));
            while let Ok(command) = self.commands.try_recv() {
                let _ = self.published.archived_command(command);
            }
        }
        let ownership_released = completion.is_some() || self.carried;
        let retained_holder = if pending_completion.is_some()
            || (!shutting_down && completion.is_some() && self.holder.registered() && !holder_lost)
        {
            if completion.is_some() {
                self.holder.prove_cleanup();
            }
            if self.holder.registered() && !holder_lost {
                match carry::screen(&mut self.terminal, holder::MAX_SCREEN)
                    .and_then(|screen| self.holder.cache_screen(&screen))
                {
                    Ok(()) => {
                        #[cfg(target_os = "macos")]
                        self.published
                            .completed_screen_cached
                            .store(true, Ordering::Release);
                    }
                    Err(error) => self.error("retain completed terminal screen", error),
                }
            }
            Some(RetainedHolder {
                holder: self.holder,
                natural_cleanup: pending_completion.map(|completion| NaturalCleanup {
                    child: Arc::new(self.child),
                    child_identity: self.child_identity.take().map(Arc::new),
                    completion,
                    events: self.events.clone(),
                }),
            })
        } else if !ownership_released && self.holder.registered() && !holder_lost {
            // A missing exit report or failed PTY drain cannot authorize a
            // replacement or erase the holder's recovery record. Retain it for
            // a successor without claiming a successful completed handoff.
            if let Err(error) = carry::screen(&mut self.terminal, holder::MAX_SCREEN)
                .and_then(|screen| self.holder.cache_screen(&screen))
            {
                self.error("retain unconfirmed terminal screen", error);
            }
            drop(self.conversation_reports.take());
            if shutting_down || natural_census {
                self.holder.leave_after_unconfirmed_shutdown();
            } else {
                self.holder.leave_for_successor();
            }
            drop(self.holder);
            None
        } else {
            if exited_before_shutdown
                && family_cleanup_confirmed
                && completion.is_some()
                && !self.carried
                && self.holder.registered()
                && !holder_lost
            {
                self.holder.prove_cleanup();
            }
            drop(self.holder);
            None
        };
        drop(self.writer);
        drop(self.master);
        // Terminal, render state, and every Ghostty encoder drop here, on the
        // same OS thread on which they were constructed and used.
        WorkerCompletion {
            event: completion,
            ownership_released,
            natural_close,
            retained_holder,
        }
    }

    pub(super) fn handle_child_exit(&mut self, exited: &mut bool, result: ChildExit) {
        let intentional = self
            .child_identity
            .as_ref()
            .is_some_and(RootIdentity::intentionally_killed);
        // A failed wait proves nothing about the root.
        let reaped = result.is_ok();
        if let Some(events) = child_exit_events(exited, result, intentional) {
            // Before the exit is reported, so whoever saw the report finds it.
            if reaped {
                self.published.root_exited.store(true, Ordering::Release);
            }
            self.exit_completion = events.completed;
            self.agent_exited = true;
            self.agent_provider = None;
            self.adopt_agent_process(None);
            if let Some(event) = events.observed {
                self.emit(event);
            }
        }
    }

    pub(super) fn handle_pty_message(&mut self, message: Option<PtyMessage>) -> bool {
        match message {
            Some(PtyMessage::Bytes(mut bytes)) => {
                let mut live_pty = !self.adopted_output_pending;
                self.adopted_output_pending = false;
                let mut open = true;
                while bytes.len() < PTY_BATCH_LIMIT {
                    match self.pty_rx.try_recv() {
                        Ok(PtyMessage::Bytes(next)) => {
                            live_pty = true;
                            if let Some(reader) = &self.reader {
                                reader.consumed();
                            }
                            bytes.extend_from_slice(&next);
                        }
                        Ok(PtyMessage::Eof) => {
                            self.pty_eof = true;
                            open = false;
                            break;
                        }
                        Ok(PtyMessage::Error(error)) => {
                            self.error("read PTY", error);
                            open = false;
                            break;
                        }
                        Err(TryRecvError::Empty) => break,
                        Err(TryRecvError::Disconnected) => {
                            open = false;
                            break;
                        }
                    }
                }
                if live_pty && self.crash_history.is_none() {
                    self.holder.clear_retained_replay();
                }
                self.process_output(bytes);
                open
            }
            Some(PtyMessage::Eof) => {
                self.pty_eof = true;
                false
            }
            None => false,
            Some(PtyMessage::Error(error)) => {
                self.error("read PTY", error);
                false
            }
        }
    }

    pub(super) fn process_output(&mut self, bytes: Vec<u8>) {
        if bytes.is_empty() {
            return;
        }
        let observed_sequence = {
            let mut activity = self
                .published
                .activity
                .lock()
                .unwrap_or_else(|error| error.into_inner());
            let sequence = activity.map_or(1, |fact| fact.sequence.saturating_add(1));
            let last_output_at_unix_ms = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map(|elapsed| elapsed.as_millis().min(i64::MAX as u128) as i64)
                .unwrap_or(-1);
            *activity = Some(TerminalOutputActivity {
                sequence,
                last_output_at_unix_ms,
            });
            (self.published.output_armed.load(Ordering::Acquire)
                && self.published.output_armed.swap(false, Ordering::AcqRel))
            .then_some(sequence)
        };
        if let Some(sequence) = observed_sequence
            && let Some(observer) = self.published.output_observer.get()
        {
            observer(sequence);
        }

        let parse_started =
            tracing::enabled!(target: "cagents::terminal_pipeline", tracing::Level::TRACE)
                .then(std::time::Instant::now);
        self.viewport_cache.write_output(&mut self.terminal, &bytes);
        if let Some(recorder) = &mut self.crash_history {
            recorder.parsed(&bytes);
            // Format a checkpoint only once the parser has caught up.
            if self.pty_rx.is_empty() {
                recorder.checkpoint(&self.terminal, self.applied_parser_size);
            }
        }
        if let Some(started) = parse_started {
            tracing::trace!(target: "cagents::terminal_pipeline", stage = "parse",
                terminal_id = %self.terminal_id, bytes = bytes.len(),
                elapsed_ns = started.elapsed().as_nanos() as u64);
        }
        self.observe_synchronized_output(&bytes);

        self.record(bytes);

        self.drain_effects();
        self.mark_capture_dirty(false);
    }

    /// Returns true when shutdown was requested.
    pub(super) fn command_before_interrupt(&mut self, command: Command) -> Option<Command> {
        if self.published.interrupt_requested.load(Ordering::Acquire) {
            // A coalesced scroll may already own the carry slot. Return the
            // selected command to the inbox without replacing that control.
            self.retained_commands.push_front(command);
            None
        } else {
            Some(command)
        }
    }

    pub(super) fn retain_carried_for_handoff(
        &mut self,
        command: &Command,
        carried: &mut Option<Command>,
    ) {
        fn changes_owner(command: &Command) -> bool {
            match command {
                Command::Admitted { command, .. } | Command::InputClaim { command, .. } => {
                    changes_owner(command)
                }
                Command::PrepareInputHandoff { .. }
                | Command::PrepareUpgrade(_)
                | Command::Carry { .. }
                | Command::PreserveForRestart(_) => true,
                _ => false,
            }
        }
        if changes_owner(command)
            && let Some(command) = carried.take()
        {
            // A scroll coalescer may have consumed an accepted input before
            // this control was selected. Include its SAME owner/credits in
            // the drain proof before an irreversible handoff can proceed.
            self.retained_commands.push_front(command);
        }
    }

    pub(super) fn handle_command(&mut self, command: Command) -> bool {
        match command {
            Command::InputClaim {
                claim,
                ticket,
                command,
            } => {
                let previous = self.current_input_claim.replace(claim);
                let close = self.handle_command(*command);
                self.current_input_claim = previous;
                drop(ticket);
                return close;
            }
            Command::Admitted { permit, command } => {
                let previous = self.current_admission.replace(permit);
                let close = self.handle_command(*command);
                self.current_admission = previous;
                return close;
            }
            Command::OrderedInput {
                admission, input, ..
            } => {
                let _admission = admission;
                // A release can arrive after the loop selected this input.
                // Finish eligible earlier releases before encoding it, while
                // retaining this input's ticket so newer releases cannot pass.
                let ordinary = self.current_admission.take();
                for _ in 0..admission::CLEANUP_LIMIT {
                    let Some(cleanup) = self.published.take_cleanup_command(true) else {
                        break;
                    };
                    self.handle_command(cleanup);
                }
                self.current_admission = ordinary;
                return self.handle_command(*input);
            }
            Command::Interrupt(key) => {
                self.published.request_interrupt(key, None);
            }

            Command::ReadViewport {
                position,
                rows,
                share_rows,
                reply,
            } => {
                if self.visibility != Visibility::Visible {
                    // Nothing is captured until a reveal, so the read cannot
                    // wait for one. Hibernated or never shown, the published
                    // marker is the answer; hidden, the parser's screen is.
                    let mut base = self.published.snapshot.load_full();
                    let _ = reply.send(if self.visual.is_none() {
                        Ok(base)
                    } else {
                        let pruned = self.pruned_rows();
                        if base.scroll.pruned != pruned {
                            Arc::make_mut(&mut base).scroll.pruned = pruned;
                        }
                        let rows = rows.unwrap_or(base.rows);
                        self.viewport_anchors
                            .resolve(&mut self.terminal, &position, rows)
                            .and_then(|offset| {
                                visual::capture_viewport(
                                    &self.terminal,
                                    &base,
                                    offset,
                                    rows,
                                    self.minimum_contrast,
                                )
                            })
                            .map_err(|error| error.to_string())
                    });
                    return false;
                }
                self.viewport_reads.push(ViewportRead {
                    position,
                    rows,
                    share_rows,
                    reply,
                    _permit: self.current_admission.clone(),
                });
                if self.capture_dirty {
                    // This explicit next-frame request grants one capture
                    // credit. Waiting for its future ACK would deadlock.
                    self.published
                        .acknowledged_generation
                        .fetch_max(self.generation, Ordering::AcqRel);
                    self.capture_when_ready(true);
                }
                if !self.capture_dirty {
                    self.finish_viewport_reads();
                }
            }
            Command::ApplyAgentActivity {
                process,
                activity,
                title,
                reply,
                deadline,
            } => {
                let proposed = Some(activity.unwrap_or(crate::agent::Activity::new(
                    process.provider,
                    crate::agent::ActivityState::Unknown,
                )));
                let current_activity = *self
                    .published
                    .agent_activity
                    .lock()
                    .unwrap_or_else(|p| p.into_inner());
                // A provider that names conversations apart from titles
                // reports none for a new one, as after `/clear`.
                let unnamed = activity.is_some()
                    && title.is_none()
                    && !titles_name_conversations(process.provider);
                let unchanged = self.agent_process.as_ref() == Some(&*process)
                    && current_activity == proposed
                    && !(unnamed && self.published_conversation_title.is_some())
                    && title.as_ref().is_none_or(|title| {
                        self.agent_conversation_title
                            .as_deref()
                            .is_some_and(|current| current.chars().eq(title.chars().take(256)))
                    });
                // An unchanged sample has nothing to apply. Validate liveness
                // without walking launchers or reading environments; periodic
                // discovery still notices exec and refreshes hidden recovery.
                // Never use this shortcut to publish a changed activity/title.
                if unchanged
                    && std::time::Instant::now() < deadline
                    && self.foreground_group().is_some_and(|group| {
                        crate::model::agent_recovery::process_in_foreground(&process, group)
                            && self.foreground_group() == Some(group)
                    })
                {
                    let _ = reply.send(current_activity);
                    return false;
                }
                let current = self.observe_agent_process();
                let valid = std::time::Instant::now() < deadline && current == Some(&*process);
                let activity = if valid {
                    // Process identity is known even when the provider cannot
                    // report a state (for example, before its first message).
                    Some(activity.unwrap_or(crate::agent::Activity::new(
                        process.provider,
                        crate::agent::ActivityState::Unknown,
                    )))
                } else {
                    None
                };
                self.set_agent_activity(activity);
                if valid && (title.is_some() || unnamed) && self.set_conversation_title(title) {
                    // An agent that sets no title of its own is named by
                    // what its provider calls the conversation.
                    self.publish_fallback_title();
                }
                let _ = reply.send(
                    *self
                        .published
                        .agent_activity
                        .lock()
                        .unwrap_or_else(|error| error.into_inner()),
                );
            }
            Command::CloseChecked {
                allow_active,
                deadline,
                reply,
            } => match self.begin_checked_close(allow_active, deadline, true) {
                CheckedClose::Finished(outcome) => {
                    let close = outcome == super::super::ipc::TerminalCloseResult::Closed;
                    let _ = reply.send(outcome);
                    return close;
                }
                CheckedClose::AwaitNaturalExit => {
                    self.natural_close = Some(NaturalClose { deadline, reply });
                }
            },
            Command::AbandonExited { reply } => {
                let outcome = self.abandon_exited();
                let close = outcome == super::super::ipc::TerminalCloseResult::Closed;
                let _ = reply.send(outcome);
                return close;
            }
            Command::PrepareInputHandoff {
                token,
                resumed,
                reply,
            } => {
                self.input_handoff = Some(InputHandoff {
                    token: token.clone(),
                    resumed: Some(resumed),
                });
                let cancelled =
                    || InputHandoffRefusal::refused("Terminal input preparation was cancelled");
                let result = if !token.load(Ordering::Acquire) {
                    Err(cancelled())
                } else {
                    self.settle_viewport_reads_for_handoff();
                    self.input_drained_but_holds()
                        .map_err(InputHandoffRefusal::settling)
                        .and_then(|()| {
                            // A reply owed to the program settles once it
                            // reads; a reader that will not stop, or output
                            // nothing is reading, may not.
                            self.stop_reading().map_err(|error| {
                                if self.reply_pending() {
                                    InputHandoffRefusal::settling(error)
                                } else {
                                    InputHandoffRefusal::refused(error)
                                }
                            })
                        })
                        // `release_holds_for_handoff`, step by step: only a
                        // reply the stopped reader's last output owed the
                        // program can be pending first, which it settles by
                        // reading; a release that could not be sent stays.
                        .and_then(|()| {
                            self.input_drained_but_holds()
                                .map_err(InputHandoffRefusal::settling)
                        })
                        .and_then(|()| {
                            self.settle_holds_for_handoff();
                            self.input_drained_for_handoff()
                                .map_err(InputHandoffRefusal::refused)
                        })
                        .and_then(|()| {
                            token
                                .load(Ordering::Acquire)
                                .then_some(())
                                .ok_or_else(cancelled)
                        })
                };
                if result.is_err() {
                    token.store(false, Ordering::Release);
                    self.resume_cancelled_input_handoff();
                }
                let _ = reply.send(result);
            }
            Command::PrepareUpgrade(reply) => {
                self.settle_viewport_reads_for_handoff();
                // Holds are released when ownership actually moves, not here:
                // the update can still be declined.
                let result = self
                    .input_drained_but_holds()
                    .map_err(InputHandoffRefusal::settling)
                    .and_then(|()| {
                        self.inspect_close(
                            std::time::Instant::now() + std::time::Duration::from_secs(3),
                            true,
                        )
                        .map_err(InputHandoffRefusal::refused)
                    })
                    .and_then(|(active, family)| {
                        if family.has_unstoppable() {
                            return Err(InputHandoffRefusal::refused(
                                "Terminal runs a command as another user",
                            ));
                        }
                        self.checkpointable(active, |agent| family.only_agent_tree(agent))
                            .map_err(InputHandoffRefusal::refused)?;
                        Ok(UpgradeSnapshot {
                            hint: self.resume_hint.clone(),
                            size: self.current_size,
                            theme: self.theme.get(),
                            minimum_contrast: self.minimum_contrast,
                            active,
                            family,
                        })
                    });
                let _ = reply.send(result);
            }
            Command::PreviewUpgrade(reply) => {
                let _ = reply.send(self.preview_upgrade(
                    std::time::Instant::now() + std::time::Duration::from_secs(3),
                ));
            }
            Command::RunningPrograms(reply) => match self.running() {
                Ok(running) => {
                    let _ = reply.send(running);
                }
                Err(error) => tracing::debug!(%error, "what a terminal runs could not be read"),
            },
            Command::Carry { socket, reply } => {
                let carried = self.carry(&socket);
                let succeeded = carried.is_ok();
                let _ = reply.send(carried);
                return succeeded;
            }
            Command::PreserveForRestart(reply) => {
                if !self.holder.registered() {
                    if self.input_handoff.is_none() {
                        self.restart_reader_after_refusal();
                    }
                    let _ = reply.send(Err(
                        "legacy terminal has no persistent holder endpoint".into()
                    ));
                    return false;
                }
                self.settle_viewport_reads_for_handoff();
                let result = self
                    .input_drained_but_holds()
                    .and_then(|()| self.stop_reading())
                    .and_then(|()| self.release_holds_for_handoff());
                if let Err(error) = result {
                    if self.input_handoff.is_none() {
                        self.restart_reader_after_refusal();
                    }
                    let _ = reply.send(Err(error));
                    return false;
                }
                self.carried = true;
                self.published.freeze_typed();
                self.complete_input_handoff();
                drop(self.conversation_reports.take());
                self.holder.leave_for_successor();
                let _ = reply.send(Ok(()));
                return true;
            }
            Command::ObserveAgent(sender) => {
                self.refresh_resume_hint(true);
                let _ = sender.send(ForegroundObservation {
                    hint: self.resume_hint.clone(),
                    agent: self.agent_process.clone(),
                    reported_session: self.reported_session.clone(),
                });
            }
            Command::ObserveAgentProcess(sender) => {
                let process = self.observe_agent_process().cloned();
                let _ = sender.send(process);
            }
            Command::Input(bytes) => {
                self.write_user_input(&bytes, "write terminal input");
            }
            Command::Paste(text, origin) => self.paste(&text, origin),
            Command::Key(input) => self.encode_key(input),
            Command::Mouse(input) => self.encode_mouse(input),
            Command::OwedRelease(release) => self.write_owed_release(release),
            Command::Focus(focused) => {
                if focused {
                    self.refresh_resume_hint(true);
                }
                match self.terminal.mode(Mode::FOCUS_EVENT) {
                    Ok(true) => {}
                    Ok(false) => return false,
                    Err(error) => {
                        self.error("read focus-reporting mode", error.to_string());
                        return false;
                    }
                }
                let mut buffer = [0u8; 8];
                let event = if focused {
                    focus::Event::Gained
                } else {
                    focus::Event::Lost
                };
                match event.encode(&mut buffer) {
                    Ok(written) => {
                        self.write_pty(&buffer[..written], "write focus report");
                    }
                    Err(error) => self.error("encode focus report", error.to_string()),
                }
            }
            Command::Resize(size) => self.resize(size),
            Command::Scroll(scroll) => {
                self.terminal.scroll_viewport(match scroll {
                    ScrollCommand::Top => ScrollViewport::Top,
                    ScrollCommand::Bottom => ScrollViewport::Bottom,
                    ScrollCommand::Delta(delta) => ScrollViewport::Delta(delta),
                    ScrollCommand::Row(row) => ScrollViewport::Row(row),
                });
                if self.visibility == Visibility::Visible {
                    self.publish_snapshot(false);
                }
            }
            Command::SetTheme(theme, minimum_contrast) => {
                let previous = self.theme.get();
                let theme_changed = previous != theme;
                let contrast_changed = self.minimum_contrast != minimum_contrast;
                if theme_changed || contrast_changed {
                    self.viewport_cache.clear();
                    if theme_changed {
                        match apply_theme(&mut self.terminal, theme) {
                            Ok(()) => {
                                self.theme.set(theme);
                                self.minimum_contrast = minimum_contrast;
                                // A palette following the app's pane changes
                                // with the desktop's colors; only a change of
                                // tone is news to a program that asked.
                                if previous.palette().light != theme.palette().light
                                    && self
                                        .terminal
                                        .mode(Mode::COLOR_SCHEME_REPORT)
                                        .unwrap_or(false)
                                {
                                    let mut buffer = [0; 32];
                                    if let Ok(len) = theme_scheme(theme).encode_report(&mut buffer)
                                    {
                                        self.write_pty(
                                            &buffer[..len],
                                            "report terminal color scheme",
                                        );
                                    }
                                }
                                self.publish_snapshot(true);
                            }
                            Err(error) => self.error("set terminal theme", error.to_string()),
                        }
                    } else {
                        self.minimum_contrast = minimum_contrast;
                        self.publish_snapshot(true);
                    }
                }
            }
            Command::Search {
                owner,
                request,
                query,
                case_sensitive,
                latest,
            } => {
                match search::search(&self.terminal, &query, case_sensitive, || {
                    latest.load(Ordering::Acquire) != request
                        || self.published.shutdown_requested.load(Ordering::Acquire)
                }) {
                    Ok(Some((mut matches, truncated))) => {
                        let pruned = self.pruned_rows();
                        for found in &mut matches {
                            *found = found.after(pruned);
                        }
                        self.emit(TerminalEvent::SearchResults {
                            owner,
                            request,
                            query,
                            matches,
                            truncated,
                        });
                    }
                    Ok(None) => {}
                    Err(error) => self.error("search terminal", error.to_string()),
                }
            }
            Command::Hide => self.set_hidden(),
            Command::ClearScrollback => {
                if let Some(recorder) = &self.crash_history {
                    recorder.clear();
                }
                self.terminal.vt_write(b"\x1b[3J");
                self.record(b"\x1b[3J".to_vec());
                self.publish_snapshot(true);
            }
            Command::CopySelection { request, selection } => {
                let pruned = self.pruned_rows();
                let result = selection
                    .among_kept(pruned)
                    .ok_or_else(search::unavailable)
                    .and_then(|selection| search::selected_text(&self.terminal, selection));
                self.emit(TerminalEvent::ClipboardText { request, result });
            }
            Command::Reveal => self.reveal(),
            Command::Hibernate => self.hibernate_visuals(),
            Command::Restore { visible } => self.restore_visuals(visible),
            #[cfg(any(test, feature = "test-support"))]
            Command::Shutdown => return true,
        }
        false
    }

    pub(super) fn encode_key(&mut self, mut input: KeyInput) {
        match input.action {
            KeyAction::Tap if self.pending_input.has_key_owner(&input) => {
                // Keep the wheel repeat with the physical key's release obligation.
                input.action = KeyAction::Repeat;
            }
            KeyAction::Tap => {
                self.encode_key_tap(input);
                return;
            }
            KeyAction::Repeat if !self.pending_input.has_key_owner(&input) => {
                // Its earlier unsent down may have been canceled at a priority
                // boundary. A later accepted repeat establishes a fresh down.
                input.action = KeyAction::Press;
            }
            _ => {}
        }
        let mut release = input.clone();
        release.action = KeyAction::Release;
        release.text = None;
        let paired = match encode_key_input(&self.terminal, &mut self.key_encoder, release) {
            Ok(bytes) => !bytes.is_empty(),
            Err(error) => {
                self.error("encode key release", error.to_string());
                return;
            }
        };
        match encode_key_input(&self.terminal, &mut self.key_encoder, input.clone()) {
            Ok(encoded) => {
                self.flush_pty_input();
                let admitted = self.pending_input.admit_key(
                    &input,
                    &encoded,
                    paired,
                    self.current_admission.clone(),
                    self.current_input_claim.clone(),
                );
                if !admitted {
                    self.input_backpressure("write encoded key");
                }
                if admitted {
                    self.flush_pty_input();
                }
            }
            Err(error) => self.error("encode key", error.to_string()),
        }
    }

    pub(super) fn encode_key_tap(&mut self, mut input: KeyInput) {
        // Queue the entire tap in one packet so interruption cannot leave
        // an escaped press behind.
        let mut release = input.clone();
        release.action = KeyAction::Release;
        release.text = None;
        input.action = KeyAction::Press;
        let encoded = (|| -> Result<_, ghostty_vt::Error> {
            let mut bytes = encode_key_input(&self.terminal, &mut self.key_encoder, input)?;
            if !bytes.is_empty() {
                bytes.extend(encode_key_input(
                    &self.terminal,
                    &mut self.key_encoder,
                    release,
                )?);
            }
            Ok(bytes)
        })();
        let bytes = match encoded {
            Ok(bytes) => bytes,
            Err(error) => {
                self.error("encode key tap", error.to_string());
                return;
            }
        };
        self.flush_pty_input();
        if !self
            .pending_input
            .admit_packet(&bytes, self.current_admission.clone())
        {
            self.input_backpressure("write encoded key tap");
            return;
        }
        self.flush_pty_input();
    }

    /// Pastes the way Ghostty does: the view returns to the prompt the text is
    /// going to, and the text is framed for whichever paste mode the child
    /// is in at the moment it arrives.
    pub(super) fn paste(&mut self, text: &str, origin: PasteOrigin) {
        match encode_paste(&self.terminal, text, origin) {
            Ok(encoded) => {
                if encoded.is_empty() {
                    return;
                }
                self.terminal.scroll_viewport(ScrollViewport::Bottom);
                if self.visibility == Visibility::Visible {
                    self.publish_snapshot(false);
                }
                self.flush_pty_input();
                let bracketed = self.terminal.mode(Mode::BRACKETED_PASTE).unwrap_or(false);
                if !self.pending_input.admit_paste(
                    &encoded,
                    bracketed,
                    self.current_admission.clone(),
                ) {
                    self.input_backpressure("write terminal paste");
                    return;
                }
                self.flush_pty_input();
            }
            Err(error) => self.error("encode terminal paste", error.to_string()),
        }
    }

    pub(super) fn encode_mouse(&mut self, input: MouseInput) {
        match encode_mouse_input(&self.terminal, &mut self.mouse_encoder, &input) {
            Ok(encoded) => {
                self.flush_pty_input();
                if !self.pending_input.admit_mouse(
                    &input,
                    &encoded,
                    self.current_admission.clone(),
                    self.current_input_claim.clone(),
                ) {
                    self.input_backpressure("write encoded mouse event");
                    return;
                }
                self.flush_pty_input();
            }
            Err(error) => self.error("encode mouse event", error.to_string()),
        }
    }

    /// A release whose press an earlier daemon wrote has no owner here, and
    /// the program still holds the key or button down.
    pub(super) fn write_owed_release(&mut self, release: input_queue::Release) {
        match encode_release(
            &self.terminal,
            &mut self.key_encoder,
            &mut self.mouse_encoder,
            &release,
        ) {
            Ok(encoded) => {
                self.flush_pty_input();
                if !self
                    .pending_input
                    .admit_owed_release(&encoded, self.current_admission.clone())
                {
                    self.input_backpressure("write encoded release");
                    return;
                }
                self.flush_pty_input();
            }
            Err(error) => self.error("encode release", error.to_string()),
        }
    }

    pub(super) fn resize(&mut self, mut size: TerminalSize) {
        size.columns = size.columns.max(1);
        size.rows = size.rows.max(1);
        size.cell_width_px = size.cell_width_px.max(1);
        size.cell_height_px = size.cell_height_px.max(1);
        if size == self.applied_pty_size && size == self.applied_parser_size {
            return;
        }
        // Record only what actually took effect. A failed ioctl cached as the
        // current size would swallow every later identical request, including
        // the steady-state size the widget re-sends, and the child would keep
        // its old SIGWINCH dimensions for the rest of its life.
        if size != self.applied_pty_size {
            match self.master.resize(pty_size(size)) {
                Ok(()) => self.applied_pty_size = size,
                Err(error) => self.error("resize PTY", error.to_string()),
            }
        }
        if size != self.applied_parser_size {
            self.viewport_cache.clear();
            match self.terminal.resize(
                size.columns,
                size.rows,
                size.cell_width_px,
                size.cell_height_px,
            ) {
                Ok(()) => {
                    self.applied_parser_size = size;
                    if let Some(recorder) = &self.crash_history {
                        recorder.resize(size);
                    }
                    if let Some(transcript) = &self.transcript {
                        let _ = transcript.send_size(size);
                    }
                    // The parser ends an update when it resizes; the next one
                    // gets its own full hold.
                    self.synchronized_since = None;
                }
                Err(error) => {
                    if let Some(recorder) = &self.crash_history {
                        recorder.invalidate();
                    }
                    self.error("resize terminal", error.to_string());
                }
            }
        }
        self.current_size = size;
        // Rows trade places between the screen and the history here, so the
        // count must not wait for the next capture.
        self.pruned_rows();
        if self.visibility == Visibility::Visible {
            self.publish_snapshot(true);
        }
    }

    pub(super) fn apply_host_visibility(&mut self) {
        match self.published.host_visibility.take() {
            Some(Visibility::Visible) => self.reveal(),
            Some(Visibility::Hidden) => self.set_hidden(),
            Some(Visibility::Hibernated) => self.hibernate_visuals(),
            None => {}
        }
    }

    pub(super) fn set_hidden(&mut self) {
        self.viewport_cache.clear();
        self.visibility = Visibility::Hidden;
        self.published.stop_presenting();
        // Nothing is published while away, so there is no update to time.
        self.synchronized_since = None;
    }

    pub(super) fn reveal(&mut self) {
        self.published
            .acknowledged_generation
            .store(self.generation, Ordering::Release);
        if self.visual.is_none() {
            match VisualResources::new() {
                Ok(visual) => self.visual = Some(visual),
                Err(error) => {
                    self.error("restore render state", error.to_string());
                    return;
                }
            }
        }
        self.visibility = Visibility::Visible;
        // An update seen before the card went away must not count against one
        // in progress now: that one gets its own full hold.
        self.synchronized_since = None;
        // Observe promptly again: whatever ran in the background while this
        // card was away is what the user is now looking at.
        self.foreground_poll = FOREGROUND_POLL_MIN;
        self.published.visible.store(true, Ordering::Release);
        self.publish_snapshot(true);
    }

    pub(super) fn hibernate_visuals(&mut self) {
        self.viewport_cache.clear();
        self.visibility = Visibility::Hibernated;
        self.published.stop_presenting();
        self.synchronized_since = None;
        self.visual = None;
        self.generation = self.generation.saturating_add(1);
        self.published.detach(self.generation);
        // Render state is the small half. The parser's scrollback pool is tens
        // of MiB for a wide grid and, with `max_scrollback` fixed at
        // construction, is otherwise retained for as long as the card exists.
        //
        // libghostty-vt 0.2.1 exposes no way to lower that limit or drop the
        // history tail, and rebuilding the parser from the viewport is not an
        // option for a card that can be revealed again: its child is still
        // running, so modes, the alternate screen, cursor state and keyboard
        // and mouse protocol state would all be lost under a live TUI. A full
        // compression pass is the reclamation that keeps the contract - it
        // changes only the storage representation, never the logical
        // contents - and its one synchronous scan is affordable exactly here,
        // where nothing is waiting on a frame.
        match self.terminal.compress(CompressionMode::Full) {
            Ok(CompressionResult::Unsupported) => {
                self.scrollback_compression = None;
                tracing::debug!(
                    terminal_id = %self.terminal_id,
                    "scrollback reclamation is unavailable on this target"
                );
            }
            Ok(_) => {
                self.scrollback_compression =
                    scrollback_compression::IdleCompression::new(&self.terminal);
            }
            Err(error) => tracing::debug!(
                terminal_id = %self.terminal_id,
                %error,
                "hibernated terminal could not compress its scrollback"
            ),
        }
    }

    pub(super) fn compress_idle_scrollback(&mut self) {
        let result = self
            .scrollback_compression
            .as_mut()
            .and_then(|compression| compression.run_if_due(&mut self.terminal, Instant::now));
        match result {
            Some(Ok(CompressionResult::Unsupported)) => self.scrollback_compression = None,
            Some(Err(error)) => tracing::debug!(
                terminal_id = %self.terminal_id,
                %error,
                "idle terminal could not compress its scrollback"
            ),
            _ => {}
        }
    }

    pub(super) fn restore_visuals(&mut self, visible: bool) {
        if visible {
            self.reveal();
        } else {
            self.set_hidden();
        }
    }

    pub(super) fn publish_snapshot(&mut self, force: bool) {
        // Even a mutation outside the published viewport can change an
        // independent read without advancing the visible generation.
        self.viewport_cache.clear();
        self.mark_capture_dirty(force);
    }

    pub(super) fn mark_capture_dirty(&mut self, force: bool) {
        self.capture_dirty = true;
        self.force_capture |= force;
        self.capture_if_ready();
    }

    pub(super) fn capture_if_ready(&mut self) {
        self.capture_when_ready(true);
    }

    /// Publishes the grid if it changed and the consumer has returned credit.
    /// With `honor_synchronized_output`, an update in progress keeps the grid
    /// back whatever asked for it: a reveal or theme change mid-update would
    /// otherwise show the frame half drawn. A resize is never held, because
    /// the parser ends the update when it resizes.
    pub(super) fn capture_when_ready(&mut self, honor_synchronized_output: bool) {
        if !self.capture_dirty
            || self
                .published
                .acknowledged_generation
                .load(Ordering::Acquire)
                < self.generation
        {
            return;
        }
        if self.visibility != Visibility::Visible {
            return;
        }
        if honor_synchronized_output && self.synchronized_output_holds() {
            return;
        }
        let pruned = self.pruned_rows();
        let Some(visual) = self.visual.as_mut() else {
            return;
        };
        visual.set_pruned(pruned);
        let next_generation = self.generation.saturating_add(1);
        let activity = *self
            .published
            .activity
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        let capture_started =
            tracing::enabled!(target: "cagents::terminal_pipeline", tracing::Level::TRACE)
                .then(std::time::Instant::now);
        let captured = visual.capture(
            &self.terminal,
            next_generation,
            self.force_capture,
            activity,
            self.minimum_contrast,
        );
        if let Some(started) = capture_started {
            tracing::trace!(target: "cagents::terminal_pipeline", stage = "capture",
                terminal_id = %self.terminal_id, generation = next_generation,
                activity_sequence = activity.map_or(0, |fact| fact.sequence),
                published = matches!(&captured, Ok(Some(_))),
                elapsed_ns = started.elapsed().as_nanos() as u64);
        }
        match captured {
            Ok(Some(snapshot)) => {
                self.capture_dirty = false;
                self.force_capture = false;
                self.generation = next_generation;
                self.published.publish(snapshot);
            }
            Ok(None) => {
                self.capture_dirty = false;
                self.force_capture = false;
            }
            Err(error) => self.error("build terminal snapshot", error.to_string()),
        }
        self.finish_viewport_reads();
    }

    /// How many rows the history has dropped so far.
    fn pruned_rows(&mut self) -> u64 {
        match self.pruned_rows.measure(&self.terminal) {
            Ok(pruned) => pruned,
            Err(error) => {
                tracing::debug!(
                    terminal_id = %self.terminal_id,
                    %error,
                    "dropped scrollback rows could not be counted"
                );
                self.pruned_rows.last()
            }
        }
    }

    pub(super) fn finish_viewport_reads(&mut self) {
        if self.capture_dirty || self.viewport_reads.is_empty() {
            return;
        }
        let base = self.published.snapshot.load_full();
        let reuse_published = self
            .visual
            .as_ref()
            .is_some_and(|visual| visual.can_reuse_published_rows(&base, self.minimum_contrast));
        for request in std::mem::take(&mut self.viewport_reads) {
            let rows = request.rows.unwrap_or(base.rows);
            let result = self
                .viewport_anchors
                .resolve(&mut self.terminal, &request.position, rows)
                .and_then(|offset| {
                    self.viewport_cache.capture(
                        &self.terminal,
                        &base,
                        offset,
                        rows,
                        request.share_rows,
                        reuse_published,
                        self.minimum_contrast,
                    )
                });
            let _ = request
                .reply
                .send(result.map_err(|error| error.to_string()));
        }
    }

    /// Whether the child is inside a synchronized update that may still
    /// withhold its output, starting the update's hold on first sight.
    pub(super) fn synchronized_output_holds(&mut self) -> bool {
        let active = match self.terminal.mode(Mode::SYNC_OUTPUT) {
            Ok(active) => active,
            Err(error) => {
                self.error("read synchronized output mode", error.to_string());
                false
            }
        };
        if !active {
            self.synchronized_since = None;
            return false;
        }
        let since = *self
            .synchronized_since
            .get_or_insert_with(std::time::Instant::now);
        since.elapsed() < SYNCHRONIZED_OUTPUT_TIMEOUT
    }

    /// Times synchronized updates per read batch, whether or not the batch
    /// can publish. A capture samples the mode only when credit allows, so an
    /// update that ends and restarts inside one batch, or across batches while
    /// the consumer owes credit, would otherwise read as one long update and
    /// lose its hold to the timeout under sustained output.
    pub(super) fn observe_synchronized_output(&mut self, bytes: &[u8]) {
        const END: &[u8] = b"\x1b[?2026l";
        let ended = bytes.windows(END.len()).any(|window| window == END);
        // A read error is reported by the capture that consults the mode.
        let active = self.terminal.mode(Mode::SYNC_OUTPUT).unwrap_or(false);
        if ended || !active {
            self.synchronized_since = None;
        }
        // Nothing is published while away, so only a visible card times one.
        if active && self.visibility == Visibility::Visible {
            self.synchronized_since
                .get_or_insert_with(std::time::Instant::now);
        }
    }

    /// How long until the update holding back a dirty grid loses its hold.
    /// `None` once the hold has lapsed: from then on output and returned
    /// credit publish as usual, and a timer would only spin while the
    /// consumer still owes credit.
    pub(super) fn synchronized_release_after(&self) -> Option<Duration> {
        let since = self.synchronized_since.filter(|_| self.capture_dirty)?;
        SYNCHRONIZED_OUTPUT_TIMEOUT.checked_sub(since.elapsed())
    }

    pub(super) fn drain_effects(&mut self) {
        let effects = std::mem::take(&mut *self.effects.borrow_mut());
        let mut remaining = effects.ordered.into_iter();
        while let Some(effect) = remaining.next() {
            match effect {
                Effect::PtyWrite(bytes) => {
                    if let Err(bytes) = self.admit_pty_reply(bytes) {
                        if !self.reply_backpressured {
                            self.input_backpressure("write terminal response");
                            self.reply_backpressured = true;
                        }
                        let mut pending = self.effects.borrow_mut();
                        pending.push(Effect::PtyWrite(bytes));
                        for effect in remaining {
                            pending.push(effect);
                        }
                        return;
                    }
                }
                Effect::Bell => {
                    self.bell.pending = true;
                    self.publish_bell();
                }
                Effect::ClipboardWrite(clipboard, text) => {
                    self.program_copies.push(clipboard, text);
                    self.publish_program_copies();
                }
                Effect::WorkingDirectoryChanged => {
                    let raw = self.terminal.pwd().unwrap_or_default();
                    let path = working_directory_path(raw, crate::file_url::host_name);
                    if let Some(path) = path {
                        self.emit(TerminalEvent::WorkingDirectoryChanged(path));
                        self.publish_fallback_title();
                    }
                }
                Effect::Title(title) => {
                    // Titles coalesce per drain; the terminal holds the newest.
                    let raw = match self.terminal.title() {
                        Ok(current) => current.to_owned(),
                        Err(_) => title,
                    };
                    let provider = self.agent_provider;
                    let title = if provider == Some(crate::agent::Provider::Codex) {
                        crate::agent::codex_title_without_status(&raw)
                    } else {
                        &raw
                    };
                    let activity = provider.and_then(|provider| {
                        provider
                            .activity_from_title(title)
                            .map(|state| crate::agent::Activity::new(provider, state))
                    });
                    // What the title says apart from an agent's activity
                    // glyph. A change means a command started or ended, or an
                    // agent renamed its work, even while what shows stays
                    // the same; a spinner's next frame is no change.
                    let reported = match provider {
                        Some(provider) => agent_own_title(provider, &raw),
                        None => raw.clone(),
                    };
                    let reported_changed = self.reported_title != reported;
                    if reported_changed {
                        self.reported_title = reported;
                    }
                    // Only a change in what the title shows observes the
                    // foreground again: comparing it with activity the host
                    // reported instead walked /proc on every spinner frame
                    // whenever the two disagreed.
                    let activity_changed = self.title_activity != activity;
                    self.title_activity = activity;
                    if reported_changed || activity_changed {
                        self.refresh_resume_hint(true);
                    }
                    if reported_changed {
                        // A shell titles a command as it starts, which can be
                        // before the command holds the foreground, and an
                        // agent's title can change as it exits: look again
                        // soon rather than at the settled interval.
                        self.foreground_poll = FOREGROUND_POLL_MIN;
                    }
                    let observed = self.agent_provider.and_then(|provider| {
                        provider
                            .activity_from_title(title)
                            .map(|state| crate::agent::Activity::new(provider, state))
                    });
                    if self.agent_provider == Some(crate::agent::Provider::Omp) {
                        self.set_agent_activity(
                            self.agent_process
                                .as_ref()
                                .filter(|process| process.provider == crate::agent::Provider::Omp)
                                .and(observed),
                        );
                    }
                    // A title set once no agent runs is the shell's own,
                    // even one the agent left that the shell sets again.
                    let shell_titled =
                        self.agent_provider.is_none() && self.agent_left_title.take().is_some();
                    if reported_changed
                        || observed != activity
                        || self.agent_provider != provider
                        || shell_titled
                    {
                        let named = self
                            .agent_process
                            .as_ref()
                            .filter(|process| titles_name_conversations(process.provider))
                            .map(|process| {
                                let name = process
                                    .provider
                                    .conversation_title(title, &process.launch.working_directory)
                                    .map(str::to_owned);
                                // A placeholder after a name, as a new
                                // conversation starts, names none; a bare
                                // status keeps the name it qualifies.
                                let placeholder = name.is_none()
                                    && !agent_own_title(process.provider, &raw).is_empty();
                                (name, placeholder)
                            });
                        match named {
                            Some((Some(name), _)) => {
                                self.set_conversation_title(Some(name));
                            }
                            Some((None, true)) => self.agent_conversation_title = None,
                            _ => {}
                        }
                        // The observation may have found an agent arriving
                        // or leaving, which decides what the title names.
                        self.publish_title(Some(&raw));
                    }
                }
            }
        }
        self.reply_backpressured = false;
    }

    /// Names the pane again from the title the terminal holds, for a change
    /// in what decides it other than the title: the foreground command, its
    /// directory, or the agent running there and what its provider calls it.
    pub(super) fn publish_fallback_title(&mut self) {
        let reported = self.terminal.title().ok().map(str::to_owned);
        self.publish_title(reported.as_deref());
    }

    pub(super) fn publish_title(&mut self, reported: Option<&str>) {
        let reported = reported.filter(|title| !title.trim().is_empty());
        if self.agent_provider.is_some() {
            self.agent_left_title = reported.map(str::to_owned);
        }
        let Some(title) = self.composed_title(reported) else {
            return;
        };
        if title != self.display_title {
            self.display_title = title.clone();
            self.emit(TerminalEvent::TitleChanged(title));
        }
    }

    /// What the pane calls the terminal, given `reported`, the title it was
    /// last set. OSC titles win, except a shell's own that only says where
    /// it is: fish's default abbreviates the whole path, which reads as noise
    /// beside the checkout every pane row already names. Shells that publish
    /// no title, or only that one, are named by the foreground command,
    /// "command · directory", which the PTY owner's observation timer keeps
    /// current; so is one whose title an agent that exited left behind. An
    /// agent is named by the title it set, without its activity glyph; one
    /// that set none worth reading, as `agy` never does, by what its
    /// provider calls the conversation, then by its own command, so the
    /// shell's title from before it started does not outlive it.
    pub(super) fn composed_title(&self, reported: Option<&str>) -> Option<String> {
        let Some(process) = &self.agent_process else {
            let reported = reported.filter(|title| self.agent_left_title.as_deref() != Some(title));
            return self
                .foreground_title(reported)
                .or_else(|| reported.map(str::to_owned));
        };
        let provider = process.provider;
        let directory = &process.launch.working_directory;
        let own = reported
            .map(|title| agent_own_title(provider, title))
            .filter(|own| {
                !own.is_empty() && !title_locates_only(own, directory, HOME_DIRECTORY.as_deref())
            });
        if own.is_some()
            && reported.is_some_and(|title| provider.terminal_title(title, directory).is_some())
        {
            return own;
        }
        if let Some(name) = &self.agent_conversation_title {
            return Some(name.clone());
        }
        // Named for the agent rather than the foreground group's leader,
        // which can be a wrapper such as `node`.
        Some(own.unwrap_or_else(|| {
            let command = provider.programs().next().unwrap_or(provider.label());
            crate::names::process_title(command, directory)
        }))
    }

    /// "command · directory" for the foreground group, unless `reported`,
    /// the shell's own title, says more than where the group is.
    pub(super) fn foreground_title(&self, reported: Option<&str>) -> Option<String> {
        // Only a title holding a path can say where a shell is; any other
        // costs no /proc read.
        if reported.is_some_and(|title| !title.contains(['/', '~'])) {
            return None;
        }
        let group = self.foreground_group();
        let (mut process, mut directory) = foreground_process(group, &self.launch);
        let current = self.foreground_group();
        if current != group {
            // The group moved while it was read: read the one holding it now.
            (process, directory) = foreground_process(current, &self.launch);
        }
        if reported
            .is_some_and(|title| !title_locates_only(title, &directory, HOME_DIRECTORY.as_deref()))
        {
            return None;
        }
        Some(crate::names::process_title(&process, &directory))
    }

    pub(super) fn publish_bell(&mut self) {
        if self.bell.pending && self.bell.take_ready(std::time::Instant::now()) {
            self.emit(TerminalEvent::Bell);
        }
    }

    pub(super) fn publish_program_copies(&mut self) {
        for (clipboard, text) in self.program_copies.take_ready(Instant::now()) {
            self.emit(TerminalEvent::ClipboardWrite { clipboard, text });
        }
    }

    /// Stops reading the terminal, takes in everything already read, and
    /// detaches its holder with the screen that output drew. A terminal that
    /// cannot be detached is read again; one whose reader would not stop is
    /// left to that reader.
    pub(super) fn carry(&mut self, socket: &std::path::Path) -> Result<Carried, String> {
        self.settle_viewport_reads_for_handoff();
        let result = (|| {
            self.input_drained_but_holds()?;
            self.refresh_resume_hint(true);
            self.stop_reading()?;
            self.release_holds_for_handoff()?;
            // Formatting can leave the parser in the primary screen, when an
            // unfinished sequence rules out a copy, even if the holder then
            // refuses to detach.
            self.viewport_cache.clear();
            let screen = carry::screen(&mut self.terminal, holder::MAX_SCREEN)?;
            if let Some(reports) = &mut self.conversation_reports {
                reports.suspend();
            }
            // The next daemon reads the record as soon as the holder is free.
            self.published.freeze_typed();
            if let Err(error) = self
                .holder
                .detach(socket, &screen, Some(self.applied_parser_size))
            {
                self.published.thaw_typed();
                if let Some(reports) = &mut self.conversation_reports {
                    reports.resume();
                }
                return Err(error);
            }
            self.carried = true;
            self.complete_input_handoff();
            Ok(Carried {
                size: self.current_size,
                theme: self.theme.get(),
                minimum_contrast: self.minimum_contrast,
                hint: self.resume_hint.clone(),
            })
        })();
        if result.is_err() && self.input_handoff.is_none() {
            self.restart_reader_after_refusal();
        }
        result
    }

    /// Restore the same lossless reader ordering. Its existing bounded output
    /// channel remains the sole owner of all unread batches; never replace
    /// that receiver before the stopped reader is joined and it is drained.
    pub(super) fn restart_reader(&mut self) -> Result<bool, String> {
        if let Some(reader) = &self.reader {
            if !reader.stopping() {
                return Ok(true);
            }
            if matches!(reader.done.try_recv(), Err(TryRecvError::Empty)) {
                return Ok(false);
            }
            self.reader.take();
        }
        self.drain_effects();
        if self.reply_pending() {
            return Ok(false);
        }
        // The stopped reader can no longer extend this fixed batch.
        for _ in 0..self.pty_rx.len() {
            match self.pty_rx.try_recv() {
                Ok(PtyMessage::Bytes(bytes)) => self.process_output(bytes),
                Ok(PtyMessage::Eof | PtyMessage::Error(_)) => {}
                Err(_) => break,
            }
            if self.reply_pending() {
                return Ok(false);
            }
        }
        let reader = Reader::start(
            &self.master,
            self.pty_capacity,
            Vec::new(),
            self.crash_history
                .as_ref()
                .map(|recorder| Arc::clone(recorder.history())),
        )?;
        self.reader = Some(reader.task);
        self.pty_rx = reader.output;
        self.pty_eof = false;
        Ok(true)
    }

    pub(super) fn restart_reader_after_refusal(&mut self) {
        self.reader_restart_pending = true;
        let _ = self.resume_reader_after_refusal();
    }

    pub(super) fn resume_reader_after_refusal(&mut self) -> bool {
        if !self.reader_restart_pending || self.input_handoff.is_some() {
            return false;
        }
        match self.restart_reader() {
            Ok(true) => {
                self.reader_restart_pending = false;
                let mut order = self
                    .published
                    .input_order
                    .lock()
                    .unwrap_or_else(|p| p.into_inner());
                if order.prepared_input.is_none() {
                    order.handoff = false;
                    order.cleanup_sealed = false;
                }
                true
            }
            Ok(false) => false,
            Err(error) => {
                self.reader_restart_pending = false;
                self.error("resume reading terminal", error);
                false
            }
        }
    }

    pub(super) fn resume_cancelled_input_handoff(&mut self) -> bool {
        let Some(cut) = &self.input_handoff else {
            return false;
        };
        if cut.token.load(Ordering::Acquire) {
            return false;
        }
        match self.restart_reader() {
            Ok(true) => {}
            Ok(false) => return false,
            Err(error) => {
                if let Some(reply) = self
                    .input_handoff
                    .as_mut()
                    .and_then(|cut| cut.resumed.take())
                {
                    let _ = reply.send(Err(error));
                }
                return false;
            }
        }
        let cut = self.input_handoff.take().expect("matching cancelled cut");
        let mut order = self
            .published
            .input_order
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        if order
            .prepared_input
            .as_ref()
            .is_some_and(|token| Arc::ptr_eq(token, &cut.token))
        {
            order.prepared_input = None;
            order.handoff = false;
            order.cleanup_sealed = false;
        }
        drop(order);
        if let Some(reply) = cut.resumed {
            let _ = reply.send(Ok(()));
        }
        true
    }

    pub(super) fn complete_input_handoff(&mut self) {
        if let Some(cut) = self.input_handoff.take() {
            let mut order = self
                .published
                .input_order
                .lock()
                .unwrap_or_else(|p| p.into_inner());
            if order
                .prepared_input
                .as_ref()
                .is_some_and(|token| Arc::ptr_eq(token, &cut.token))
            {
                order.prepared_input = None;
            }
            drop(order);
            if let Some(reply) = cut.resumed {
                let _ = reply.send(Ok(()));
            }
        }
    }

    /// Stops the reader and takes in everything it read. A reader that will
    /// not stop may still read, which leaves the terminal to it.
    pub(super) fn stop_reading(&mut self) -> Result<(), String> {
        if self.reply_pending() {
            return Err("Terminal reply is still pending; reader cut remains unconfirmed".into());
        }
        let Some(reader) = &mut self.reader else {
            return if self.pty_rx.is_empty() {
                Ok(())
            } else {
                Err("Terminal output is still pending; reader cut remains unconfirmed".into())
            };
        };
        reader.stop();
        let done = reader.done.clone();
        let deadline = std::time::Instant::now() + READER_SHUTDOWN_GRACE;
        let mut reading = true;
        while reading {
            if self.reply_pending() {
                return Err(
                    "Terminal reply is still pending; reader cut remains unconfirmed".into(),
                );
            }
            crossbeam_channel::select! {
                recv(self.pty_rx) -> message => match message {
                    Ok(PtyMessage::Bytes(bytes)) => self.process_output(bytes),
                    // Nothing more to read; the holder has the rest.
                    Ok(PtyMessage::Eof | PtyMessage::Error(_)) | Err(_) => reading = false,
                },
                recv(done) -> _ => reading = false,
                default(deadline.saturating_duration_since(std::time::Instant::now())) => {
                    // The reader may yet read: handing the terminal over now
                    // could lose or reorder its output.
                    return Err("the terminal's reader did not stop".into());
                }
            }
        }
        // EOF and output channel disconnection do not by themselves prove
        // the descriptor has been released by the reactor.
        if matches!(done.recv_deadline(deadline), Err(RecvTimeoutError::Timeout)) {
            return Err("the terminal's reader did not stop".into());
        }
        self.reader.take();
        while !self.reply_pending() {
            match self.pty_rx.try_recv() {
                Ok(PtyMessage::Bytes(bytes)) => self.process_output(bytes),
                Ok(PtyMessage::Eof | PtyMessage::Error(_)) => {}
                Err(_) => break,
            }
        }
        if self.reply_pending() {
            return Err("Terminal reply is still pending; reader cut remains unconfirmed".into());
        }
        Ok(())
    }

    /// The last step before ownership moves, once the reader has stopped and
    /// nothing but held input is left. A key or button its view pressed and
    /// never released, typically because a shortcut, a workspace switch or a
    /// closed window moved focus first, would otherwise hold the terminal back
    /// from every handoff for the rest of its life: only that view's release
    /// clears it, and no later owner can deliver that. So the child is sent
    /// the release it is owed now, and a press it never saw is forgotten.
    /// Settling only after everything else has drained keeps a release from
    /// overtaking earlier input. A handoff can still fail after this, as a
    /// detach can; the child then has its key up early, and the view's own
    /// release finds nothing left to release.
    pub(super) fn release_holds_for_handoff(&mut self) -> Result<(), String> {
        self.input_drained_but_holds()?;
        self.settle_holds_for_handoff();
        self.input_drained_for_handoff()
    }

    pub(super) fn settle_holds_for_handoff(&mut self) {
        let terminal = &self.terminal;
        let key_encoder = &mut self.key_encoder;
        let mouse_encoder = &mut self.mouse_encoder;
        self.pending_input.settle_holds(|release| {
            encode_release(terminal, key_encoder, mouse_encoder, release)
                .inspect_err(|error| {
                    tracing::warn!(%error, "Could not encode a held input's release for a handoff");
                })
                .ok()
        });
        self.flush_pty_input();
    }

    /// A viewport read waits for the next complete frame, which a handoff may
    /// never draw here. The daemon admits a snapshot only while its read is
    /// queued, so a read queued just before a handoff can still be waiting
    /// here, inside a synchronized update, when ownership starts to change.
    /// Draw the frame now, inside a synchronized update if need be, and refuse
    /// any read that still cannot be answered; a read changes nothing a
    /// handoff must preserve.
    pub(super) fn settle_viewport_reads_for_handoff(&mut self) {
        if self.viewport_reads.is_empty() {
            return;
        }
        self.capture_when_ready(false);
        self.finish_viewport_reads();
        for request in std::mem::take(&mut self.viewport_reads) {
            let _ = request.reply.send(Err(
                "Terminal ownership is changing; read its screen again".into(),
            ));
        }
    }

    pub(super) fn input_drained_for_handoff(&self) -> Result<(), String> {
        self.input_drained(true)
    }

    /// Everything but held input, which `release_holds_for_handoff` settles.
    pub(super) fn input_drained_but_holds(&self) -> Result<(), String> {
        self.input_drained(false)
    }

    pub(super) fn input_drained(&self, holds: bool) -> Result<(), String> {
        let pending = match self.input_settling(holds) {
            // A pending read of the screen is checked before control, as it
            // always was.
            None | Some(InputSettling::Control) if !self.viewport_reads.is_empty() => {
                "a read of its screen is still pending"
            }
            None => return Ok(()),
            Some(InputSettling::Input) => {
                "input it was sent is still pending, unread by the program in it"
            }
            Some(InputSettling::Reply) => "a reply to the program in it is still pending",
            Some(InputSettling::HeldInput) => {
                "a key or button it was sent is still pending release"
            }
            Some(InputSettling::Control) => "input or control sent to it is still pending",
        };
        Err(format!(
            "{} cannot be checkpointed: {pending}",
            self.handoff_name()
        ))
    }

    /// Publishes what an update would wait for here, for
    /// [`TerminalHandle::input_settling`]. Preparing a handoff releases held
    /// input first, so only input that release would leave pending counts;
    /// a command carried across an interrupt is input not handled yet.
    pub(super) fn publish_input_settling(&self, carried: bool) {
        let settling = self
            .accepted_input_settling(false)
            .or(carried.then_some(InputSettling::Control));
        self.published.input_settling.store(
            settling.map_or(InputSettling::SETTLED, InputSettling::published),
            Ordering::Release,
        );
    }

    /// What [`Self::input_drained`] refuses a handoff for, but for pending
    /// reads of the screen, which a handoff ends itself.
    pub(super) fn input_settling(&self, holds: bool) -> Option<InputSettling> {
        self.accepted_input_settling(holds)
            .or_else(|| (!self.commands.is_empty()).then_some(InputSettling::Control))
    }

    /// [`Self::input_settling`] for what the worker has taken: not commands
    /// still queued, which it takes in moments and which a handoff, under
    /// the daemon's exclusive control, finds empty of anything clients sent.
    /// Screen reads a window keeps making would otherwise look like input.
    pub(super) fn accepted_input_settling(&self, holds: bool) -> Option<InputSettling> {
        if !self.pending_input.is_empty() {
            Some(InputSettling::Input)
        } else if self.reply_pending() {
            Some(InputSettling::Reply)
        } else if holds && self.pending_input.has_held_input() {
            Some(InputSettling::HeldInput)
        } else if !self
            .published
            .cleanup_commands
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .is_empty()
            || !self.retained_commands.is_empty()
        {
            Some(InputSettling::Control)
        } else {
            None
        }
    }

    /// The terminal as its tab names it, for a refusal the reader must act
    /// on. The program in it chose that title, so only a short, visible part
    /// of it is quoted: spacing becomes a space, and controls, invisible
    /// format characters and the bidirectional controls that could reorder
    /// the refusal around it are dropped.
    pub(super) fn handoff_name(&self) -> String {
        const LIMIT: usize = 48;
        let visible: String = self
            .display_title
            .chars()
            .map(|c| if c.is_whitespace() { ' ' } else { c })
            .filter(|&c| !c.is_control() && !is_invisible_format(c))
            .collect();
        let visible = visible.trim();
        if visible.is_empty() {
            return "A terminal".into();
        }
        let mut name: String = visible.chars().take(LIMIT).collect();
        if visible.chars().nth(LIMIT).is_some() {
            name.push('\u{2026}');
        }
        format!("Terminal \u{201c}{name}\u{201d}")
    }

    pub(super) fn checked_close(
        &mut self,
        allow_active: bool,
        deadline: std::time::Instant,
    ) -> super::super::ipc::TerminalCloseResult {
        match self.begin_checked_close(allow_active, deadline, false) {
            CheckedClose::Finished(result) => result,
            CheckedClose::AwaitNaturalExit => unreachable!("startup close cannot defer its reader"),
        }
    }

    pub(super) fn refuse_natural_close(&mut self) {
        if let Some(close) = self.natural_close.take() {
            if self.child.exited_within(Duration::ZERO).unwrap_or(false) {
                self.published.root_exited.store(true, Ordering::Release);
            }
            self.published
                .input_order
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .handoff = false;
            let processes = close_processes::inspect_session_processes(
                self.child.pid(),
                Instant::now() + Duration::from_secs(1),
            );
            let _ = close
                .reply
                .send(super::super::ipc::TerminalCloseResult::Unconfirmed {
                    reason: "Terminal process cleanup remains unconfirmed".into(),
                    processes,
                });
        }
    }

    /// Explicitly retires a terminal whose root already exited without
    /// signalling any unproved lingering processes. Refuses (`Active`) if the
    /// root is still running.
    fn abandon_exited(&mut self) -> super::super::ipc::TerminalCloseResult {
        use super::super::ipc::TerminalCloseResult;
        if !self.child.exited_within(Duration::ZERO).unwrap_or(false) {
            return TerminalCloseResult::Active;
        }
        {
            let mut order = self
                .published
                .input_order
                .lock()
                .unwrap_or_else(|p| p.into_inner());
            if order.handoff && !order.cleanup_sealed {
                return TerminalCloseResult::Unknown(
                    "Terminal ownership is already changing".into(),
                );
            }
            order.handoff = true;
            order.cleanup_sealed = true;
        }
        self.checked_close_started = true;
        self.checked_shutdown = true;
        self.holder.prove_cleanup();
        TerminalCloseResult::Closed
    }

    pub(super) fn begin_checked_close(
        &mut self,
        allow_active: bool,
        deadline: Instant,
        allow_natural_exit: bool,
    ) -> CheckedClose {
        use super::super::ipc::TerminalCloseResult;

        if Instant::now() >= deadline {
            return CheckedClose::Finished(TerminalCloseResult::Unknown(
                "Close inspection expired; stopped processes were released".into(),
            ));
        }

        // Fence new input at the shared admission lock. Reserved cleanup can
        // still balance a prior owned press while inspection is reversible;
        // it is sealed too before any destructive process signal. No mutex is
        // held during /proc inspection or process cleanup.
        let natural_exit = {
            let mut order = self
                .published
                .input_order
                .lock()
                .unwrap_or_else(|p| p.into_inner());
            if order.handoff && !order.cleanup_sealed {
                return CheckedClose::Finished(TerminalCloseResult::Unknown(
                    "Terminal ownership is already changing".into(),
                ));
            }
            order.handoff = true;
            // A previous partial destructive close must retain its original
            // family proof; root exit alone cannot replace that obligation.
            allow_natural_exit && !order.cleanup_sealed && !self.checked_close_started
        };
        // A root that exited can leave jobs running on the terminal, which
        // keep it open (#7761). Those are its work: Close asks about them, as
        // it would were the root still running, and stops them once allowed.
        // Without them, the terminal ends by itself.
        let root_exited = self.child.exited_within(Duration::ZERO).unwrap_or(false);
        if root_exited {
            self.published.root_exited.store(true, Ordering::Release);
        }
        let inspection = match root_exited.then(|| self.capture_after_root_exit(deadline)) {
            Some(Some(family)) if family.has_jobs() => Ok((true, family)),
            _ if natural_exit && root_exited => return CheckedClose::AwaitNaturalExit,
            _ => self.inspect_close(deadline, false),
        };
        #[cfg(any(test, feature = "test-support"))]
        if let Some((inspected, resume)) =
            self.published.close_inspection_gate.lock().unwrap().take()
        {
            inspected.send(deadline).unwrap();
            resume.recv_timeout(Duration::from_secs(5)).unwrap();
        }
        let outcome = match inspection {
            Ok((true, family)) if !allow_active => {
                // Thaw the inspected family before restoring input admission.
                drop(family);
                TerminalCloseResult::Active
            }
            Err(_) if natural_exit && self.child.exited_within(Duration::ZERO).unwrap_or(false) => {
                self.published.root_exited.store(true, Ordering::Release);
                return CheckedClose::AwaitNaturalExit;
            }
            Err(detail) => TerminalCloseResult::Unknown(detail),
            Ok((_, mut family)) => {
                // Once kill is attempted, an error cannot prove the original
                // family is intact. Seal even reserved cleanup admission at
                // the same lock before the first destructive process signal.
                self.published
                    .input_order
                    .lock()
                    .unwrap_or_else(|p| p.into_inner())
                    .cleanup_sealed = true;
                self.checked_close_started = true;
                let left = family
                    .kill(deadline)
                    .and_then(|()| family.left_running(deadline));
                return CheckedClose::Finished(match left {
                    Ok(processes) if processes.is_empty() => {
                        self.checked_shutdown = true;
                        self.holder.prove_cleanup();
                        TerminalCloseResult::Closed
                    }
                    Ok(processes) => {
                        // The root is gone and all else was killed, so this is
                        // now a terminal whose root exited and left jobs. Its
                        // cleanup waits for their pins.
                        if self
                            .child
                            .exited_within(
                                deadline
                                    .saturating_duration_since(Instant::now())
                                    .min(Duration::from_millis(50)),
                            )
                            .unwrap_or(false)
                        {
                            self.published.root_exited.store(true, Ordering::Release);
                        }
                        self.child.record_awaited_jobs(family.pinned_jobs());
                        self.checked_close_started = false;
                        let mut order = self
                            .published
                            .input_order
                            .lock()
                            .unwrap_or_else(|p| p.into_inner());
                        order.cleanup_sealed = false;
                        order.handoff = false;
                        TerminalCloseResult::Unconfirmed {
                            reason: close_processes::left_reason(&processes),
                            processes,
                        }
                    }
                    Err(detail) => TerminalCloseResult::Unknown(detail),
                });
            }
        };
        self.published
            .input_order
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .handoff = false;
        CheckedClose::Finished(outcome)
    }

    /// What is left of the family of a root that has exited, stopped, when
    /// its holder's tree or pre-exit pinned members can tell.
    fn capture_after_root_exit(&self, deadline: Instant) -> Option<FrozenFamily> {
        let pinned = self.child.pinned_family_snapshot();
        let fallback;
        let root = match self.child_identity.as_ref() {
            Some(root) => root,
            None => {
                fallback = self.child.exited_root_identity()?;
                &fallback
            }
        };
        FrozenFamily::capture_after_root_exit(root, &pinned, deadline)
            .inspect_err(|error| tracing::debug!(%error, "exited root's family not captured"))
            .ok()
            .flatten()
    }

    /// Whether the terminal is doing anything, and its process family. A
    /// handoff passes `holds_settle`: a hold it carries is released as
    /// ownership moves, and one it does not carry ends with its process, so
    /// none of them is activity. A close delivers no release, so a hold the
    /// program saw still counts.
    pub(super) fn inspect_close(
        &self,
        deadline: std::time::Instant,
        holds_settle: bool,
    ) -> Result<(bool, FrozenFamily), String> {
        let root = self
            .child_identity
            .as_ref()
            .ok_or("Child identity unavailable")?;
        let family = FrozenFamily::capture(root, deadline)?;
        self.child.record_pinned_family(family.pinned_jobs());
        let active = self.active(root, family.has_jobs(), holds_settle)?;
        Ok((active, family))
    }

    /// Whether the terminal is doing anything, given whether its family has
    /// `jobs` besides its root. See [`Self::inspect_close`].
    pub(super) fn active(
        &self,
        root: &RootIdentity,
        jobs: bool,
        holds_settle: bool,
    ) -> Result<bool, String> {
        Ok(self.active_processes(root, jobs)?
            || !self.pending_input.is_empty()
            || !holds_settle && self.pending_input.owes_release()
            || !self.commands.is_empty()
            || !self.retained_commands.is_empty()
            || self.published.interrupt_requested.load(Ordering::Acquire)
            || !self
                .published
                .cleanup_commands
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .is_empty())
    }

    pub(super) fn active_processes(&self, root: &RootIdentity, jobs: bool) -> Result<bool, String> {
        let foreground = self
            .foreground_group()
            .ok_or("Foreground process group unavailable")?;
        // Process-only policy deliberately permits terminating shell builtins.
        // The original executable check still prevents an exec'd agent or
        // command from inheriting an idle shell's authority.
        let idle_shell = self.launch.is_interactive_shell() && root.original_executable();
        Ok(jobs || foreground != root.process.group || !idle_shell)
    }

    /// What the terminal runs, read without stopping anything.
    fn running(&self) -> Result<close_processes::Running, String> {
        let root = self
            .child_identity
            .as_ref()
            .ok_or("Child identity unavailable")?;
        let deadline = Instant::now() + Duration::from_secs(1);
        let family = match self.child.exited_within(Duration::ZERO) {
            Ok(true) => close_processes::left_by(root, &self.child.pinned_family_snapshot()),
            _ => ObservedFamily::observe(root, deadline)?.members().to_vec(),
        };
        Ok(close_processes::Running {
            family,
            typed_in: self.launch.is_interactive_shell(),
            foreground: self.foreground_group(),
        })
    }

    /// What preparing an update would find, read without stopping anything.
    pub(super) fn preview_upgrade(
        &mut self,
        deadline: std::time::Instant,
    ) -> Result<UpgradePreview, String> {
        let root = self
            .child_identity
            .as_ref()
            .ok_or("Child identity unavailable")?;
        let family = ObservedFamily::observe(root, deadline)?;
        // Input and queued controls settle before the upgrade cut. Review
        // the processes and their restart requirements independently.
        let active = self.active_processes(root, family.has_jobs())?;
        let refusal = self
            .checkpointable(active, |agent| family.only_agent_tree(agent))
            .err();
        Ok(UpgradePreview {
            hint: self.resume_hint.clone(),
            active,
            // Refreshing the hint adopted the agent it found.
            agent: self.agent_process.clone(),
            refusal,
            family,
        })
    }

    /// Refreshes the resume hint, then refuses a terminal whose exact
    /// conversation would be resumed without the jobs it runs beside its
    /// agent, as an update checkpoint would.
    pub(super) fn checkpointable(
        &mut self,
        active: bool,
        only_agent_tree: impl Fn(libc::pid_t) -> bool,
    ) -> Result<(), String> {
        self.refresh_resume_hint(true);
        if active
            && self
                .resume_hint
                .as_deref()
                .and_then(crate::model::agent_recovery::recipe_from_hint)
                .is_some()
            && !self
                .agent_process
                .as_ref()
                .is_some_and(|process| only_agent_tree(process.pid))
        {
            return Err(
                "Terminal also owns unrelated background jobs that cannot be checkpointed".into(),
            );
        }
        Ok(())
    }

    pub(super) fn foreground_group(&self) -> Option<libc::pid_t> {
        #[cfg(target_os = "linux")]
        {
            // SAFETY: this worker owns the live master descriptor.
            let group = unsafe { libc::tcgetpgrp(self.master.as_raw_fd()) };
            (group > 0).then_some(group)
        }
        #[cfg(target_os = "macos")]
        self.child.foreground_group(&self.master)
    }

    pub(super) fn observe_agent_process(&mut self) -> Option<&AgentProcess> {
        let group = self.foreground_group();
        let process = if self.agent_exited {
            None
        } else {
            group
                .and_then(crate::model::agent_recovery::foreground_agent)
                // A group that moved mid-walk invalidates what the walk saw.
                .filter(|_| self.foreground_group() == group)
        };
        self.adopt_agent_process(process);
        self.agent_process.as_ref()
    }

    pub(super) fn adopt_agent_process(&mut self, process: Option<AgentProcess>) {
        let changed = process != self.agent_process;
        if changed {
            // Before the activity edge: whoever hears of an agent reads its
            // process here.
            *self
                .published
                .agent_process
                .lock()
                .unwrap_or_else(|p| p.into_inner()) = process.clone();
        }
        if process.is_none() || changed {
            self.set_agent_activity(process.as_ref().map(|process| {
                crate::agent::Activity::new(process.provider, crate::agent::ActivityState::Unknown)
            }));
        }
        if changed {
            // A conversation's name belongs to the agent that reported it.
            self.agent_conversation_title = None;
        }
        self.agent_process = process.clone();
        if changed
            && process.as_ref().is_some_and(|process| {
                self.published_conversation_agent != Some(process.identity())
            })
        {
            self.set_conversation_title(None);
        }
        let waiting_ended = self.prove_waiting_agent_exit();
        if (changed || waiting_ended)
            && let Some(observer) = self.published.agent_observer.get()
        {
            observer();
        }
    }

    pub(super) fn prove_waiting_agent_exit(&self) -> bool {
        let watched = *self
            .published
            .waiting_agent
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        let waiting = match watched {
            Some(WaitingAgent::Watching(process)) => process,
            // A full/unavailable broker can retry on the existing PTY
            // cadence, without another kernel probe or a separate timer.
            Some(WaitingAgent::Exited(_)) => return true,
            None => return false,
        };
        if self.agent_process.as_ref().map(AgentProcess::identity) == Some(waiting)
            || !waiting.has_exited()
        {
            return false;
        }
        let mut watched = self
            .published
            .waiting_agent
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        if matches!(*watched, Some(WaitingAgent::Watching(current)) if current == waiting) {
            *watched = Some(WaitingAgent::Exited(waiting));
            return true;
        }
        false
    }

    /// Timer-driven observation. The descent is only worth its cost while the
    /// foreground group is moving, so an unchanged group backs the interval
    /// off. It must still be sampled: `exec claude` or a child without shell job
    /// control can become an agent without changing the foreground group.
    ///
    /// A hidden terminal is still observed, at the longest interval: its saved
    /// resume hint is what recovery relies on when the daemon goes away, and
    /// an agent can `/resume` or `/clear` into another conversation without
    /// ever leaving the foreground or drawing a title anyone sees.
    pub(super) fn observe_foreground(&mut self) {
        self.last_foreground_observation = std::time::Instant::now();
        if self.agent_exited {
            // Nothing here can change again, so let the timer settle to its
            // longest interval rather than waking for the rest of its life.
            self.foreground_poll = FOREGROUND_POLL_MAX;
            return;
        }
        if self.foreground_group() == self.resume_foreground {
            self.foreground_poll = (self.foreground_poll * 2).min(FOREGROUND_POLL_MAX);
        }
        self.refresh_resume_hint(true);
        self.record_foreground_pins();
        self.publish_fallback_title();
        if self.visibility != Visibility::Visible {
            self.foreground_poll = FOREGROUND_POLL_MAX;
        }
    }

    pub(super) fn refresh_resume_hint(&mut self, force: bool) {
        let foreground = self.foreground_group();
        if !force && self.resume_foreground == foreground {
            return;
        }
        self.last_foreground_observation = std::time::Instant::now();
        if self.resume_foreground != foreground {
            // The group moved: observe promptly again until it settles.
            self.foreground_poll = FOREGROUND_POLL_MIN;
        }
        self.resume_foreground = foreground;
        // One descent answers both questions. Resolving them separately meant
        // two full /proc walks - stat, cmdline, cwd, environ and children per
        // node - for a single observation.
        let reports = self
            .conversation_reports
            .as_ref()
            .map(conversation_reports::Reports::latest);
        let observation = if self.agent_exited {
            None
        } else {
            foreground
                .map(|group| {
                    crate::model::agent_recovery::foreground_observation(
                        group,
                        &self.launch,
                        reports.as_deref().unwrap_or_default(),
                    )
                })
                // A group that moved mid-walk invalidates what the walk saw.
                .filter(|_| self.foreground_group() == foreground)
        };
        let (observation, source, no_agent) = observation.unwrap_or_default();
        let ForegroundObservation {
            hint,
            agent,
            reported_session,
        } = observation;
        self.reported_session = reported_session;
        self.adopt_agent_process(agent);
        self.agent_provider = self.agent_process.as_ref().map(|process| process.provider);
        {
            let mut last_agent = self
                .published
                .last_agent
                .lock()
                .unwrap_or_else(|p| p.into_inner());
            if no_agent {
                last_agent.none_runs();
            }
            last_agent.look(
                self.agent_process.as_ref().map(AgentProcess::identity),
                hint.as_deref().zip(source),
            );
        }
        // An exiting root stops being recognizable before its exit is
        // reported. Finding no agent then is the end of the conversation last
        // observed, not the agent leaving it for another, so it stays the one
        // this terminal ran. Read after the walk: a root that wasn't exiting
        // here was still whole when the walk read it.
        let ended = self.agent_exited || self.root_exiting();
        self.adopt_resume_hint(hint, source, ended);
    }

    /// Takes what a look found of the agent's conversation. One the agent is
    /// known to have left means it is still in the one last named, also after a
    /// look that found none: without a hint, recovery would run the command
    /// that opened the first.
    pub(super) fn adopt_resume_hint(
        &mut self,
        hint: Option<String>,
        source: Option<crate::model::agent_recovery::HintSource>,
        ended: bool,
    ) {
        let left = source.is_some_and(|source| {
            super::last_agent::names_a_conversation_it_left(
                self.last_named
                    .as_ref()
                    .map(|(hint, process)| (hint.as_str(), process)),
                hint.as_deref(),
                source,
            )
        });
        let hint = if left {
            self.last_named.as_ref().map(|(hint, _)| hint.clone())
        } else {
            hint
        };
        if let Some((hint, source)) = hint.as_ref().zip(source) {
            self.last_named = Some((hint.clone(), source.process));
        }
        if hint != self.resume_hint && !(ended && hint.is_none()) {
            self.resume_hint = hint.clone();
            self.emit(TerminalEvent::ResumeHintChanged(hint));
        }
    }

    /// Whether the root is exiting or has exited, reported or not.
    fn root_exiting(&self) -> bool {
        self.foreground_group().is_none()
            || !self.child.unreaped()
            || self
                .child_identity
                .as_ref()
                .is_some_and(close_processes::RootIdentity::exiting)
    }

    /// Keeps live pins of the current foreground job group while the root is
    /// still unreaped, so a close after root exit without a subreaper tree
    /// retains exact signal authority over jobs observed while the root ran.
    fn record_foreground_pins(&self) {
        self.child.prune_exited_pins();
        let Some(root) = self.child_identity.as_ref() else {
            return;
        };
        let Some(group) = self.resume_foreground else {
            return;
        };
        if group == root.process.pid
            || self.child.pinned_family_full()
            || self.child.has_live_pin_in_group(group)
            || !self.child.unreaped()
        {
            return;
        }
        let deadline = std::time::Instant::now() + Duration::from_millis(250);
        let pinned = close_processes::pin_foreground_group(root, group, deadline);
        self.child.record_pinned_family(pinned);
    }

    pub(super) fn set_agent_activity(&self, activity: Option<crate::agent::Activity>) {
        self.published.set_agent_activity(activity);
    }

    /// Records what the provider calls the agent's conversation, and
    /// whether that renamed it here; the caller names the pane again.
    pub(super) fn set_conversation_title(&mut self, title: Option<String>) -> bool {
        let title = title.map(|title| title.chars().take(256).collect::<String>());
        if self.published_conversation_title != title {
            self.published_conversation_title.clone_from(&title);
            self.published_conversation_agent =
                self.agent_process.as_ref().map(AgentProcess::identity);
            // An empty title withdraws the previous name without suggesting
            // a replacement channel title to attached windows.
            self.emit(TerminalEvent::ConversationTitleChanged(
                title.clone().unwrap_or_default(),
            ));
        }
        if self.agent_conversation_title == title {
            return false;
        }
        self.agent_conversation_title = title;
        true
    }

    pub(super) fn reply_pending(&self) -> bool {
        !self.effects.borrow().ordered.is_empty()
    }

    pub(super) fn admit_pty_reply(&mut self, bytes: Vec<u8>) -> Result<(), Vec<u8>> {
        self.flush_pty_input();
        let Some(storage) = self.published.input_storage.reserve(bytes.len(), 1) else {
            return Err(bytes);
        };
        let permit = Some(admission::Permit::generated(storage));
        if !self.pending_input.admit_bytes(&bytes, false, permit) {
            return Err(bytes);
        }
        // A fatal/partial OS write is not an admission failure: its original
        // remaining frame is already owned by PendingInput, never replay it.
        self.flush_pty_input();
        Ok(())
    }

    pub(super) fn write_pty(&mut self, bytes: &[u8], operation: &'static str) -> bool {
        self.write_bytes(bytes, operation, false)
    }

    pub(super) fn write_user_input(&mut self, bytes: &[u8], operation: &'static str) -> bool {
        self.write_bytes(bytes, operation, true)
    }

    pub(super) fn input_backpressure(&self, operation: &'static str) {
        self.input_notice(operation, format!(
            "Terminal is not reading input; {} KiB pending. Some input may already have been sent. Ctrl+C cancels input that has not been sent.",
            self.pending_input.len().div_ceil(1024),
        ));
    }

    pub(super) fn write_bytes(
        &mut self,
        bytes: &[u8],
        operation: &'static str,
        user: bool,
    ) -> bool {
        self.flush_pty_input();
        if bytes.is_empty() {
            return !self.writer_failed;
        }
        let permit = if self
            .current_admission
            .as_ref()
            .is_some_and(|permit| permit.has_storage())
        {
            self.current_admission.clone()
        } else {
            let Some(storage) = self.published.input_storage.reserve(bytes.len(), 1) else {
                self.input_backpressure(operation);
                return false;
            };
            Some(admission::Permit::generated(storage))
        };
        if !self.pending_input.admit_bytes(bytes, user, permit) {
            self.input_backpressure(operation);
            return false;
        }
        self.flush_pty_input()
    }

    pub(super) fn flush_pty_input(&mut self) -> bool {
        if self.natural_close.is_some() {
            // Parser replies can reach here while final output drains. Keep
            // older admitted user input fenced too until close settles.
            return false;
        }
        if self.writer_failed {
            return false;
        }
        let mut budget = PTY_BATCH_LIMIT;
        #[cfg(any(test, feature = "test-support"))]
        if let Some(limit) = self.test_write_budget {
            budget = limit;
        }
        let mut made_progress = false;
        while !self.pending_input.is_empty() && budget > 0 {
            let chunk = self.pending_input.front_chunk(budget, made_progress);
            if chunk.is_empty() {
                break;
            }
            let mut ready = libc::pollfd {
                fd: self.writer.as_raw_fd(),
                events: libc::POLLOUT,
                revents: 0,
            };
            if unsafe { libc::poll(&mut ready, 1, 0) } <= 0
                || ready.revents & (libc::POLLOUT | libc::POLLERR | libc::POLLHUP) == 0
            {
                break;
            }
            self.pending_input.writing();
            match self.writer.write(chunk) {
                Ok(0) => {
                    self.writer_failed = true;
                    self.published.writer_failed.store(true, Ordering::Release);
                    self.error(
                        "write terminal input",
                        "PTY write returned zero bytes".into(),
                    );
                    return false;
                }
                Ok(written) => {
                    self.pending_input.consume(written);
                    budget -= written;
                    made_progress = true;
                }
                Err(error) => {
                    self.pending_input.wrote_nothing();
                    match error.kind() {
                        std::io::ErrorKind::Interrupted => continue,
                        std::io::ErrorKind::WouldBlock => break,
                        _ => {
                            self.writer_failed = true;
                            self.published.writer_failed.store(true, Ordering::Release);
                            self.error("write terminal input", error.to_string());
                            return false;
                        }
                    }
                }
            }
        }
        true
    }

    #[cfg(test)]
    pub(super) fn interrupt_input(&mut self) -> u64 {
        self.interrupt_input_with_carried(&mut None)
    }

    /// `carried` is the loop's own next command, dropped if it is older input.
    pub(super) fn interrupt_input_with_carried(&mut self, carried: &mut Option<Command>) -> u64 {
        let (boundary, mut key, interrupt_claim, _interrupt_ticket, typed) = {
            let mut order = self
                .published
                .input_order
                .lock()
                .unwrap_or_else(|p| p.into_inner());
            self.published
                .interrupt_requested
                .store(false, Ordering::Release);
            (
                order.generation,
                order.interrupt_key.take(),
                order.interrupt_claim.take(),
                order.interrupt_ticket.take(),
                order.interrupt_typed.take(),
            )
        };
        if let Some(input) = &mut key
            && input.action == KeyAction::Repeat
            && !self.pending_input.has_key_owner(input)
        {
            input.action = KeyAction::Press;
        }
        let interrupt_key = key.clone();
        let encoded = match key {
            Some(key) => match encode_key_input(&self.terminal, &mut self.key_encoder, key) {
                Ok(encoded) => encoded,
                Err(error) => {
                    self.error("encode interrupt", error.to_string());
                    return boundary;
                }
            },
            None => vec![3],
        };
        let can_flush_kernel = self.pending_input.can_flush_kernel();
        let pending_before_cancel = self.pending_input.len();
        self.pending_input.cancel();
        // All of it goes before the interrupt is sent: what is still there
        // when this daemon dies would be typed after it.
        let older = carried.take_if(|command| is_cancelable_input_before(command, boundary));
        let mut discarded_unsent =
            self.pending_input.len() < pending_before_cancel || older.is_some();
        drop(older);
        self.retained_commands.retain(|command| {
            let keep = !is_cancelable_input_before(command, boundary);
            discarded_unsent |= !keep;
            keep
        });
        // A producer may keep filling the bounded inbox. Drain only the
        // commands present at this boundary so cancellation itself is bounded.
        for _ in 0..self.commands.len() {
            let Ok(command) = self.commands.try_recv() else {
                break;
            };
            if is_cancelable_input_before(&command, boundary) {
                discarded_unsent = true;
            } else {
                self.retained_commands.push_back(command);
            }
        }
        let mut attributes: libc::termios = unsafe { std::mem::zeroed() };
        // The master exposes its exact slave's line discipline. POLLOUT only
        // describes the flip queue: even a writable master can have a full
        // slave input buffer that strands a conventional interrupt byte.
        let conventional_interrupt =
            unsafe { libc::tcgetattr(self.writer.as_raw_fd(), &mut attributes) } == 0
                && attributes.c_lflag & libc::ISIG != 0
                && encoded.len() == 1
                && encoded[0] != 0
                && encoded[0] == attributes.c_cc[libc::VINTR];
        if can_flush_kernel {
            self.cancel_kernel_input();
        } else if discarded_unsent && !self.kernel_preservation_warned {
            self.kernel_preservation_warned = true;
            // A started protocol frame is deliberately preserved, not a
            // failed transport. Keep activity and the attachment live while
            // the original endings/releases remain ordered before new input.
            // Only canceled input is worth saying: with nothing discarded,
            // the interrupt did what the reader asked and nothing was lost.
            self.input_notice(
                "cancel terminal input",
                "Unsent input was canceled. Previously sent input was preserved.".into(),
            );
        }
        // The flush above may discard only the old cancelable kernel input.
        // Retry original blocked replies AFTER that flush, before a newer
        // interrupt frame can overtake them. Never flush these new replies.
        self.drain_effects();
        // Finish older owned releases before encoding a newly requested
        // interrupt press. A release of this not-yet-encoded interrupt waits
        // on its queued-press ticket and cannot run ahead of its own down.
        for _ in 0..admission::CLEANUP_LIMIT {
            let Some(command) = self.published.take_cleanup_command(true) else {
                break;
            };
            self.handle_command(command);
        }
        let _admitted = if conventional_interrupt {
            // Settled once it's sent, as it is dropped after this.
            if let Some(typed) = &typed {
                typed.writing(0, 1);
            }
            // Reply and cleanup sends above may have started a protocol
            // frame since the original cancellation decision.
            self.signal_interrupt(!can_flush_kernel || !self.pending_input.can_flush_kernel())
        } else if let Some(input) = interrupt_key {
            let mut release = input.clone();
            release.action = KeyAction::Release;
            release.text = None;
            let paired = encode_key_input(&self.terminal, &mut self.key_encoder, release)
                .is_ok_and(|bytes| !bytes.is_empty());
            let admission = if typed.is_some() {
                Some(self.published.priority_permit.numbered(typed))
            } else {
                self.current_admission.clone()
            };
            let admitted = self.pending_input.admit_key(
                &input,
                &encoded,
                paired,
                admission,
                interrupt_claim.clone(),
            );
            if !admitted {
                self.input_backpressure("interrupt terminal");
            }
            admitted && self.flush_pty_input()
        } else {
            let previous = self
                .current_admission
                .replace(self.published.priority_permit.numbered(typed));
            let admitted = self.write_user_input(&encoded, "interrupt terminal");
            self.current_admission = previous;
            admitted
        };
        boundary
    }

    pub(super) fn signal_interrupt(&self, preserve_kernel: bool) -> bool {
        #[cfg(target_os = "macos")]
        if preserve_kernel {
            // Darwin TIOCSIG can flush both tty queues. In particular, a
            // bracketed paste must never lose the opener it already sent.
            return match self.interrupt_foreground_without_flushing() {
                Ok(()) => true,
                Err(message) => {
                    self.input_notice("interrupt terminal", message);
                    false
                }
            };
        }
        #[cfg(target_os = "linux")]
        let _ = preserve_kernel;
        #[cfg(target_os = "linux")]
        let request = libc::TIOCSIG;
        #[cfg(target_os = "macos")]
        let request = libc::c_ulong::from(libc::TIOCSIG);
        // SAFETY: the live master targets its bound tty and TIOCSIG takes
        // the signal number by value.
        let result = unsafe { libc::ioctl(self.writer.as_raw_fd(), request, libc::SIGINT) };
        if result < 0 {
            self.error(
                "interrupt terminal",
                std::io::Error::last_os_error().to_string(),
            );
        }
        result >= 0
    }

    #[cfg(target_os = "macos")]
    pub(super) fn interrupt_foreground_without_flushing(&self) -> Result<(), String> {
        use crate::process::{group_members, table};

        // PROC_FLAG_CONTROLT from <sys/proc_info.h>. The tty driver also
        // skips group members that have given up their controlling tty.
        const CONTROLLING_TTY: u32 = 0x80;
        const MAX_GROUP_MEMBERS: usize = 256;
        let deadline = Instant::now() + Duration::from_millis(250);
        let within_budget = || {
            (Instant::now() < deadline)
                .then_some(())
                .ok_or("The foreground interrupt exceeded its process inspection budget")
        };
        let group = self
            .foreground_group()
            .ok_or("Cannot identify the terminal's foreground job")?;
        let session = self.child.pid();
        let matching_epoch = |pid| -> Result<Option<u64>, String> {
            let record = match table::record(pid) {
                Ok(record) => record,
                Err(error)
                    if error.kind() == std::io::ErrorKind::NotFound
                        || error.raw_os_error() == Some(libc::ESRCH) =>
                {
                    return Ok(None);
                }
                Err(error) => return Err(error.to_string()),
            };
            if record.bsd.pbsi_status == libc::SZOMB || record.bsd.pbsi_flags & CONTROLLING_TTY == 0
            {
                return Ok(None);
            }
            if record.bsd.pbsi_pgid != group as u32 || record.session != Some(session) {
                return Err(
                    "The terminal's foreground job changed before it could be interrupted".into(),
                );
            }
            record
                .start
                .map(Some)
                .ok_or_else(|| "Cannot verify a foreground process's identity".into())
        };
        let members = group_members(group as u32).map_err(|error| error.to_string())?;
        if members.len() > MAX_GROUP_MEMBERS {
            return Err("The foreground group is too large to interrupt without flushing".into());
        }
        let mut targets = Vec::new();
        for pid in members {
            within_budget()?;
            if let Some(start) = matching_epoch(pid)? {
                match crate::pinned_process::PinnedProcess::open_live_started(pid as u32, start) {
                    Ok(pin) => targets.push((pid, start, pin)),
                    Err(error) if error.kind() == std::io::ErrorKind::NotFound => continue,
                    Err(error) => return Err(error.to_string()),
                }
            }
        }
        // A numeric group cannot authorize a broadcast. Only captured
        // members that still belong to the exact held tty receive SIGINT.
        // Older Darwin releases have no public atomic pin-to-signal call.
        // Recheck membership and the pin as close to delivery as possible.
        let mut delivered = false;
        for (pid, start, pin) in targets {
            within_budget()?;
            if self.foreground_group() != Some(group) {
                return Err(
                    "The terminal's foreground job changed before the interrupt finished".into(),
                );
            }
            if matching_epoch(pid)? == Some(start) {
                within_budget()?;
                delivered |= pin
                    .signal(libc::SIGINT)
                    .map_err(|error| error.to_string())?;
            }
        }
        if !delivered {
            return Err("No verified foreground process could be interrupted".into());
        }
        Ok(())
    }

    #[cfg(target_os = "linux")]
    pub(super) fn cancel_kernel_input(&self) {
        use std::os::fd::{FromRawFd, OwnedFd};

        // The peer ioctl opens this exact slave without a reusable path or a
        // controlling-terminal change. Flushing TCIFLUSH on the master would
        // discard child output; flushing the peer discards canceled input.
        let peer = unsafe {
            libc::ioctl(
                self.writer.as_raw_fd(),
                libc::TIOCGPTPEER,
                libc::O_RDWR | libc::O_NOCTTY | libc::O_CLOEXEC | libc::O_NONBLOCK,
            )
        };
        if peer < 0 {
            self.error(
                "cancel terminal input",
                std::io::Error::last_os_error().to_string(),
            );
            return;
        }
        // SAFETY: the successful ioctl returned a fresh owned descriptor.
        let peer = unsafe { OwnedFd::from_raw_fd(peer) };
        if unsafe { libc::tcflush(peer.as_raw_fd(), libc::TCIFLUSH) } < 0 {
            self.error(
                "cancel terminal input",
                std::io::Error::last_os_error().to_string(),
            );
        }
    }

    /// XNU's master and slave share one tty, whose input queue is the
    /// slave's, so flushing input through the master discards exactly what
    /// the child has not read and leaves its output alone.
    #[cfg(target_os = "macos")]
    pub(super) fn cancel_kernel_input(&self) {
        // SAFETY: tcflush takes the live master descriptor and a scalar.
        if unsafe { libc::tcflush(self.writer.as_raw_fd(), libc::TCIFLUSH) } < 0 {
            self.error(
                "cancel terminal input",
                std::io::Error::last_os_error().to_string(),
            );
        }
    }

    pub(super) fn emit(&self, event: TerminalEvent) {
        self.published.emit_event(&self.events, event);
    }

    pub(super) fn error(&self, operation: &'static str, message: String) {
        self.set_agent_activity(None);
        self.emit(TerminalEvent::Error { operation, message });
    }

    pub(super) fn input_notice(&self, operation: &'static str, message: String) {
        self.emit(TerminalEvent::InputNotice { operation, message });
    }
}
