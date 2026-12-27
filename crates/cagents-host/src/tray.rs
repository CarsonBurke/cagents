//! The daemon's status item: a StatusNotifierItem on Linux. macOS has none
//! yet; a menu-bar item belongs to the signed application bundle, which can
//! host AppKit, while the daemon stays free of Objective-C so that it can
//! fork safely.

/// Hosted agents by what they are doing, for the tray's status lines.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct AgentTally {
    pub working: usize,
    pub waiting: usize,
    /// Those a usage limit stops.
    pub limited: usize,
}

impl AgentTally {
    /// "2 agents working · 1 waiting for you · 1 out of usage", or `None`
    /// when there is nothing to tell.
    #[cfg_attr(target_os = "macos", allow(dead_code))]
    fn summary(self) -> Option<String> {
        let mut summary = String::new();
        for (count, what) in [
            (self.working, "working"),
            (self.waiting, "waiting for you"),
            (self.limited, "out of usage"),
        ] {
            if count == 0 {
                continue;
            }
            // The first count says of what they all are.
            let (separator, noun) = match (summary.is_empty(), count) {
                (false, _) => (" · ", ""),
                (true, 1) => ("", " agent"),
                (true, _) => ("", " agents"),
            };
            summary.push_str(&format!("{separator}{count}{noun} {what}"));
        }
        (!summary.is_empty()).then_some(summary)
    }
}

#[cfg(target_os = "linux")]
mod service {
    use std::{
        os::unix::process::CommandExt,
        process::{Command, Output, Stdio},
        sync::{Arc, LazyLock},
        thread::{self, JoinHandle},
        time::{Duration, Instant},
    };

    use ksni::{TrayMethods, menu::StandardItem};
    use tokio::sync::{Notify, mpsc, oneshot};

    use super::AgentTally;
    use crate::{
        control::{
            ControlClient, ControlError, STOP_REFUSED_BUSY, StopReport, shutdown_outcome_summary,
        },
        instance,
        terminal_ipc::{ShutdownOutcome, daemon_socket_path},
    };

    /// How long an action's result stays in place of the live status.
    const RESULT_TTL: Duration = Duration::from_secs(6);
    /// A failure stays long enough to be found on a later look at the menu.
    const FAILURE_TTL: Duration = Duration::from_secs(60);

    /// How often to count again while an agent is out of usage: its limit ends
    /// with time, which nothing announces.
    const LIMIT_RECHECK: Duration = Duration::from_secs(60);

    /// What a finished tray action reports.
    type ActionResult = Result<String, String>;

    /// An action's result, shown in place of the live status until `until`.
    struct Outcome {
        text: String,
        until: Instant,
    }

    static ICON: LazyLock<ksni::Icon> = LazyLock::new(|| {
        let mut image = image::load_from_memory_with_format(
            include_bytes!("../../../packaging/dev.cagents.Cagents.png"),
            image::ImageFormat::Png,
        )
        .expect("embedded tray icon must be a valid PNG")
        .into_rgba8();
        if instance::IS_DEVELOPMENT {
            // The development and installed daemons can run together. Mark the
            // development icon so the two tray actions remain easy to tell apart.
            let (width, height) = image.dimensions();
            let radius = (width.min(height) / 8) as i32;
            let center = (width as i32 - radius - 4, height as i32 - radius - 4);
            for (x, y, pixel) in image.enumerate_pixels_mut() {
                let distance = (x as i32 - center.0).pow(2) + (y as i32 - center.1).pow(2);
                if distance <= radius.pow(2) {
                    *pixel = if distance > (radius - 3).pow(2) {
                        image::Rgba([255, 255, 255, 255])
                    } else {
                        image::Rgba([241, 139, 36, 255])
                    };
                }
            }
        }
        let (width, height) = image.dimensions();
        let mut data = image.into_raw();
        for pixel in data.chunks_exact_mut(4) {
            pixel.rotate_right(1);
        }
        ksni::Icon {
            width: width as i32,
            height: height as i32,
            data,
        }
    });

    struct DaemonTray {
        /// The action in flight, described; actions are refused meanwhile.
        pending: Option<String>,
        outcome: Option<Outcome>,
        tally: AgentTally,
        updates: mpsc::UnboundedSender<ActionResult>,
    }

    impl DaemonTray {
        fn new(updates: mpsc::UnboundedSender<ActionResult>) -> Self {
            Self {
                pending: None,
                outcome: None,
                tally: AgentTally::default(),
                updates,
            }
        }

        fn run_action(&mut self, stop: bool) {
            if self.pending.is_some() {
                return;
            }
            self.outcome = None;
            self.pending = Some(if stop {
                "Checking for open terminals…".into()
            } else {
                format!("Opening {}…", instance::APPLICATION_NAME)
            });
            let updates = self.updates.clone();
            if let Err(error) = thread::Builder::new()
                .name("cagents-tray-action".into())
                .spawn(move || {
                    let result = if stop {
                        stop_from_tray()
                    } else {
                        open_from_tray()
                    };
                    let _ = updates.send(result);
                })
            {
                self.pending = None;
                self.finish(
                    Err(format!("Could not start the action: {error}")),
                    Instant::now(),
                );
            }
        }

        /// Shows a finished action's result until it goes stale.
        fn finish(&mut self, result: ActionResult, now: Instant) -> Duration {
            self.pending = None;
            let (text, ttl) = match result {
                Ok(text) => (text, RESULT_TTL),
                Err(text) => (text, FAILURE_TTL),
            };
            self.outcome = Some(Outcome {
                text,
                until: now + ttl,
            });
            ttl
        }

        /// Drops a result that has been shown for long enough.
        fn expire(&mut self, now: Instant) {
            if self
                .outcome
                .as_ref()
                .is_some_and(|outcome| now >= outcome.until)
            {
                self.outcome = None;
            }
        }

        /// The first menu line: an action in flight, its result while it is
        /// fresh, and otherwise that the daemon is running.
        fn status(&self) -> String {
            if let Some(pending) = &self.pending {
                return pending.clone();
            }
            match &self.outcome {
                Some(outcome) => outcome.text.clone(),
                None => "Background service running".into(),
            }
        }

        /// The tooltip reads like the menu's header: the status, so a fresh
        /// failure is not hidden behind busy agents, then the agent counts.
        fn tool_tip_description(&self) -> String {
            match self.tally.summary() {
                Some(agents) => format!("{}\n{agents}", self.status()),
                None => self.status(),
            }
        }
    }

    fn open_from_tray() -> ActionResult {
        run_child("cagents", &["ui".into()])
            .map(|_| format!("Opened {}", instance::APPLICATION_NAME))
            .map_err(|error| format!("Could not open {}: {error}", instance::APPLICATION_NAME))
    }

    fn run_child(name: &str, arguments: &[String]) -> Result<String, String> {
        let output = spawn_child(name, arguments)?;
        child_outcome(output.status.success(), &output.stdout, &output.stderr)
    }

    fn spawn_child(name: &str, arguments: &[String]) -> Result<Output, String> {
        let mut executable =
            crate::process::current_executable().map_err(|error| error.to_string())?;
        executable.set_file_name(format!("{name}{}", std::env::consts::EXE_SUFFIX));
        Command::new(&executable)
            .args(arguments)
            .stdin(Stdio::null())
            // The tray lives in the daemon, which inherits the launcher
            // handshake flag from whichever `cagents ui` started it. Left set,
            // the child appends a startup-protocol line to the stdout this
            // function shows the user as the shutdown result.
            .env_remove(instance::UI_LAUNCH_HANDSHAKE_ENV)
            .env_remove(instance::UI_LAUNCH_RECOVERY_PROGRESS_ENV)
            .env(instance::UI_LAUNCH_FROM_APP_ENV, "1")
            .process_group(0)
            .output()
            .map_err(|error| {
                format!("could not launch {name}: {error}; no confirmation was performed")
            })
    }

    fn child_outcome(success: bool, stdout: &[u8], stderr: &[u8]) -> Result<String, String> {
        let stdout = String::from_utf8_lossy(stdout);
        let stderr = String::from_utf8_lossy(stderr);
        if !success {
            // Both streams can carry a distinct failure; welded together they
            // read as one nonsensical sentence.
            let detail = [stdout.trim(), stderr.trim()]
                .into_iter()
                .filter(|part| !part.is_empty())
                .collect::<Vec<_>>()
                .join("; ");
            let detail = if detail.is_empty() {
                "no output".to_owned()
            } else {
                detail
            };
            return Err(detail);
        }
        Ok(stdout.trim().into())
    }

    fn stop_failed(error: impl std::fmt::Display) -> String {
        format!("Could not stop the background service: {error}")
    }

    /// What the tray says when the daemon refused a stop or its count. A busy
    /// daemon refused before doing anything, so asking again is all that is
    /// needed; anything else failed.
    fn stop_refused(error: ControlError) -> String {
        if error.is_daemon_busy() {
            STOP_REFUSED_BUSY.to_owned()
        } else {
            stop_failed(error.reason())
        }
    }

    fn stop_from_tray() -> ActionResult {
        let socket = daemon_socket_path().map_err(stop_failed)?;
        let mut client = ControlClient::connect(&socket).map_err(stop_failed)?;
        match client
            .shutdown_with_policy(true, None)
            .map_err(stop_refused)?
        {
            // Stopping would close terminals or interrupt agents, which only
            // the counted confirmation may do.
            ShutdownOutcome::EmptyRequired { .. }
            | ShutdownOutcome::ConfirmationRequired { .. } => {}
            outcome => return stop_result(&outcome),
        }
        let preflight = client.shutdown_preflight().map_err(stop_refused)?;
        let capability = serde_json::to_string(&preflight.capability).map_err(stop_failed)?;
        let output = spawn_child(
            "cagents-ui",
            &[crate::instance::CONFIRM_DAEMON_STOP_MODE.into(), capability],
        )
        .map_err(stop_failed)?;
        confirmation_outcome(output.status.success(), &output.stdout, &output.stderr)
    }

    /// The dialog's report decides the outcome whatever its exit status: a
    /// refused stop exits unsuccessfully but still reports why. Its streams
    /// are only shown when it reported nothing, so stderr noise cannot bury
    /// the report.
    fn confirmation_outcome(success: bool, stdout: &[u8], stderr: &[u8]) -> ActionResult {
        let report = String::from_utf8_lossy(stdout);
        if !success && stop_report(&report).is_none() {
            let detail = child_outcome(false, stdout, stderr)
                .err()
                .unwrap_or_default();
            return Err(stop_failed(detail));
        }
        confirmation_result(&report)
    }

    /// The last JSON report line, whatever else a misbehaving child printed
    /// around it.
    fn stop_report(stdout: &str) -> Option<StopReport> {
        stdout
            .lines()
            .rev()
            .find_map(|line| serde_json::from_str::<StopReport>(line.trim()).ok())
    }

    fn stop_result(outcome: &ShutdownOutcome) -> ActionResult {
        let summary = shutdown_outcome_summary(outcome);
        match outcome {
            ShutdownOutcome::Accepted { .. } | ShutdownOutcome::AlreadyShuttingDown => Ok(summary),
            _ => Err(summary),
        }
    }

    /// Words the confirmation dialog's report; its last JSON line is the
    /// outcome, whatever else a misbehaving child printed around it.
    fn confirmation_result(stdout: &str) -> ActionResult {
        match stop_report(stdout) {
            Some(StopReport::Cancelled) => Ok("Stop cancelled; nothing was closed".into()),
            Some(StopReport::Finished { outcome }) => stop_result(&outcome),
            Some(StopReport::Failed { error }) => Err(stop_failed(error)),
            // A crashed or mismatched dialog must not read as a stop.
            None => Err("The stop confirmation closed without reporting a result".into()),
        }
    }

    impl ksni::Tray for DaemonTray {
        fn id(&self) -> String {
            instance::APPLICATION_ID.into()
        }

        fn title(&self) -> String {
            format!("{} background service", instance::APPLICATION_NAME)
        }

        fn icon_name(&self) -> String {
            if instance::IS_DEVELOPMENT {
                // No icon-theme entry is installed for source-tree builds.
                String::new()
            } else {
                instance::APPLICATION_ID.into()
            }
        }

        fn icon_pixmap(&self) -> Vec<ksni::Icon> {
            vec![ICON.clone()]
        }

        fn activate(&mut self, _x: i32, _y: i32) {
            self.run_action(false);
        }

        fn tool_tip(&self) -> ksni::ToolTip {
            ksni::ToolTip {
                title: self.title(),
                description: self.tool_tip_description(),
                ..Default::default()
            }
        }

        fn menu(&self) -> Vec<ksni::MenuItem<Self>> {
            let idle = self.pending.is_none();
            // Status first, as a header the actions below act on.
            let mut menu: Vec<ksni::MenuItem<Self>> = vec![
                StandardItem {
                    label: self.status(),
                    enabled: false,
                    ..Default::default()
                }
                .into(),
            ];
            if let Some(agents) = self.tally.summary() {
                menu.push(
                    StandardItem {
                        label: agents,
                        enabled: false,
                        ..Default::default()
                    }
                    .into(),
                );
            }
            menu.extend([
                ksni::MenuItem::Separator,
                StandardItem {
                    label: format!("Open {}", instance::APPLICATION_NAME),
                    icon_name: self.icon_name(),
                    enabled: idle,
                    activate: Box::new(|tray: &mut DaemonTray| tray.run_action(false)),
                    ..Default::default()
                }
                .into(),
                StandardItem {
                    label: "Stop background service…".into(),
                    icon_name: "application-exit".into(),
                    enabled: idle,
                    activate: Box::new(|tray: &mut DaemonTray| tray.run_action(true)),
                    ..Default::default()
                }
                .into(),
            ]);
            menu
        }
    }

    pub struct TrayGuard {
        shutdown: Option<oneshot::Sender<()>>,
        worker: Option<JoinHandle<()>>,
    }

    impl Drop for TrayGuard {
        fn drop(&mut self) {
            if let Some(shutdown) = self.shutdown.take() {
                let _ = shutdown.send(());
            }
            if let Some(worker) = self.worker.take() {
                let deadline = Instant::now() + Duration::from_millis(250);
                while !worker.is_finished() && Instant::now() < deadline {
                    thread::sleep(Duration::from_millis(10));
                }
                if worker.is_finished() {
                    if worker.join().is_err() {
                        tracing::warn!("cagents tray thread panicked during shutdown");
                    }
                } else {
                    tracing::warn!("cagents tray shutdown exceeded 250 ms; detaching it");
                }
            }
        }
    }

    /// Starts the tray. The host signals inventory and activity changes via
    /// `tally_updates`; `tally` reads the latest counts, or `None` after host exit.
    pub fn start(
        tally_updates: Arc<Notify>,
        tally: impl Fn() -> Option<AgentTally> + Send + Sync + 'static,
    ) -> TrayGuard {
        let tally = Arc::new(tally);
        let (shutdown_tx, shutdown_rx) = oneshot::channel();
        let worker = thread::Builder::new()
            .name("cagents-tray".into())
            .spawn(move || {
                let runtime = match tokio::runtime::Builder::new_current_thread()
                    .enable_all()
                    .build()
                {
                    Ok(runtime) => runtime,
                    Err(error) => {
                        tracing::warn!(%error, "could not create cagents tray runtime");
                        return;
                    }
                };
                runtime.block_on(async move {
                    let (updates, mut results) = mpsc::unbounded_channel();
                    let mut tray = DaemonTray::new(updates);
                    let initial_tally = tally().unwrap_or_default();
                    tray.tally = initial_tally;
                    let handle = match tray.assume_sni_available(true).spawn().await {
                        Ok(handle) => handle,
                        Err(error) => {
                            tracing::warn!(%error, "could not register cagents tray icon");
                            return;
                        }
                    };
                    let handle = Arc::new(handle);
                    let update_handle = Arc::clone(&handle);
                    let updater = tokio::spawn(async move {
                        while let Some(result) = results.recv().await {
                            let Some(ttl) = update_handle
                                .update(move |tray| tray.finish(result, Instant::now()))
                                .await
                            else {
                                break;
                            };
                            let expiring = Arc::clone(&update_handle);
                            tokio::spawn(async move {
                                tokio::time::sleep(ttl).await;
                                expiring.update(|tray| tray.expire(Instant::now())).await;
                            });
                        }
                    });
                    let tally_handle = Arc::clone(&handle);
                    let counter = tokio::spawn(async move {
                        let mut last = initial_tally;
                        loop {
                            let update = tally_updates.notified();
                            if last.limited == 0 {
                                update.await;
                            } else {
                                let _ = tokio::time::timeout(LIMIT_RECHECK, update).await;
                            }
                            // Off the tray's own thread: the daemon's lock can
                            // be held across slow work.
                            let read = Arc::clone(&tally);
                            let Ok(Some(current)) =
                                tokio::task::spawn_blocking(move || read()).await
                            else {
                                continue;
                            };
                            // Only a change is worth a menu update on the bus.
                            if current != last {
                                last = current;
                                tally_handle.update(move |tray| tray.tally = current).await;
                            }
                        }
                    });
                    let _ = shutdown_rx.await;
                    updater.abort();
                    counter.abort();
                    handle.shutdown().await;
                });
            })
            .map_err(|error| tracing::warn!(%error, "could not start cagents tray thread"))
            .ok();
        TrayGuard {
            shutdown: Some(shutdown_tx),
            worker,
        }
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        #[test]
        fn a_busy_refusal_reads_as_nothing_stopped_and_others_as_failures() {
            use crate::terminal_ipc::{DAEMON_BUSY, ProtocolErrorCode};
            let remote = |code, message: &str, retryable| ControlError::Remote {
                code,
                message: message.into(),
                retryable,
            };
            assert_eq!(
                stop_refused(remote(ProtocolErrorCode::DaemonBusy, DAEMON_BUSY, true)),
                STOP_REFUSED_BUSY
            );
            let other = remote(ProtocolErrorCode::Internal, "registry is unavailable", true);
            let shown = other.reason();
            assert_eq!(
                stop_refused(other),
                format!("Could not stop the background service: {shown}")
            );
        }

        #[test]
        fn asynchronous_command_failure_is_visible_and_not_acceptance() {
            assert_eq!(
                child_outcome(false, b"", b"background service restarted").unwrap_err(),
                "background service restarted"
            );
            assert_eq!(
                child_outcome(false, b"refused: 2 live\n", b"daemon restarted\n").unwrap_err(),
                "refused: 2 live; daemon restarted"
            );
            assert_eq!(child_outcome(false, b" \n", b"").unwrap_err(), "no output");
            assert!(confirmation_result("").is_err());
            assert!(confirmation_result("ready\n").is_err());
        }

        #[test]
        fn a_refused_stop_reads_its_report_despite_stderr_noise() {
            let report = serde_json::to_string(&StopReport::Finished {
                outcome: ShutdownOutcome::InventoryChanged { current_count: 4 },
            })
            .unwrap();
            let stdout = format!("{report}\n");
            assert_eq!(
                confirmation_outcome(false, stdout.as_bytes(), b"Gdk-WARNING: noise\n"),
                Err("Not stopped: chats, terminals or background tasks changed (4 chats and terminals open now). Refresh and try again.".into())
            );
            assert_eq!(
                confirmation_outcome(true, stdout.as_bytes(), b"noise\n"),
                confirmation_result(&report)
            );
            // With no report, the streams explain the failure.
            assert_eq!(
                confirmation_outcome(false, b"", b"dialog crashed\n"),
                Err("Could not stop the background service: dialog crashed".into())
            );
            assert!(confirmation_outcome(true, b"", b"").is_err());
        }

        #[test]
        fn shutdown_outcomes_read_as_short_plain_copy() {
            let line = |report: StopReport| serde_json::to_string(&report).unwrap();
            assert_eq!(
                confirmation_result(&line(StopReport::Finished {
                    outcome: ShutdownOutcome::Accepted {
                        live_terminals_before: 3,
                        termination_requested: true,
                    },
                })),
                Ok("Stopping… 3 chats and terminals will close".into())
            );
            assert_eq!(
                confirmation_result(&line(StopReport::Cancelled)),
                Ok("Stop cancelled; nothing was closed".into())
            );
            assert_eq!(
                confirmation_result(&line(StopReport::Finished {
                    outcome: ShutdownOutcome::InventoryChanged { current_count: 4 },
                })),
                Err("Not stopped: chats, terminals or background tasks changed (4 chats and terminals open now). Refresh and try again.".into())
            );
            // No outcome is worded with the CLI's field names.
            for outcome in [
                ShutdownOutcome::Accepted {
                    live_terminals_before: 1,
                    termination_requested: true,
                },
                ShutdownOutcome::EmptyRequired { current_count: 2 },
                ShutdownOutcome::InventoryChanged { current_count: 2 },
                ShutdownOutcome::Expired,
                ShutdownOutcome::DaemonRestarted,
                ShutdownOutcome::InvalidCapability,
                ShutdownOutcome::AlreadyShuttingDown,
                ShutdownOutcome::ConfirmationRequired { current_count: 2 },
            ] {
                let copy = shutdown_outcome_summary(&outcome);
                assert!(!copy.contains('_') && !copy.contains('='), "{copy}");
            }
        }

        #[test]
        fn pending_activation_is_not_a_second_click_confirmation() {
            let (updates, mut results) = mpsc::unbounded_channel();
            let mut tray = DaemonTray::new(updates);
            tray.pending = Some("Checking for open terminals…".into());
            tray.run_action(true);
            assert_eq!(tray.status(), "Checking for open terminals…");
            assert!(results.try_recv().is_err());
        }

        #[test]
        fn an_action_result_gives_way_to_the_live_status() {
            let (updates, _results) = mpsc::unbounded_channel();
            let mut tray = DaemonTray::new(updates);
            let now = Instant::now();
            let ttl = tray.finish(Ok("Opened cagents".into()), now);
            assert_eq!(tray.status(), "Opened cagents");
            tray.expire(now + ttl / 2);
            assert_eq!(tray.status(), "Opened cagents");
            tray.expire(now + ttl);
            assert_eq!(tray.status(), "Background service running");
            // A failure outlasts a success, so a later look still finds it.
            assert!(tray.finish(Err("Could not open".into()), now) > ttl);
        }

        #[test]
        fn the_tooltip_keeps_a_failure_beside_the_agent_counts() {
            let (updates, _results) = mpsc::unbounded_channel();
            let mut tray = DaemonTray::new(updates);
            assert_eq!(tray.tool_tip_description(), "Background service running");
            tray.tally = AgentTally {
                working: 2,
                ..AgentTally::default()
            };
            tray.finish(Err("Could not open".into()), Instant::now());
            assert_eq!(
                tray.tool_tip_description(),
                "Could not open\n2 agents working"
            );
        }

        #[test]
        fn agent_counts_read_as_one_line() {
            let tally = |working, waiting, limited| {
                AgentTally {
                    working,
                    waiting,
                    limited,
                }
                .summary()
            };
            assert_eq!(tally(0, 0, 0), None);
            assert_eq!(tally(1, 0, 0).as_deref(), Some("1 agent working"));
            assert_eq!(tally(0, 2, 0).as_deref(), Some("2 agents waiting for you"));
            assert_eq!(tally(0, 0, 1).as_deref(), Some("1 agent out of usage"));
            assert_eq!(
                tally(3, 1, 0).as_deref(),
                Some("3 agents working · 1 waiting for you")
            );
            assert_eq!(
                tally(0, 1, 2).as_deref(),
                Some("1 agent waiting for you · 2 out of usage")
            );
        }
    }
}

#[cfg(target_os = "linux")]
pub use service::{TrayGuard, start};

/// Holds nothing on macOS, which shows no status item.
#[cfg(target_os = "macos")]
pub struct TrayGuard;

/// macOS shows no status item; see the module documentation.
#[cfg(target_os = "macos")]
pub fn start(
    _tally_updates: std::sync::Arc<tokio::sync::Notify>,
    _tally: impl Fn() -> Option<AgentTally> + Send + Sync + 'static,
) -> TrayGuard {
    TrayGuard
}
