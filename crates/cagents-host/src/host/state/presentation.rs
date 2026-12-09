//! Per-attachment presentation. No observer can scroll another client's view.
use super::*;
use crate::terminal::ViewportAnchor;

#[derive(Default)]
pub(super) struct Viewport {
    pub epoch: u64,
    pub anchor: Option<Arc<ViewportAnchor>>,
    pub size: Option<crate::terminal::TerminalSize>,
    pub focused: bool,
    pub source_generation: u64,
    pub revision: u64,
    /// The worker generation of the capture this viewport was last sent.
    pub acknowledged_source: u64,
    /// The newest presentation revision the subscriber acknowledged drawing.
    pub acknowledged: u64,
    /// Whether a redraw skipped this subscriber because it had not yet
    /// acknowledged the frame it was last sent. Its acknowledgement brings it
    /// the current screen.
    pub owed: bool,
    /// Whether the subscriber attached with no grid and has acknowledged
    /// nothing since. Its client may still carry the acknowledgement mark of
    /// an attachment this daemon never saw, as one to a daemon that has since
    /// restarted: see [`HostState::adopt_acknowledgement_floor`].
    pub fresh: bool,
}
impl Viewport {
    /// The anchor of a view scrolled above the bottom. A view that scrolled
    /// back down to the bottom follows output, as if it had never scrolled.
    pub(super) fn scrolled(&self) -> Option<&Arc<ViewportAnchor>> {
        self.anchor.as_ref().filter(|anchor| !anchor.follows())
    }

    /// Numbers a new presentation of `source`, always above the last one.
    pub(super) fn advance(&mut self, source: u64) {
        self.source_generation = source;
        self.revision = source.max(self.revision.saturating_add(1));
    }

    fn observe(&mut self, source: u64) -> u64 {
        if source > self.source_generation || self.revision == 0 {
            self.advance(source);
        }
        self.revision
    }
}

/// Allocate across all attachments so a capture can never match a recreated
/// viewport, even if its worker and source generation have stayed the same.
fn allocate_viewport_epoch(last: &mut u64) -> u64 {
    *last = last.checked_add(1).expect("viewport epoch exhausted");
    *last
}

impl HostState {
    fn viewport_mut(&mut self, client: ClientId, id: TerminalId) -> &mut Viewport {
        self.subscriptions
            .viewports
            .entry((client, id))
            .or_insert_with(|| Viewport {
                epoch: allocate_viewport_epoch(&mut self.last_viewport_epoch),
                ..Viewport::default()
            })
    }

    fn viewport_changed(&mut self, client: ClientId, id: TerminalId, source: u64) {
        let view = self
            .subscriptions
            .viewports
            .get_mut(&(client, id))
            .expect("existing viewport");
        view.epoch = allocate_viewport_epoch(&mut self.last_viewport_epoch);
        view.advance(source);
    }

    pub(in crate::host) fn presentation_revision(
        &mut self,
        client: ClientId,
        id: TerminalId,
    ) -> u64 {
        let source = self
            .terminals
            .get(&id)
            .map_or(0, |record| record.handle.generation());
        self.presentation_observed(client, id, source)
    }
    pub(in crate::host) fn presentation_observed(
        &mut self,
        client: ClientId,
        id: TerminalId,
        source: u64,
    ) -> u64 {
        self.viewport_mut(client, id).observe(source)
    }
    pub(in crate::host) fn resume_presentation(
        &mut self,
        client: ClientId,
        id: TerminalId,
        after: u64,
    ) {
        // Replay suppression carries no finite client cursor, and a client
        // with no grid (cursor 0) may still carry the acknowledgement
        // watermark of an earlier attachment. Rebase above both departed
        // views and still-connected views: the replacement connection can
        // attach before the old socket unregisters. Numbered below that
        // watermark, the client would acknowledge none of its frames, and a
        // redraw sends nothing more to a subscriber that has not. A daemon
        // that restarted retained no watermark; the client's first
        // acknowledgement sets the floor instead (see
        // `adopt_acknowledgement_floor`).
        let fresh = after == 0 || after == crate::terminal_ipc::SUPPRESS_GRID_REPLAY;
        let after = if fresh {
            let retained = self
                .terminals
                .get(&id)
                .map_or(0, |record| record.presentation_watermark);
            self.subscriptions
                .viewports
                .iter()
                .filter(|((_, terminal), _)| *terminal == id)
                .map(|(_, view)| view.revision)
                .fold(retained, u64::max)
        } else {
            after
        };
        let view = self.viewport_mut(client, id);
        view.revision = view.revision.max(after.saturating_add(1));
        view.fresh = fresh;
    }
    pub(super) fn retain_presentation_watermark(&mut self, client: ClientId, id: TerminalId) {
        if let Some(view) = self.subscriptions.viewports.get(&(client, id))
            && let Some(record) = self.terminals.get_mut(&id)
        {
            record.presentation_watermark = record.presentation_watermark.max(view.revision);
        }
    }
    pub(in crate::host) fn scroll_client(
        &mut self,
        client: ClientId,
        id: TerminalId,
        scroll: crate::terminal::ipc::TerminalScroll,
    ) -> Result<(), ProtocolError> {
        let record = self.attached_terminal(client, id)?;
        let snapshot = record.handle.snapshot();
        let view = self.viewport_mut(client, id);
        let rows = view.size.map_or(snapshot.rows, |size| size.rows);
        let maximum = snapshot.scroll.total.saturating_sub(u64::from(rows));
        view.anchor = match scroll {
            crate::terminal::ipc::TerminalScroll::Bottom => None,
            crate::terminal::ipc::TerminalScroll::Top => ViewportAnchor::at(0, maximum),
            crate::terminal::ipc::TerminalScroll::Row(row) => ViewportAnchor::at(row, maximum),
            crate::terminal::ipc::TerminalScroll::Lines(delta) => match view.scrolled() {
                Some(anchor) => anchor.scroll_by(delta, maximum),
                None => ViewportAnchor::at(maximum.saturating_add_signed(delta), maximum),
            },
        }
        .map(Arc::new);
        self.viewport_changed(client, id, snapshot.generation);
        self.notify_viewport(client, id);
        Ok(())
    }
    pub(in crate::host) fn resize_client(
        &mut self,
        client: ClientId,
        id: TerminalId,
        size: crate::terminal::TerminalSize,
    ) -> Result<(), ProtocolError> {
        self.attached_terminal(client, id)?;
        let source = self.terminals[&id].handle.generation();
        let view = self.viewport_mut(client, id);
        if view.size != Some(size) {
            view.size = Some(size);
            self.viewport_changed(client, id, source);
        }
        self.refresh_presentation_owner(id);
        self.notify_viewport(client, id);
        Ok(())
    }
    pub(in crate::host) fn focus_client(
        &mut self,
        client: ClientId,
        id: TerminalId,
        focused: bool,
    ) -> Result<(), ProtocolError> {
        self.attached_terminal(client, id)?;
        self.viewport_mut(client, id).focused = focused;
        self.refresh_presentation_owner(id);
        Ok(())
    }
    pub(in crate::host) fn refresh_presentation_owner(&mut self, id: TerminalId) {
        let Some(record) = self.terminals.get(&id) else {
            return;
        };
        let handle = record.handle.clone();
        let focused = self
            .subscriptions
            .by_terminal
            .get(&id)
            .into_iter()
            .flat_map(|clients| clients.iter())
            .filter(|(client, visibility)| {
                **visibility == TerminalVisibility::Visible
                    && self
                        .subscriptions
                        .viewports
                        .get(&(**client, id))
                        .is_some_and(|view| view.focused)
            })
            .map(|(client, _)| *client)
            .collect::<Vec<_>>();
        let previous = self.subscriptions.size_owners.get(&id).copied();
        let owner = previous
            .filter(|client| focused.contains(client))
            .or_else(|| focused.first().copied());
        let _ = handle.focus(!focused.is_empty());
        // A visible observer may only read the screen. It cannot hold the
        // fallback size owner slot until it supplies dimensions itself.
        let has_size = |client| {
            self.subscriptions
                .viewports
                .get(&(client, id))
                .is_some_and(|view| view.size.is_some())
        };
        let owner = owner
            .or_else(|| {
                previous.filter(|client| {
                    has_size(*client)
                        && self
                            .subscriptions
                            .by_client
                            .get(client)
                            .and_then(|terminals| terminals.get(&id))
                            == Some(&TerminalVisibility::Visible)
                })
            })
            .or_else(|| {
                self.subscriptions.by_terminal.get(&id).and_then(|clients| {
                    clients
                        .iter()
                        .find(|(client, visible)| {
                            **visible == TerminalVisibility::Visible && has_size(**client)
                        })
                        .map(|(client, _)| *client)
                })
            });
        if let Some(owner) = owner {
            self.subscriptions.size_owners.insert(id, owner);
            if let Some(size) = self
                .subscriptions
                .viewports
                .get(&(owner, id))
                .and_then(|view| view.size)
            {
                let _ = handle.resize(size);
            }
        } else {
            self.subscriptions.size_owners.remove(&id);
        }
    }
    pub(in crate::host) fn redraw_source(
        &self,
        client: ClientId,
        id: TerminalId,
        generation: u64,
    ) -> u64 {
        if self
            .subscriptions
            .last_sent(client, id)
            .is_some_and(|sent| sent.generation == generation)
        {
            self.subscriptions
                .viewports
                .get(&(client, id))
                .map_or(generation, |view| view.acknowledged_source)
        } else {
            0
        }
    }
    /// Records that `client` drew `generation`, in one hold: the worker
    /// generation whose capture credit it returns, and whether the subscriber
    /// is owed the screen a redraw withheld from it meanwhile.
    pub(in crate::host) fn acknowledge_redraw(
        &mut self,
        client: ClientId,
        id: TerminalId,
        generation: u64,
    ) -> Result<RedrawAcknowledgement, ProtocolError> {
        self.attached_terminal(client, id)?;
        if let Some(in_flight) = self.adopt_acknowledgement_floor(client, id, generation) {
            // The frame in flight returns its credit, and the subscriber is
            // owed the current screen, numbered above its floor and full:
            // what it holds is unknown here.
            let handle = self.redraw_ack_handle(client, id, in_flight)?;
            let source = self.redraw_source(client, id, in_flight);
            if let Some(view) = self.subscriptions.viewports.get_mut(&(client, id)) {
                view.acknowledged = view.acknowledged.max(in_flight);
                view.owed = false;
            }
            return Ok(RedrawAcknowledgement {
                handle,
                source,
                owed: true,
            });
        }
        let handle = self.redraw_ack_handle(client, id, generation)?;
        let source = self.redraw_source(client, id, generation);
        let sent = self.subscriptions.sent.get_mut(&(client, id)).map(|sent| {
            // The subscriber drew this frame, so it holds it: a delta
            // against it is safe even if it was a snapshot reply its
            // connection queued after the lock. Only an acknowledgement
            // that follows the recording says so; one of an equal number
            // from before, such as of the screen a hibernated view gave
            // up, does not.
            if generation >= sent.snapshot.generation {
                sent.queued = true;
            }
            sent.snapshot.generation
        });
        let owed = self
            .subscriptions
            .viewports
            .get_mut(&(client, id))
            .is_some_and(|view| {
                view.acknowledged = view.acknowledged.max(generation);
                // An acknowledgement of an older frame still leaves the last
                // one in flight; the subscriber stays owed until it draws it.
                sent.is_none_or(|sent| sent <= view.acknowledged) && std::mem::take(&mut view.owed)
            });
        Ok(RedrawAcknowledgement {
            handle,
            source,
            owed,
        })
    }
    /// A subscriber that attached with no grid starts with fresh
    /// acknowledgement state here, but its client keeps the highest
    /// generation it ever acknowledged, and acknowledges again only once it
    /// draws a higher one. A daemon that restarted since, and so retained no
    /// watermark for the terminal, numbers its frames from the bottom again:
    /// the client's first acknowledgement then names a generation this
    /// daemon never published, and it would acknowledge nothing more until
    /// the frames passed its old mark, receiving none meanwhile.
    ///
    /// So an acknowledgement above anything published here is taken as the
    /// client's floor: frames after it are numbered above it. The view stays
    /// fresh until an acknowledgement of what it was sent is accepted, since
    /// a client whose UI had not drawn its newest frame when the daemon went
    /// away holds a generation above its mark, and acknowledges it later.
    ///
    /// Returns the generation of the frame in flight, which the client drops
    /// as below its own and never acknowledges, when the floor was adopted.
    /// What the subscriber holds is unknown, so the next frame is full.
    fn adopt_acknowledgement_floor(
        &mut self,
        client: ClientId,
        id: TerminalId,
        generation: u64,
    ) -> Option<u64> {
        let Subscriptions {
            viewports, sent, ..
        } = &mut self.subscriptions;
        let view = viewports.get_mut(&(client, id))?;
        if !view.fresh {
            return None;
        }
        if generation <= view.revision {
            // Only an acknowledgement of what this daemon sent the client
            // ends the floor. A view numbered above the other subscribers'
            // can also cover the client's old mark, below a frame it holds.
            if sent
                .get(&(client, id))
                .is_some_and(|sent| generation >= sent.snapshot.generation)
            {
                view.fresh = false;
            }
            return None;
        }
        // Numbering stays clear of the replay-suppression cursor.
        if generation >= crate::terminal_ipc::SUPPRESS_GRID_REPLAY - 1 {
            return None;
        }
        view.revision = generation + 1;
        Some(sent.get_mut(&(client, id)).map_or(0, |sent| {
            sent.queued = false;
            sent.snapshot.generation
        }))
    }
    fn notify_viewport(&mut self, client: ClientId, id: TerminalId) {
        let generation = self.presentation_revision(client, id);
        if let Some(delivery) = self.clients.get(&client) {
            let _ = delivery.push(Outbound::broadcast(
                &self.proof_handle(),
                ServerMessage::Redraw {
                    terminal_id: id,
                    generation,
                },
            ));
        }
    }
}

/// What one `AcknowledgeRedraw` settled under the host lock, to act on after
/// releasing it.
pub(in crate::host) struct RedrawAcknowledgement {
    pub handle: TerminalHandle,
    /// The worker generation whose capture credit this returns, or 0.
    pub source: u64,
    /// Whether to send the subscriber the screen it was skipped for.
    pub owed: bool,
}

/// Validates a capture taken outside the lock, once the lock is held again.
/// `Ok(None)` asks the caller to capture again. Check worker and viewport
/// identity before updating the viewport's presentation state.
pub(super) fn accept_pulled_capture(
    state: &mut HostState,
    client: ClientId,
    id: TerminalId,
    handle: &TerminalHandle,
    epoch: u64,
    source: u64,
) -> Result<Option<u64>, ProtocolError> {
    if !state.subscriptions.attached(client, id) {
        return Err(ProtocolError::new(
            ProtocolErrorCode::PermissionDenied,
            "client detached during capture",
            false,
        ));
    }
    if !state
        .terminals
        .get(&id)
        .is_some_and(|record| record.handle.same_worker(handle))
    {
        return Ok(None);
    }
    let Some(view) = state.subscriptions.viewports.get_mut(&(client, id)) else {
        return Ok(None);
    };
    if view.epoch != epoch || view.source_generation > source {
        return Ok(None);
    }
    Ok(Some(view.observe(source)))
}

/// Worker queries wait outside the host mutex: a worker's publication callback
/// may itself acquire that mutex. This also keeps unrelated sessions responsive.
pub(in crate::host) fn snapshot(
    host: &SharedHost,
    client: ClientId,
    id: TerminalId,
    after: u64,
) -> Result<Option<TerminalSnapshot>, ProtocolError> {
    for _ in 0..4 {
        let (handle, anchor, rows, epoch, shown, share_rows, gate, requested_base) = {
            let mut state = host.lock().unwrap_or_else(|p| p.into_inner());
            let handle = state.history_handle(client, id)?;
            let revision = state.presentation_revision(client, id);
            if after >= revision && after != 0 {
                return Ok(None);
            }
            let view = &state.subscriptions.viewports[&(client, id)];
            let mut visible = state
                .subscriptions
                .by_terminal
                .get(&id)
                .into_iter()
                .flat_map(BTreeMap::values)
                .filter(|&&visibility| visibility == TerminalVisibility::Visible);
            let shown = visible.next().is_some();
            let share_rows = visible.next().is_some();
            (
                handle.clone(),
                view.scrolled().cloned(),
                view.size.map(|size| size.rows),
                view.epoch,
                shown,
                share_rows,
                Arc::clone(&state.control_gate),
                state
                    .subscriptions
                    .last_sent(client, id)
                    .filter(|base| base.generation == after && after != 0)
                    .cloned(),
            )
        };
        // Queue the read as terminal I/O, so no read enters a worker while an
        // exclusive request holds the gate; wait for its frame outside it.
        let captured = handle
            .viewport_snapshot_admitted(anchor, rows, shown, share_rows, || gate.terminal_io())
            .map_err(|message| {
                ProtocolError::new(ProtocolErrorCode::TerminalUnavailable, message, true)
            })?;
        let mut capture = (*captured).clone();
        // Compare cell contents outside HostState. Equal rows can safely be
        // shared even if another reply has since replaced the requested base.
        if let Some(base) = &requested_base {
            capture.share_unchanged_rows(base);
        }
        let (capture, previous) = {
            let mut state = host.lock().unwrap_or_else(|p| p.into_inner());
            let source = capture.generation;
            let Some(revision) =
                accept_pulled_capture(&mut state, client, id, &handle, epoch, source)?
            else {
                continue;
            };
            capture.generation = revision;
            // Keep the previous grid alive until after releasing the host lock,
            // including when a full reply replaces it.
            let previous = state.subscriptions.last_sent(client, id).cloned();
            let capture = Arc::new(capture);
            state
                .subscriptions
                .viewports
                .get_mut(&(client, id))
                .expect("attached viewport")
                .acknowledged_source = source;
            // The connection queues this reply after the lock is released.
            state
                .subscriptions
                .record_sent(client, id, Arc::clone(&capture), false);
            (capture, previous)
        };
        let wire = match previous {
            Some(base) if base.generation == after && after != 0 => {
                TerminalSnapshot::diff(&capture, &base)
            }
            _ => TerminalSnapshot::full(&capture),
        };
        return Ok(Some(wire));
    }
    Err(ProtocolError::new(
        ProtocolErrorCode::TerminalUnavailable,
        "terminal changed during viewport capture; retry",
        true,
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::{BootId, HostIncarnation, HostSessionId, LaunchRecipe};

    #[derive(Default)]
    struct ReadTimings {
        capture_time: Duration,
        slowest_capture: Option<(usize, ClientId, Duration)>,
        sleep_time: Duration,
    }

    impl ReadTimings {
        fn record_capture(&mut self, round: usize, client: ClientId, elapsed: Duration) {
            self.capture_time += elapsed;
            if self
                .slowest_capture
                .is_none_or(|(_, _, slowest)| elapsed > slowest)
            {
                self.slowest_capture = Some((round, client, elapsed));
            }
        }

        fn record_sleep(&mut self, elapsed: Duration) {
            self.sleep_time += elapsed;
        }
    }

    impl std::fmt::Display for ReadTimings {
        fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            write!(
                f,
                "total capture time: {:?}; slowest capture: ",
                self.capture_time
            )?;
            if let Some((round, client, elapsed)) = self.slowest_capture {
                write!(f, "round {round}, client {client}, {elapsed:?}")?;
            } else {
                write!(f, "none")?;
            }
            write!(
                f,
                "; total sleep time: {:?} (requested 150ms)",
                self.sleep_time
            )?;

            let loadavg = std::fs::read_to_string("/proc/loadavg")
                .unwrap_or_else(|e| format!("unavailable: {e}"));
            let loadavg = if loadavg.starts_with("unavailable: ") {
                loadavg
            } else {
                loadavg
                    .split_whitespace()
                    .take(3)
                    .collect::<Vec<_>>()
                    .join(" ")
            };
            let cpu_pressure = std::fs::read_to_string("/proc/pressure/cpu")
                .unwrap_or_else(|e| format!("unavailable: {e}"));
            let cpu_pressure = cpu_pressure
                .lines()
                .find(|line| line.starts_with("some "))
                .unwrap_or(cpu_pressure.trim());
            write!(f, "; loadavg: {loadavg}; CPU pressure: {cpu_pressure}")
        }
    }

    #[test]
    fn read_timings_report_names_the_slowest_capture() {
        let mut timings = ReadTimings::default();
        timings.record_capture(1, 1, Duration::from_millis(4));
        timings.record_capture(2, 2, Duration::from_millis(8));
        timings.record_capture(3, 1, Duration::from_millis(2));
        timings.record_sleep(Duration::from_millis(5));
        timings.record_sleep(Duration::from_millis(7));

        let report = timings.to_string();
        assert!(report.contains("total capture time: 14ms"));
        assert!(report.contains("slowest capture: round 2, client 2, 8ms"));
        assert!(report.contains("total sleep time: 12ms (requested 150ms)"));
    }

    fn fixture() -> (SharedHost, TerminalHandle, TerminalId, tempfile::TempDir) {
        fixture_with(
            r#"i=1; while [ $i -le 100 ]; do printf 'ROW-%03d\n' "$i"; i=$((i+1)); done; exec sleep 600"#,
        )
    }
    fn fixture_with(script: &str) -> (SharedHost, TerminalHandle, TerminalId, tempfile::TempDir) {
        fixture_with_config(script, TerminalConfig::default())
    }
    fn fixture_with_config(
        script: &str,
        config: TerminalConfig,
    ) -> (SharedHost, TerminalHandle, TerminalId, tempfile::TempDir) {
        let directory = tempfile::tempdir().unwrap();
        let recipe = LaunchRecipe {
            program: "/bin/sh".into(),
            arguments: vec!["-c".into(), script.into()],
            working_directory: directory.path().into(),
            environment: BTreeMap::new(),
            unset_environment: Default::default(),
        };
        let session = TerminalSession {
            owned_codex_listener: None,
            recovery_origin: None,
            predecessor: None,
            id: TerminalId::new(),
            launch: recipe.clone(),
            transcript_path: None,
            resume_hint: None,
            continuity: TerminalContinuity::RelaunchAvailable {
                recipe,
                last_exit: None,
            },
        };
        let id = session.id;
        let handle = TerminalHandle::spawn(session.clone(), config, |_| {}).unwrap();
        let mut state = HostState::new(HostSessionProof {
            host_session_id: HostSessionId::new("view-test"),
            boot_id: BootId::new("boot"),
            host_incarnation: HostIncarnation::new("incarnation"),
        });
        state.register_client(1);
        state.register_client(2);
        state.reserve_spawn(id).unwrap();
        state
            .finish_spawn(1, session, handle.clone(), false)
            .unwrap();
        state.attach(2, id).unwrap();
        state
            .set_visibility(1, id, TerminalVisibility::Visible)
            .unwrap();
        let deadline = Instant::now() + Duration::from_secs(5);
        // One hundred newline-terminated rows leave the cursor on row 101.
        // Waiting for row 100 can race the final newline and viewport advance.
        while handle.snapshot().scroll.total < 101 && Instant::now() < deadline {
            handle.acknowledge_redraw(handle.generation());
            thread::sleep(Duration::from_millis(10));
        }
        assert!(handle.snapshot().scroll.total >= 101);
        // Published rows do not mean the worker is settled: it can still hold
        // a later change back for redraw credit, and the next viewport read
        // would capture it as a new generation. A read is ordered after every
        // queued command and replies only once nothing is withheld.
        handle.viewport_snapshot(Some(0), None, true).unwrap();
        (
            Arc::new(crate::host::state::HostLock::new(state)),
            handle,
            id,
            directory,
        )
    }

    #[test]
    fn scrolled_clients_keep_their_rows_when_scrollback_prunes() {
        use crate::terminal::ipc::TerminalScroll;
        use cagents_terminal_client::apply_snapshot;

        let (host, handle, id, _dir) = fixture_with_config(
            r#"stty -echo
               i=1
               while [ "$i" -le 5600 ]; do printf 'ROW-%05d\n' "$i"; i=$((i+1)); done
               printf 'READY\n'
               while IFS= read -r phase; do
                   stop=$((i+48))
                   while [ "$i" -lt "$stop" ]; do printf 'ROW-%05d\n' "$i"; i=$((i+1)); done
                   printf 'PHASE-%s\n' "$phase"
               done"#,
            TerminalConfig {
                max_scrollback_bytes: 2 * 1024 * 1024,
                ..TerminalConfig::default()
            },
        );
        let wait_for_line = |expected: &str| {
            let deadline = Instant::now() + Duration::from_secs(5);
            loop {
                let live = handle.snapshot();
                if live.lines.iter().any(|row| {
                    row.cells
                        .iter()
                        .map(|cell| cell.text.as_str())
                        .collect::<String>()
                        .trim_end()
                        == expected
                }) {
                    return live;
                }
                assert!(
                    Instant::now() < deadline,
                    "terminal did not print {expected}"
                );
                handle.acknowledge_redraw(live.generation);
                thread::sleep(Duration::from_millis(10));
            }
        };
        let ready = wait_for_line("READY");
        assert!(ready.scroll.total < 5602, "fixture must fill scrollback");
        let start = ready.scroll.max_offset().checked_sub(80).unwrap();
        {
            let mut state = host.lock().unwrap();
            for client in [1, 2] {
                state
                    .scroll_client(client, id, TerminalScroll::Row(start))
                    .unwrap();
            }
        }
        let read = |client| {
            apply_snapshot(snapshot(&host, client, id, 0).unwrap().unwrap(), None).unwrap()
        };
        let before = read(1);
        assert_eq!(read(2).lines, before.lines);

        let mut previous_total = ready.scroll.total;
        let mut pruned = false;
        for phase in 1..=30 {
            handle.input(format!("{phase}\n").into_bytes()).unwrap();
            let live = wait_for_line(&format!("PHASE-{phase}"));
            if live.scroll.total < previous_total {
                pruned = true;
                break;
            }
            previous_total = live.scroll.total;
        }
        assert!(pruned, "fixture must evict a scrollback page");

        let after = read(1);
        assert!(after.scroll.offset < before.scroll.offset);
        assert_eq!(after.lines, before.lines);
        {
            let mut state = host.lock().unwrap();
            // This client still has the pre-prune presentation. Two wheel
            // events must continue from its pinned row before the next read.
            state
                .scroll_client(2, id, TerminalScroll::Lines(1))
                .unwrap();
            state
                .scroll_client(2, id, TerminalScroll::Lines(2))
                .unwrap();
        }
        let moved = read(2);
        assert_eq!(moved.scroll.offset, after.scroll.offset + 3);
        assert_eq!(moved.lines[..moved.lines.len() - 3], before.lines[3..]);
        handle.shutdown().unwrap();
    }
    #[test]
    fn scrolling_one_client_does_not_move_another_or_the_parser_viewport() {
        let (host, handle, id, _dir) = fixture();
        // Drain the queued startup reveal and its forced capture before taking
        // baselines. An explicit offset requires a worker round trip instead
        // of the published bottom-view fast path; it does not scroll the parser.
        handle
            .viewport_snapshot(Some(handle.snapshot().scroll.max_offset()), None, true)
            .unwrap();
        let parser = handle.snapshot();
        let bottom = snapshot(&host, 2, id, 0).unwrap().unwrap();
        host.lock()
            .unwrap()
            .scroll_client(1, id, crate::terminal::ipc::TerminalScroll::Top)
            .unwrap();
        let top = snapshot(&host, 1, id, 0).unwrap().unwrap();
        let unchanged = snapshot(&host, 2, id, 0).unwrap().unwrap();
        assert_eq!(handle.snapshot().scroll.offset, parser.scroll.offset);
        assert_ne!(top, bottom);
        assert_eq!(unchanged, bottom);
        handle.shutdown().unwrap();
    }
    #[test]
    fn scrolling_back_down_to_the_bottom_resumes_following_output() {
        use crate::terminal::ipc::TerminalScroll;
        use cagents_terminal_client::apply_snapshot;

        let (host, handle, id, _dir) = fixture_with(
            r#"stty -echo; i=1; while [ $i -le 100 ]; do printf 'ROW-%03d\n' "$i"; i=$((i+1)); done; read line; i=101; while [ $i -le 105 ]; do printf 'ROW-%03d\n' "$i"; i=$((i+1)); done; exec sleep 600"#,
        );
        let scroll = |lines| {
            host.lock()
                .unwrap()
                .scroll_client(1, id, TerminalScroll::Lines(lines))
                .unwrap();
        };
        let read = || snapshot(&host, 1, id, 0).unwrap().unwrap();
        let scrolled = || {
            host.lock().unwrap().subscriptions.viewports[&(1, id)]
                .scrolled()
                .is_some()
        };
        let bottom = read();
        let maximum = bottom.scroll.max_offset();

        // A wheel gesture that returns to the bottom before the worker has
        // resolved the target never leaves the bottom.
        scroll(-3);
        scroll(3);
        assert!(
            host.lock().unwrap().subscriptions.viewports[&(1, id)]
                .anchor
                .is_none()
        );

        // Once the view is pinned, the worker resolves the way back down. Two
        // wheel events share the pinned row and overshoot the bottom.
        scroll(-10);
        assert_eq!(read().scroll.offset, maximum - 10);
        scroll(6);
        scroll(6);
        assert!(scrolled(), "the host cannot place a pinned row itself");
        assert_eq!(read().scroll.offset, maximum);
        assert!(!scrolled(), "the view at the bottom must follow output");

        handle.input(b"more\n".to_vec()).unwrap();
        let deadline = Instant::now() + Duration::from_secs(3);
        let followed = loop {
            let next = apply_snapshot(read(), None).unwrap();
            let last = next.lines.iter().rev().find_map(|row| {
                let text = row
                    .cells
                    .iter()
                    .map(|cell| cell.text.as_str())
                    .collect::<String>();
                (!text.trim().is_empty()).then(|| text.trim_end().to_owned())
            });
            if last.as_deref() == Some("ROW-105") {
                break next;
            }
            assert!(Instant::now() < deadline, "the view did not follow output");
            handle.acknowledge_redraw(handle.generation());
            thread::sleep(Duration::from_millis(10));
        };
        assert!(followed.scroll.max_offset() > maximum);
        assert_eq!(followed.scroll.offset, followed.scroll.max_offset());

        // Scrolling up again starts from the live bottom.
        scroll(-2);
        assert_eq!(read().scroll.offset, followed.scroll.max_offset() - 2);
        handle.shutdown().unwrap();
    }
    #[test]
    fn a_scrolled_client_is_sent_only_rows_that_changed() {
        let (host, handle, id, _dir) = fixture_with(
            r#"i=1; while [ $i -le 100 ]; do printf 'ROW-%03d\n' "$i"; i=$((i+1)); done; read line; i=101; while [ $i -le 105 ]; do printf 'ROW-%03d\n' "$i"; i=$((i+1)); done; exec sleep 600"#,
        );
        host.lock()
            .unwrap()
            .scroll_client(1, id, crate::terminal::ipc::TerminalScroll::Top)
            .unwrap();
        let first = snapshot(&host, 1, id, 0).unwrap().unwrap();
        assert!(matches!(
            &first.content,
            crate::terminal::ipc::SnapshotContent::Full { .. }
        ));
        assert_eq!(first.scroll.offset, 0);

        handle.input(b"more\n".to_vec()).unwrap();
        let deadline = Instant::now() + Duration::from_secs(3);
        loop {
            if handle.snapshot().lines.iter().any(|row| {
                row.cells
                    .iter()
                    .map(|cell| cell.text.as_str())
                    .collect::<String>()
                    .contains("ROW-105")
            }) {
                break;
            }
            assert!(Instant::now() < deadline, "the shell never replied");
            handle.acknowledge_redraw(handle.generation());
            thread::sleep(Duration::from_millis(10));
        }
        let next = snapshot(&host, 1, id, first.generation)
            .unwrap()
            .expect("output below the viewport advances the presentation");
        assert!(next.generation > first.generation);
        assert!(next.scroll.total > first.scroll.total);
        assert_eq!(next.scroll.offset, 0);
        let crate::terminal::ipc::SnapshotContent::Delta {
            base_generation,
            rows,
        } = next.content
        else {
            panic!("the scrolled viewport should receive a delta");
        };
        assert_eq!(base_generation, first.generation);
        assert!(rows.is_empty(), "unchanged history rows were sent again");
        handle.shutdown().unwrap();
    }
    #[test]
    fn a_read_only_terminal_view_sends_no_extra_pty_focus_reports() {
        let (host, handle, id, _dir) = fixture_with(
            r#"stty -echo; printf '\033[?1004h';
               i=1; while [ $i -le 100 ]; do printf 'ROW-%03d\n' "$i"; i=$((i+1)); done
               IFS= read -r line
               printf '\033]2;focus:%s\007' "$(printf %s "$line" | od -An -tx1 | tr -d ' \n')"
               exec sleep 600"#,
        );
        let events = handle.events();
        {
            let mut state = host.lock().unwrap();
            // Revealing and detaching a size-less observer must also be quiet
            // when no desktop client is focused.
            state
                .set_visibility(2, id, TerminalVisibility::Visible)
                .unwrap();
            state.detach(2, id).unwrap();

            state.focus_client(1, id, true).unwrap();
            state.attach(2, id).unwrap();
            state
                .set_visibility(2, id, TerminalVisibility::Visible)
                .unwrap();
            drop(state.unregister_client(2));

            // Real desktop visibility and focus changes still reach the PTY.
            state
                .set_visibility(1, id, TerminalVisibility::Hidden)
                .unwrap();
            state
                .set_visibility(1, id, TerminalVisibility::Visible)
                .unwrap();
            state.focus_client(1, id, false).unwrap();
        }
        handle.input(b"\n".to_vec()).unwrap();
        let deadline = Instant::now() + Duration::from_secs(5);
        let title = loop {
            if let TerminalEvent::TitleChanged(title) = events.recv_deadline(deadline).unwrap()
                && title.starts_with("focus:")
            {
                break title;
            }
        };
        // Focus in, out, in, then out: CSI I and CSI O.
        assert_eq!(title, "focus:1b5b491b5b4f1b5b491b5b4f");
        handle.shutdown().unwrap();
    }

    #[test]
    fn focus_elects_one_size_owner_and_observer_resize_is_local() {
        let (host, handle, id, _dir) = fixture();
        let first = crate::terminal::TerminalSize {
            columns: 80,
            rows: 20,
            cell_width_px: 8,
            cell_height_px: 16,
        };
        let second = crate::terminal::TerminalSize {
            columns: 60,
            rows: 10,
            ..first
        };
        {
            let mut state = host.lock().unwrap();
            state
                .set_visibility(1, id, TerminalVisibility::Visible)
                .unwrap();
            state
                .set_visibility(2, id, TerminalVisibility::Visible)
                .unwrap();
            state.focus_client(1, id, true).unwrap();
            state.resize_client(1, id, first).unwrap();
            state.resize_client(2, id, second).unwrap();
            assert_eq!(state.subscriptions.size_owners[&id], 1);
        }
        let deadline = Instant::now() + Duration::from_secs(3);
        while handle.snapshot().rows != 20 && Instant::now() < deadline {
            handle.acknowledge_redraw(handle.generation());
            thread::sleep(Duration::from_millis(10));
        }
        assert_eq!(handle.snapshot().columns, 80);
        assert_eq!(handle.snapshot().rows, 20);
        {
            let mut state = host.lock().unwrap();
            state.focus_client(1, id, false).unwrap();
            state.focus_client(2, id, true).unwrap();
            assert_eq!(state.subscriptions.size_owners[&id], 2);
        }
        let deadline = Instant::now() + Duration::from_secs(3);
        while handle.snapshot().rows != 10 && Instant::now() < deadline {
            handle.acknowledge_redraw(handle.generation());
            thread::sleep(Duration::from_millis(10));
        }
        assert_eq!(handle.snapshot().columns, 60);
        assert_eq!(handle.snapshot().rows, 10);
        handle.shutdown().unwrap();
    }
    /// A window holding an off-screen pane keeps the terminal hibernated. Each
    /// `terminal snapshot` attaches, asks to see it and reads it at once; the
    /// read must show the screen it revealed, not the dropped picture (#2401).
    #[test]
    fn a_read_after_revealing_a_hibernated_terminal_shows_its_screen() {
        let (host, handle, id, _dir) = fixture();
        {
            let mut state = host.lock().unwrap();
            state
                .set_visibility(1, id, TerminalVisibility::Hibernated)
                .unwrap();
            state.detach(2, id).unwrap();
            state.register_client(3);
        }
        let deadline = Instant::now() + Duration::from_secs(5);
        while !handle.snapshot().detached && Instant::now() < deadline {
            thread::sleep(Duration::from_millis(10));
        }
        assert!(handle.snapshot().detached);
        // The window that hibernated it still gets the marker, without a
        // trip through the worker.
        assert!(snapshot(&host, 1, id, 0).unwrap().unwrap().detached);
        for read in 0..20 {
            {
                let mut state = host.lock().unwrap();
                state.attach(3, id).unwrap();
                state
                    .set_visibility(3, id, TerminalVisibility::Visible)
                    .unwrap();
            }
            let capture = snapshot(&host, 3, id, 0).unwrap().unwrap();
            assert!(
                !capture.detached && capture.rows > 0 && capture.columns > 0,
                "read {read} returned the hibernated picture: {}x{}",
                capture.columns,
                capture.rows
            );
            let screen = cagents_terminal_client::apply_snapshot(capture, None).unwrap();
            assert!(
                screen.lines.iter().any(|row| row
                    .cells
                    .iter()
                    .map(|cell| cell.text.as_str())
                    .collect::<String>()
                    .contains("ROW-100")),
                "read {read} is missing the screen"
            );
            let mut state = host.lock().unwrap();
            state
                .set_visibility(3, id, TerminalVisibility::Hidden)
                .unwrap();
            state.detach(3, id).unwrap();
        }
        handle.shutdown().unwrap();
    }
    /// Nothing is drawn while a terminal is hidden, so its published screen
    /// is the one from before. A read that just asked to see it must show
    /// what has arrived since.
    #[test]
    fn a_read_after_revealing_a_hidden_terminal_shows_output_from_while_hidden() {
        let (host, handle, id, _dir) = fixture_with(
            r#"i=1; while [ $i -le 100 ]; do printf 'ROW-%03d\n' "$i"; i=$((i+1)); done; while read line; do echo "GOT-$line"; done"#,
        );
        {
            let mut state = host.lock().unwrap();
            state
                .set_visibility(1, id, TerminalVisibility::Hidden)
                .unwrap();
            state.detach(2, id).unwrap();
            state.register_client(3);
        }
        let shows_reply = |snapshot: &RenderSnapshot| {
            snapshot.lines.iter().any(|row| {
                row.cells
                    .iter()
                    .map(|cell| cell.text.as_str())
                    .collect::<String>()
                    .contains("GOT-FRESH")
            })
        };
        handle.input(b"FRESH\n".to_vec()).unwrap();
        // A hidden terminal's parser can still be read with a viewport other
        // than the published one. Wait until it holds the reply.
        let rows = handle.snapshot().rows - 1;
        let deadline = Instant::now() + Duration::from_secs(10);
        while !shows_reply(&handle.viewport_snapshot(None, Some(rows), false).unwrap()) {
            assert!(Instant::now() < deadline, "the shell never replied");
            thread::sleep(Duration::from_millis(10));
        }
        assert!(
            !shows_reply(&handle.snapshot()),
            "a hidden terminal published a screen"
        );
        {
            let mut state = host.lock().unwrap();
            state.attach(3, id).unwrap();
            state
                .set_visibility(3, id, TerminalVisibility::Visible)
                .unwrap();
        }
        let capture = snapshot(&host, 3, id, 0).unwrap().unwrap();
        let screen = cagents_terminal_client::apply_snapshot(capture, None).unwrap();
        assert!(
            screen.lines.iter().any(|row| row
                .cells
                .iter()
                .map(|cell| cell.text.as_str())
                .collect::<String>()
                .contains("GOT-FRESH")),
            "the read showed the screen from before the terminal was hidden"
        );
        handle.shutdown().unwrap();
    }
    #[test]
    #[cfg_attr(
        target_os = "macos",
        ignore = "the retained fixture adopts escaped descendants as a subreaper, which Darwin lacks (#4045)"
    )]
    fn continuously_dirty_output_keeps_two_custom_viewports_responsive() {
        if crate::retained_fixture::run_isolated() {
            return;
        }
        let (host, handle, id, _dir) = fixture_with(
            r#"i=1; while :; do printf 'ROW-%03d\n' "$i"; i=$((i+1)); sleep 0.005; done"#,
        );
        let first = crate::terminal::TerminalSize {
            columns: 80,
            rows: 13,
            cell_width_px: 8,
            cell_height_px: 16,
        };
        let second = crate::terminal::TerminalSize { rows: 17, ..first };
        {
            let mut state = host.lock().unwrap();
            state
                .set_visibility(2, id, TerminalVisibility::Visible)
                .unwrap();
            state.focus_client(1, id, true).unwrap();
            state.resize_client(1, id, first).unwrap();
            state.resize_client(2, id, second).unwrap();
            state
                .scroll_client(1, id, crate::terminal::ipc::TerminalScroll::Top)
                .unwrap();
        }
        let mut timings = ReadTimings::default();
        let started = Instant::now();
        for round in 0..30 {
            for client in [1, 2] {
                let capture_started = Instant::now();
                let capture = snapshot(&host, client, id, 0);
                timings.record_capture(round, client, capture_started.elapsed());
                assert!(capture.unwrap().is_some());
            }
            let sleep_started = Instant::now();
            thread::sleep(Duration::from_millis(5));
            timings.record_sleep(sleep_started.elapsed());
        }
        let elapsed = started.elapsed();
        assert!(
            elapsed < Duration::from_secs(3),
            "60 viewport reads took {elapsed:?}; {timings}"
        );
        handle.shutdown().unwrap();
    }
}
