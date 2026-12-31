//! Per-conversation runtime actor loop, provider I/O, and turn lifecycle for [`Actor`].

use super::*;

/// Where in `writes` the prompt whose input the adapter holds is.
fn held_prompt_write(writes: &[serde_json::Value], request: u64) -> Result<usize, String> {
    writes
        .iter()
        .position(|frame| {
            (frame["method"] == "session/prompt" && frame["id"] == request)
                || frame["type"] == "user"
                || (frame["type"] == "prompt"
                    && frame["id"]
                        .as_str()
                        .and_then(|id| id.rsplit_once('-'))
                        .and_then(|(_, seq)| seq.parse::<u64>().ok())
                        == Some(request))
        })
        .ok_or_else(|| "Missing the write of a prompt held for recovery".into())
}

impl Actor {
    pub(super) fn poll_timeout_at(timeout: i32, deadline: Option<Instant>, now: Instant) -> i32 {
        let Some(at) = deadline else { return timeout };
        let delay = at.saturating_duration_since(now);
        let millis = delay.as_nanos().div_ceil(1_000_000);
        let retry = i32::try_from(millis).unwrap_or(i32::MAX);
        if timeout < 0 {
            retry
        } else {
            timeout.min(retry)
        }
    }

    pub(super) fn retry_receipts(&mut self) {
        if self
            .receipt_retries
            .at
            .is_some_and(|at| Instant::now() >= at)
        {
            let stalled = !self.retry_receipt_batch();
            self.receipt_retries.reschedule(Instant::now(), stalled);
        }
    }

    pub(super) fn finish_receipt_retries(&mut self) {
        // Try each pending batch while the cache and receipts are readable.
        // A locked database must cost at most one wait during shutdown.
        while !self.receipt_retries.pending.is_empty() {
            if !self.retry_receipt_batch() {
                break;
            }
        }
    }

    /// Whether the batch finished without a read or write failure.
    pub(super) fn retry_receipt_batch(&mut self) -> bool {
        match self.retry_receipts_inner() {
            Ok(complete) => complete,
            Err(error) => {
                tracing::debug!(%error, "could not update courier prompts in the transcript cache");
                false
            }
        }
    }

    pub(super) fn retry_receipts_inner(&mut self) -> Result<bool, String> {
        let Some(messages) = &self.messages else {
            self.receipt_retries.pending.clear();
            return Ok(true);
        };
        let reader = self
            .store
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .reader()?;
        let mut checked = Vec::new();
        let mut items = match reader.receipt_candidates(&self.receipt_retries.pending, &mut checked)
        {
            Ok(items) => items,
            // A busy or unavailable cache may recover; keep the batch for
            // the backoff. Only an invalid cache drops it.
            Err(error @ (store::StoreError::Contended(_) | store::StoreError::Unavailable(_))) => {
                return Err(error.into());
            }
            Err(error) => {
                tracing::warn!(%error, "cannot read courier prompts in transcript cache");
                let settled = {
                    let mut state = self.state.lock().unwrap_or_else(|p| p.into_inner());
                    let pending = state.notification_preview.pending_receipt().is_some();
                    if pending {
                        Arc::make_mut(&mut state.notification_preview).settle_receipt(None);
                    }
                    pending
                };
                if settled {
                    // Watchers must stop showing the awaiting label.
                    self.touch();
                    self.publish_activity();
                }
                self.receipt_retries.pending.clear();
                return Ok(true);
            }
        };
        let lookup = messages.recognize_history(&mut items);
        // Only the actor commits provider items. The transcript may move
        // while receipts are checked, but the cached rows keep their IDs.
        let store = self.store.clone();
        let mut store = store.lock().unwrap_or_else(|p| p.into_inner());
        let mut changed = false;
        let result = items
            .into_iter()
            .filter(|item| matches!(item.content, ItemContent::Delivery { .. }))
            .try_for_each(|item| {
                changed |= store.replace_recognized_receipt(item)?;
                Ok::<_, String>(())
            });
        if result.is_ok() {
            let mut state = self.state.lock().unwrap_or_else(|p| p.into_inner());
            if let Some(id) = state.notification_preview.pending_receipt()
                && checked.iter().any(|checked| checked == id)
                && !lookup.pending.iter().any(|pending| pending == id)
            {
                let delivery = store.recognized_receipt_content(id);
                Arc::make_mut(&mut state.notification_preview).settle_receipt(delivery.as_ref());
                changed = true;
            }
        }
        if changed {
            // The replacement must enter the window at its new generation.
            self.touch();
        }
        drop(store);
        if changed {
            self.publish_activity();
        }
        result?;
        for id in checked {
            self.receipt_retries.pending.remove(&id);
        }
        let complete = lookup.pending.is_empty();
        self.receipt_retries.pending.extend(lookup.pending);
        Ok(complete)
    }

    /// How long to wait for activity, at most `timeout`, before the metadata
    /// is due again, and how much longer will do.
    pub(super) fn metadata_wait(&self, timeout: i32) -> (i32, Duration) {
        let now = Instant::now();
        let timeout = self.receipt_retries.poll_timeout(timeout, now);
        match self.adapter.metadata_wake() {
            Some(wake) if timeout < 0 => (
                Self::poll_timeout_at(timeout, Some(wake.at), now),
                wake.slack,
            ),
            wake => (
                Self::poll_timeout_at(timeout, wake.map(|wake| wake.at), now),
                Duration::ZERO,
            ),
        }
    }

    pub(super) fn refresh_metadata(&mut self) -> Result<(), String> {
        let visible = self.visible.load(Ordering::Acquire);
        if self.adapter_visible != visible {
            self.adapter_visible = visible;
            self.adapter.set_visible(visible);
        }
        if let Some(wake) = self.adapter.metadata_wake()
            && wake.at <= Instant::now()
            && let Some(step) = self.adapter.refresh_metadata()
        {
            self.step(step)?;
        }
        Ok(())
    }

    /// A history reader owns no process, network connection, or execution
    /// authority. It keeps the ordinary bounded store and paging contract.
    pub(super) fn run_history(&mut self, initial: Step) -> Result<(), String> {
        if !initial.writes.is_empty() {
            return Err("History initialization attempted a provider write".into());
        }
        self.step(initial)?;
        // The host may be waiting for this read-only frame to settle even
        // when nobody is subscribed to its presentation.
        (self.notify)(Update::Presentation);
        while !self.stop.load(Ordering::Acquire) {
            let idle_close_granted = self.drain_commands(false)?;
            if !self.pending.is_empty() {
                return Err("History reader attempted a provider write".into());
            }
            self.retry_receipts();
            // Pages read on follow one another faster than a window is worth
            // drawing for.
            if self.dirty
                && self.visible.load(Ordering::Acquire)
                && (!self.reads_on || self.last_present.elapsed() >= PRESENT_INTERVAL)
            {
                self.dirty = false;
                self.last_present = Instant::now();
                (self.notify)(Update::Presentation);
            }
            self.publish_resident_metadata();
            let reads_on = std::mem::take(&mut self.reads_on);
            if idle_close_granted || reads_on || !self.incoming.is_empty() {
                continue;
            }
            let (timeout, slack) = self.metadata_wait(-1);
            let mut fds = [libc::pollfd {
                fd: self.wake.as_raw_fd(),
                events: libc::POLLIN,
                revents: 0,
            }];
            if let Err(error) = crate::descriptor::poll_with_slack(&mut fds, timeout, slack)
                && error.kind() != std::io::ErrorKind::Interrupted
            {
                return Err(error.to_string());
            }
            let mut buffer = [0; 64];
            while self.wake.read(&mut buffer).is_ok_and(|n| n != 0) {}
            self.refresh_metadata()?;
        }
        Ok(())
    }
    /// Replaces the provider process with one launched for `restart`'s mode,
    /// which resumes the same conversation. The handle, transcript and
    /// subscribers stay; only the process and its adapter are new.
    pub(super) fn restart_provider(
        &mut self,
        spec: &mut ProcessSpec,
        restart: super::super::protocol::ProviderRestart,
        wake: Option<UnixStream>,
        provider_process: &Mutex<Option<crate::daemon::holder_registry::Process>>,
    ) -> Result<Step, String> {
        let mut arguments = spec.arguments.clone();
        let applied = restart.apply(&mut arguments);
        let super::super::protocol::ProviderRestart {
            adapter, initial, ..
        } = restart;
        // The new adapter holds the conversation's queue from here, so a
        // failure below leaves it for the exited actor's recovery.
        self.adapter = adapter;
        self.adapter_visible = false;
        applied?;
        // The old process stops before a new one opens the same
        // conversation: its input has closed, so it may finish writing the
        // conversation first. A guard that cannot prove it stopped stays
        // here, so the actor's teardown reports it.
        if let Some(child) = self.child.as_mut() {
            child
                .observe_exit_within(RESTART_EXIT_GRACE)
                .and_then(|_| child.terminate())
                .map_err(|error| {
                    format!(
                        "The provider could not be stopped to change its permission mode: {error}"
                    )
                })?;
        }
        self.stdout_reserve = None;
        spec.arguments = arguments;
        self.output.clear();
        self.scanned = 0;
        self.pending.clear();
        self.offset = 0;
        self.queued = 0;
        self.stderr.clear();
        self.first_frame = false;
        self.output_read = false;
        self.write_started = None;
        self.started = Instant::now();
        let policy = ProviderPolicy::of(self.adapter.as_ref(), spec);
        let child = spawn_provider(spec, &self.stop, wake, self.adapter.needs_private_temp())?
            .ok_or("Provider process unavailable")?;
        let process = crate::daemon::holder_registry::Process::read(child.child.id() as i32)
            .map_err(|error| error.to_string())?;
        self.request_ids.follow(&process);
        *provider_process.lock().unwrap_or_else(|p| p.into_inner()) = Some(process);
        self.child = Some(child);
        self.withdraw_requests();
        *self
            .provider_policy
            .lock()
            .unwrap_or_else(|p| p.into_inner()) = policy;
        Ok(initial)
    }

    /// Whether the turn a close interrupted has ended, so that what runs is one
    /// the provider began by itself since. Interrupting that too would only
    /// have it begin the next, and it ends with the provider's process. A
    /// server shared with others keeps running, so there it is still waited for.
    pub(super) fn only_a_later_turn_runs(&self) -> bool {
        (self.child.is_some() || self.native_holder.is_some())
            && self.adapter.interrupted_turn_ended()
    }

    pub(super) fn run(&mut self, initial: Step) -> Result<(), String> {
        let child = self.child.as_mut().ok_or("Provider process unavailable")?;
        let exit_fd = child.identity.exit_readiness().as_raw_fd();
        let mut stdin = child
            .child
            .stdin
            .take()
            .ok_or("Provider stdin unavailable")?;
        let stdout = child
            .child
            .stdout
            .take()
            .ok_or("Provider stdout unavailable")?;
        let stderr = child
            .child
            .stderr
            .take()
            .ok_or("Provider stderr unavailable")?;
        // Every frame and write of the provider's pipes below reaches the scope.
        if let Some(scope) = self.child.as_ref().and_then(|c| c.scope.as_ref()) {
            scope.reports_activity();
        }
        nonblocking(&stdin)?;
        nonblocking(&stdout)?;
        nonblocking(&stderr)?;
        self.stdout_reserve = std::os::fd::AsFd::as_fd(&stdout)
            .try_clone_to_owned()
            .ok()
            .map(std::fs::File::from);
        let mut stdout = stdout.take(u64::MAX);
        let mut stderr = stderr.take(u64::MAX);
        self.step(initial)?;
        let mut provider_exited = false;
        // A provider that exits closes its stdin before its exit is observable.
        // Keep the write error only as a fallback: the exit explains the failure.
        let mut stdin_closed: Option<String> = None;
        let mut closing = None;
        let mut partial_started = None;
        let mut interrupt_sent = false;
        let mut interrupt_held = false;
        let mut interrupt_error = String::new();
        let mut garbage_lines = 0usize;
        let mut garbage_total = 0u64;
        let mut last_ignored = None;
        let mut startup_progress = None;
        loop {
            if !provider_exited && self.stop.load(Ordering::Acquire) {
                if closing.is_none() {
                    closing = Some(Instant::now());
                }
                if let Some(step) = self.adapter.leave_stopped_prompt() {
                    self.provider_step(step)?;
                }
                // A provider that holds only a courier message, for a turn
                // it has yet to start, is closed as it is: no turn to stop.
                let courier_only = self.adapter.busy_only_for_courier();
                let busy = self.state.lock().unwrap_or_else(|p| p.into_inner()).busy;
                // One read can bring the end of the interrupted turn together
                // with the start of another, which needs its own interrupt
                // unless it ends with the process.
                let unstopped = !interrupt_sent
                    || self.adapter.unstopped_turn_runs() && !self.only_a_later_turn_runs();
                if busy && !courier_only && unstopped && self.pending.is_empty() {
                    match self.begin_close_interrupt() {
                        Ok(step) => {
                            // A provider that names a turn only once it has
                            // started holds the stop until then, and sends it
                            // as it drains.
                            interrupt_held = self.adapter.held_stop() == HeldStop::Waiting;
                            self.step(step)?;
                            interrupt_sent = true;
                        }
                        // A just-submitted turn may not have its provider ID yet.
                        // Continue draining until it can be interrupted or the deadline expires.
                        Err(error) => interrupt_error = error,
                    }
                }
                // Keep draining while a settled turn's outcome is pending,
                // so a matching reply still has a chance to confirm Stop.
                let settled = self.pending.is_empty()
                    && (courier_only
                        || !self.state.lock().unwrap_or_else(|p| p.into_inner()).busy
                        || interrupt_sent && self.only_a_later_turn_runs());
                if settled && !self.adapter.outcome_pending() {
                    return Ok(());
                }
                if closing.is_some_and(|at: Instant| at.elapsed() > super::super::INTERRUPT_TIMEOUT)
                {
                    if settled {
                        return Err("The provider settled its turn but did not acknowledge the interruption within 30 seconds, so whether the turn was cancelled is unconfirmed".into());
                    }
                    let reason = match (interrupt_held, self.adapter.held_stop()) {
                        (true, HeldStop::Waiting) => {
                            " (the provider had not yet started the turn to stop)".to_owned()
                        }
                        (true, HeldStop::Sent) => {
                            " (the stop was sent once the turn started)".to_owned()
                        }
                        (true, _) => {
                            " (no stop was sent: the provider refused or had already finished the turn)"
                                .to_owned()
                        }
                        (false, _) if interrupt_error.is_empty() => String::new(),
                        (false, _) => format!(" ({interrupt_error})"),
                    };
                    return Err(format!(
                        "The agent didn't confirm that it stopped within 30 seconds, so it may still be working. Check what it did before you continue.{reason}"
                    ));
                }
            }
            let idle_close_granted = self.drain_commands(provider_exited || closing.is_some())?;
            if stdin_closed.is_some() {
                self.fail_pending_acks();
            }
            // Parse every frame that already arrived. Gating this on an empty stdin
            // queue froze streaming for a whole turn against any provider that reads
            // stdin only between turns, then killed the session by blaming its
            // framing; a stalled write has its own `write_started` deadline below.
            let mut frames_ready = false;
            let mut parsed = 0usize;
            let mut consumed = 0;
            loop {
                let unread = &self.output[consumed..];
                let Some(newline) = next_newline(unread, &mut self.scanned) else {
                    break;
                };
                if newline == 0 {
                    consumed += 1;
                    self.scanned = 0;
                    continue;
                }
                if parsed == FRAMES_PER_POLL {
                    frames_ready = true;
                    break;
                }
                let line = &unread[..newline];
                let frame = match serde_json::from_slice(line) {
                    Ok(frame) => {
                        garbage_lines = 0;
                        Some(frame)
                    }
                    Err(error) => {
                        let Some(embedded_frame) = self.stdout_noise else {
                            return Err(format!(
                                "Unsupported provider stdout (expected JSON-lines): {error}"
                            ));
                        };
                        let preview = super::super::protocol::diagnostic_preview(line, 200);
                        match embedded_frame(line) {
                            EmbeddedFrame::Absent => {}
                            EmbeddedFrame::Present => {
                                return Err(format!(
                                    "The agent printed other text inside one of its conversation messages, so the conversation could not continue. This usually comes from a wrapper script or shell startup file. Output: {preview}"
                                ));
                            }
                            EmbeddedFrame::Unchecked => {
                                return Err(format!(
                                    "Unsupported provider stdout (expected JSON-lines): {error}. Output: {preview}"
                                ));
                            }
                        }
                        garbage_lines += 1;
                        garbage_total = garbage_total.saturating_add(1);
                        if garbage_total <= 3 || garbage_total.is_power_of_two() {
                            tracing::warn!(
                                consecutive = garbage_lines,
                                ignored_total = garbage_total,
                                "Skipping non-JSON provider stdout line"
                            );
                        }
                        if garbage_lines >= 8 {
                            return Err(format!(
                                "The agent printed 8 lines in a row that are not part of the conversation, so it was stopped. This usually comes from a wrapper script or shell startup file. Last output: {preview}"
                            ));
                        }
                        last_ignored = Some(preview);
                        None
                    }
                };
                consumed += newline + 1;
                self.scanned = 0;
                // Let a prompt-ready step release the allocation immediately
                // when it consumes the last frame. Clearing moves no bytes.
                if consumed == self.output.len() {
                    self.output.clear();
                    consumed = 0;
                }
                partial_started = None;
                parsed += 1;
                let Some(frame) = frame else {
                    self.poke_scope();
                    continue;
                };
                self.first_frame = true;
                let step = self.adapter.receive(frame)?;
                // Output often announces a command: move it soon.
                if step.only_text() {
                    self.streamed_to_scope();
                } else {
                    self.poke_scope();
                }
                self.provider_step_inner(step, false)?;
                startup_progress = Some(Instant::now());
            }
            // Move any unread suffix once per poll. `scanned` is already
            // relative to this suffix, including when it holds a partial line.
            if consumed != 0 {
                self.output.drain(..consumed);
            }
            if self.output.len() > READ_LIMIT {
                return Err("Provider stdout frame exceeds 128 MiB".into());
            }
            if !frames_ready
                && (stdin_closed.is_none() || self.stop.load(Ordering::Acquire))
                && self.adapter.queued_turn_pending()
            {
                self.stage_queued_turn()?;
            }
            // A complete reply already in the buffer can still settle its
            // outcome, even if it takes another pass to reach it.
            if !frames_ready {
                let now = Instant::now();
                self.expire_task_stops(now);
                while let Some(step) = self.adapter.expire_outcome(now) {
                    self.provider_step(step)?;
                }
                if self
                    .adapter
                    .observation_deadline()
                    .is_some_and(|at| at <= now)
                    && let Some(step) = self.adapter.observe(now)
                {
                    self.provider_step(step)?;
                }
            }
            if !frames_ready
                && !provider_exited
                && stdout.limit() != 0
                && closing.is_none()
                && let Some(event) = self
                    .login_probe
                    .as_mut()
                    .and_then(login_probe::Probe::completed)
            {
                let recovered = matches!(
                    &event,
                    Event::LoginRecovered { failure }
                        if self.login_recovery.as_ref() == Some(failure)
                            && self
                                .state
                                .lock()
                                .unwrap_or_else(|p| p.into_inner())
                                .error
                                .as_ref()
                                == Some(failure)
                );
                self.apply(event);
                if recovered && stdin_closed.is_none() {
                    self.adapter.login_recovered();
                    if self.adapter.queued_turn_pending() {
                        self.stage_queued_turn()?;
                    }
                }
                #[cfg(test)]
                (self.notify)(Update::LoginVerificationFinished { recovered });
            }
            if closing.is_none()
                && let Some(made) = self
                    .branching
                    .as_mut()
                    .and_then(branching::Branching::completed)
            {
                self.branch_settled(made);
            }
            // A command or provider frame from the same poll can start a
            // turn or carry the very record a metadata check would find.
            if !frames_ready {
                self.refresh_metadata()?;
            }
            // A permission mode the process can only take at launch restarts
            // it, once nothing is in flight to it or from it.
            if !frames_ready
                && !provider_exited
                && closing.is_none()
                && stdin_closed.is_none()
                && self.pending.is_empty()
                && self.output.is_empty()
                && !self.stop.load(Ordering::Acquire)
                && let Some(restart) = self.adapter.take_restart()
            {
                match restart {
                    Ok(restart) => {
                        self.restart = Some(restart);
                        return Ok(());
                    }
                    // The process stays in its mode; what was queued behind
                    // the turn the change waited on goes now.
                    Err(message) => self.provider_step(Step {
                        events: vec![Event::Error {
                            message,
                            fatal: false,
                        }],
                        ..Step::default()
                    })?,
                }
            }
            // Only a genuinely incomplete line is on the framing deadline.
            if provider_exited || frames_ready || self.output.is_empty() {
                partial_started = None;
            } else {
                let since = partial_started.get_or_insert_with(Instant::now);
                if since.elapsed() > IO_TIMEOUT {
                    return Err(with_ignored_output(
                        "Provider JSON frame remained incomplete or blocked for 30 seconds",
                        &last_ignored,
                    ));
                }
            }
            // Apply complete frames before settling. If only stdout closed,
            // preserve the grace period for a provider that is still exiting.
            let output_ended = if provider_exited {
                stdout.limit() == 0 && stderr.limit() == 0
            } else {
                stdout.limit() == 0 && (self.pending.is_empty() || stdin_closed.is_some())
            };
            if output_ended && !frames_ready {
                if !self.output.is_empty() {
                    return Err(with_ignored_output(
                        "Provider ended with an incomplete JSON line",
                        &last_ignored,
                    ));
                }
                // A courier can retry only with physical EOF. Exhausting the
                // snapshot alone does not prove every writer closed.
                self.output_read =
                    !provider_exited || matches!(stdout.get_mut().read(&mut [0]), Ok(0));
                if let Some(status) = self
                    .child
                    .as_mut()
                    .ok_or("Provider process unavailable")?
                    .observe_exit_within(PROTOCOL_EXIT_GRACE)
                    .map_err(|error| error.to_string())?
                {
                    if status.success() {
                        if closing.is_none()
                            && !self.stop.load(Ordering::Acquire)
                            && self.adapter.initialization_pending()
                        {
                            return Err(with_ignored_output(
                                "Provider exited before completing initialization",
                                &last_ignored,
                            ));
                        }
                        // A clean exit still lost any input it never read,
                        // unless all it left unread was the adapter's own
                        // requests for display data.
                        if self.pending.iter().any(|write| !write.expendable) {
                            return Err(stdin_closed.unwrap_or_else(|| {
                                "Provider exited before accepting queued input".into()
                            }));
                        }
                        return Ok(());
                    }
                    let report = exit_report(
                        self.child.as_ref().ok_or("Provider process unavailable")?,
                        status,
                    );
                    return Err(with_ignored_output(&report, &last_ignored));
                }
                return Err(with_ignored_output(
                    "Provider closed its protocol stream; process terminated to avoid an unobservable writer",
                    &last_ignored,
                ));
            }
            if !provider_exited
                && (!self.first_frame || self.adapter.initialization_pending())
                && self
                    .startup
                    .expired(self.started, startup_progress, Instant::now())
            {
                return Err(with_ignored_output(
                    if self.first_frame {
                        "Provider initialization timed out before the provider reported it was ready"
                    } else {
                        "Provider initialization timed out without a JSON protocol frame"
                    },
                    &last_ignored,
                ));
            }
            if !provider_exited
                && self
                    .write_started
                    .is_some_and(|at| at.elapsed() > IO_TIMEOUT)
            {
                return Err(
                    stdin_closed.unwrap_or_else(|| "Provider stdin stalled for 30 seconds".into())
                );
            }
            if !self.stop.load(Ordering::Acquire)
                && !provider_exited
                && stdin_closed.is_none()
                && stdout.limit() != 0
                && !frames_ready
                && self.pending.is_empty()
                && self.visible.load(Ordering::Acquire)
                && let Some(step) = self.adapter.refresh_visible_context(&|| {
                    self.retained_observer
                        .as_ref()
                        .is_none_or(|observer| (observer.connected)())
                        && self.visible.load(Ordering::Acquire)
                })
            {
                self.step(step)?;
            }
            self.retry_receipts();
            if self.dirty
                && self.visible.load(Ordering::Acquire)
                && self.last_present.elapsed() >= PRESENT_INTERVAL
            {
                self.dirty = false;
                self.last_present = Instant::now();
                (self.notify)(Update::Presentation);
            }
            self.publish_resident_metadata();
            if idle_close_granted {
                // Process the stop on the next pass without waiting for a wake.
                continue;
            }
            let timeout = if provider_exited
                || frames_ready
                || std::mem::take(&mut self.reads_on)
                || (self.queued <= QUEUE_BACKPRESSURE && !self.incoming.is_empty())
            {
                0
            } else if self.dirty && self.visible.load(Ordering::Acquire) {
                50
            } else if !self.first_frame
                || self.adapter.initialization_pending()
                || !self.output.is_empty()
                || self.write_started.is_some()
                || closing.is_some()
            {
                250
            } else {
                -1
            };
            let (poll_timeout, slack) = self.metadata_wait(timeout);
            let deadline = [
                self.adapter.outcome_deadline(),
                self.adapter.observation_deadline(),
                self.task_stop_deadline(),
            ]
            .into_iter()
            .flatten()
            .min();
            let slack = deadline.map_or(slack, |_| Duration::ZERO);
            let poll_timeout = Self::poll_timeout_at(poll_timeout, deadline, Instant::now());
            let mut fds = [
                libc::pollfd {
                    fd: self.wake.as_raw_fd(),
                    events: libc::POLLIN,
                    revents: 0,
                },
                libc::pollfd {
                    fd: if frames_ready || provider_exited || stdout.limit() == 0 {
                        -1
                    } else {
                        stdout.get_ref().as_raw_fd()
                    },
                    events: libc::POLLIN,
                    revents: 0,
                },
                libc::pollfd {
                    fd: if provider_exited || stderr.limit() == 0 {
                        -1
                    } else {
                        stderr.get_ref().as_raw_fd()
                    },
                    events: libc::POLLIN,
                    revents: 0,
                },
                libc::pollfd {
                    fd: if provider_exited || self.pending.is_empty() || stdin_closed.is_some() {
                        -1
                    } else {
                        stdin.as_raw_fd()
                    },
                    events: libc::POLLOUT,
                    revents: 0,
                },
                libc::pollfd {
                    fd: if provider_exited { -1 } else { exit_fd },
                    events: libc::POLLIN,
                    revents: 0,
                },
                #[cfg(target_os = "macos")]
                libc::pollfd {
                    fd: self
                        .child
                        .as_ref()
                        .and_then(|child| child.descendants.as_ref())
                        .map_or(-1, |tracker| tracker.fd()),
                    events: libc::POLLIN,
                    revents: 0,
                },
            ];
            // The -1 branch proves the parser drained every complete frame
            // and no partial line remains. It also covers a conversation
            // parked on a permission request, which cannot become prompt-ready.
            if timeout == -1 {
                self.reclaim_idle_frame_buffer();
            }
            if let Err(error) = crate::descriptor::poll_with_slack(&mut fds, poll_timeout, slack)
                && error.kind() != std::io::ErrorKind::Interrupted
            {
                return Err(error.to_string());
            }
            let mut buffer = [0u8; 8192];
            #[cfg(target_os = "macos")]
            if fds[5].revents != 0
                && let Some(tracker) = self
                    .child
                    .as_mut()
                    .and_then(|child| child.descendants.as_mut())
            {
                // The tracker remembers incomplete observation. The provider
                // transport can continue, with teardown proof unavailable.
                let _ = tracker.observe();
            }
            if fds[4].revents != 0 {
                provider_exited = true;
                self.fail_pending_acks();
                // The bounded drain replaces the late read used for a
                // provider we close ourselves. An inherited writer can stay
                // open without providing the EOF proof that read looks for.
                self.stdout_reserve = None;
                limit_to_buffered_pipe_bytes(&mut stdout)
                    .map_err(|error| format!("Provider stdout: {error}"))?;
                limit_to_buffered_pipe_bytes(&mut stderr)
                    .map_err(|error| format!("Provider stderr: {error}"))?;
            }
            if fds[0].revents != 0 {
                while self.wake.read(&mut buffer).is_ok_and(|n| n != 0) {}
            }
            self.report_command_stops();
            if !provider_exited
                && fds[3].revents != 0
                && let Some(write) = self.pending.front()
            {
                match stdin.write(&write.bytes[self.offset..]) {
                    Ok(0) => return Err("Provider closed stdin".into()),
                    Ok(n) => {
                        // Input can start a command before any output,
                        // such as a hook run on a submitted prompt.
                        self.poke_scope();
                        self.offset += n;
                        self.queued -= n;
                        if self.offset == write.bytes.len() {
                            if let Some(prompt) = &write.queued_turn {
                                self.adapter.queued_turn_written(prompt.request);
                            }
                            let flushed = self.pending.pop_front();
                            self.offset = 0;
                            self.write_started = if self.pending.is_empty() {
                                None
                            } else {
                                Some(Instant::now())
                            };
                            if let Some(flushed) = flushed {
                                self.complete_flushed(flushed.on_flush);
                            }
                        }
                    }
                    Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {}
                    // The provider closed its input, ordinarily by exiting.
                    // Its exit status and any final frames explain the
                    // failure instead of EPIPE.
                    // Nobody waits on the adapter's own requests for display
                    // data, so they no longer hold the actor busy either.
                    Err(e) if e.kind() == std::io::ErrorKind::BrokenPipe => {
                        self.drop_expendable_writes();
                        self.fail_pending_acks();
                        stdin_closed = Some(format!("Provider stdin: {e}"));
                    }
                    Err(e) => return Err(format!("Provider stdin: {e}")),
                }
            }
            // Drain the current batch before appending more stdout. A
            // continuous stream of short frames could otherwise keep an
            // outcome waiting indefinitely.
            if !frames_ready && (fds[1].revents != 0 || (provider_exited && stdout.limit() != 0)) {
                let available = buffer.len().min(READ_LIMIT + 1 - self.output.len());
                match stdout.read(&mut buffer[..available]) {
                    Ok(0) => stdout.set_limit(0),
                    Ok(n) => {
                        reserve_frame(&mut self.output, n)?;
                        self.output.extend_from_slice(&buffer[..n]);
                    }
                    Err(e) if !provider_exited && e.kind() == std::io::ErrorKind::WouldBlock => {}
                    Err(e) => return Err(format!("Provider stdout: {e}")),
                }
            }
            if fds[2].revents != 0 || (provider_exited && stderr.limit() != 0) {
                match stderr.read(&mut buffer) {
                    Ok(0) => stderr.set_limit(0),
                    Ok(n) => {
                        self.poke_scope();
                        for byte in &buffer[..n] {
                            if self.stderr.len() == super::execution::STDERR_KEPT {
                                self.stderr.pop_front();
                            }
                            self.stderr.push_back(*byte);
                        }
                    }
                    Err(e) if !provider_exited && e.kind() == std::io::ErrorKind::WouldBlock => {}
                    Err(e) => return Err(format!("Provider stderr: {e}")),
                }
            }
        }
    }
    /// Forgets the queued writes the provider can no longer read and nobody
    /// waits on: see [`Adapter::expendable_write`].
    pub(super) fn drop_expendable_writes(&mut self) {
        // The front write may be partly sent, and only its rest is queued.
        let mut sent = self.offset;
        if self.pending.front().is_some_and(|write| write.expendable) {
            self.offset = 0;
        }
        let mut unsent = 0;
        self.pending.retain(|write| {
            let already = std::mem::take(&mut sent);
            if write.expendable {
                unsent += write.bytes.len() - already;
            }
            !write.expendable
        });
        self.queued -= unsent;
        if self.pending.is_empty() {
            self.write_started = None;
        }
    }

    /// Returns the last non-expendable write staged since `pending_before`,
    /// falling back to the last staged write if all of them are expendable.
    pub(super) fn staged_flush_target(
        pending: &mut VecDeque<QueuedWrite>,
        pending_before: usize,
    ) -> Option<&mut QueuedWrite> {
        let target = (pending_before..pending.len())
            .rev()
            .find(|&index| !pending[index].expendable);
        if let Some(index) = target {
            pending.get_mut(index)
        } else if pending.len() > pending_before {
            pending.back_mut()
        } else {
            None
        }
    }

    /// Records any deferred review notes and acknowledges callers whose staged
    /// writes have now been flushed to the provider transport.
    pub(super) fn complete_flushed(&mut self, flushed: impl IntoIterator<Item = FlushedCommand>) {
        for command in flushed {
            match command {
                FlushedCommand::Acknowledge {
                    reply,
                    review_note,
                    hold_written,
                } => {
                    // The note says who answered only once the answer went.
                    if let Some(note) = review_note
                        && let Err(error) = self.record_note(*note)
                    {
                        tracing::warn!(%error, "cannot note who answered a prompt");
                    }
                    let _ = reply.send(Ok(()));
                    drop(hold_written);
                }
                FlushedCommand::NotifyWritten(written) => {
                    let _ = written.send(());
                }
            }
        }
    }

    /// Drops deferred command acknowledgements for writes that can no longer be
    /// flushed, so waiting callers fail fast with `Rejection::Unacknowledged`
    /// while leaving queued-write metadata intact for exit recovery.
    pub(super) fn fail_pending_acks(&mut self) {
        for write in &mut self.pending {
            write.on_flush.clear();
        }
    }

    pub(super) fn expire_task_stops(&mut self, now: Instant) {
        for (_, _, reply) in self
            .task_stops
            .extract_if(.., |(_, until, _)| *until <= now)
        {
            let _ = reply.send(Err(unacknowledged_command()));
        }
    }

    /// The conversation asked for with [`ActorCommand::BranchBefore`] was
    /// made, under this ID, or wasn't, for this reason.
    fn branch_settled(&mut self, made: Result<String, String>) {
        let answer = made.map_err(Rejection::Refused).map(|id| {
            self.apply(Event::Forked(id));
        });
        if let Some(asked) = self.branch_asked.take() {
            let _ = asked.send(answer);
        }
    }

    pub(super) fn task_stop_deadline(&self) -> Option<Instant> {
        self.task_stops.iter().map(|(_, until, _)| *until).min()
    }
    /// The provider read input or wrote more than text, so it may be about
    /// to start a command: move it to a leaf of its own soon.
    pub(super) fn poke_scope(&self) {
        if let Some(scope) = self.child.as_ref().and_then(|c| c.scope.as_ref()) {
            scope.poke();
        }
    }
    /// The provider wrote only text: it is at work, but is not announcing a
    /// command. An agent streams text most of the time it works.
    fn streamed_to_scope(&self) {
        if let Some(scope) = self.child.as_ref().and_then(|c| c.scope.as_ref()) {
            scope.streamed();
        }
    }

    /// Say so when the system stopped one of the provider's commands
    /// because memory ran out. The provider is still running.
    pub(super) fn report_command_stops(&mut self) {
        let stops = match self.child.as_ref().and_then(|child| child.scope.as_ref()) {
            Some(scope) => scope.take_command_stops(),
            None => return,
        };
        self.publish_command_stops(&stops);
    }

    pub(super) fn publish_command_stops(
        &mut self,
        stops: &[crate::daemon::process_scope::CommandStop],
    ) {
        if stops.is_empty() {
            return;
        }
        let report = command_stop_report(stops, self.command_stops);
        let notice = command_stop_notice(report.clone());
        self.command_stops += stops.len();
        // A notice at its place in the transcript, after the work under way
        // when the command was stopped. The conversation goes on, so this is
        // not its error, unless the transcript can't take the notice.
        if let Err(error) = self.record_note(notice) {
            tracing::warn!(%error, "cannot record a command stopped for memory in the transcript");
            self.apply(Event::Error {
                message: report,
                fatal: false,
            });
        }
    }

    /// Whether an answer given outside the conversation may go to the
    /// provider now: before its sender stopped waiting, while `expected` is
    /// pending exactly as read, and for that one request alone. Checked in
    /// the order the actor takes answers, so an answer given first in the
    /// conversation always wins.
    pub(super) fn guard_answer(
        &self,
        expected: &crate::chat::Request,
        answer: Option<&Command>,
        expires_at_ms: u64,
        guard: AnswerGuard,
    ) -> Result<(), &'static str> {
        if crate::chat::now_ms().is_none_or(|now| now >= expires_at_ms) {
            return Err(guard.late);
        }
        let pending = self
            .state
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .requests
            .iter()
            .any(|request| request.reads_as(expected));
        if !pending {
            return Err(crate::chat::REVIEW_SUPERSEDED);
        }
        let Some(raw) = self.request_ids.raw(&expected.id) else {
            return Err(crate::chat::REVIEW_SUPERSEDED);
        };
        // Leaving it for the person stays open to anyone.
        let action = match answer {
            None => return Ok(()),
            Some(Command::Answer { action, .. }) => action,
            Some(_) => return Err(crate::chat::PERSON_ONLY),
        };
        if !guard.by_person {
            return self.guard_non_person_answer(expected, action);
        }
        // The provider's reading of the answer is the one that counts.
        if self.adapter.answer_lasts(raw, action) == Some(true) {
            return Err(guard.lasting);
        }
        Ok(())
    }

    /// Refuses every command the ended actor never took up, then closes the
    /// queue, so that one sent from now on is refused as it is sent.
    pub(super) fn refuse_queued(&mut self, reason: &str) {
        self.fail_pending_acks();
        while let Ok(request) = self.incoming.try_recv() {
            match request {
                CommandRequest::Actor(command, reply) => {
                    if command.chooses_mode() {
                        self.mode_refused.store(true, Ordering::Release);
                    }
                    let _effects = InputEffects(match &command {
                        ActorCommand::RetainedProvider { effects, .. } => Some(effects.clone()),
                        _ => None,
                    });
                    let _ = reply.send(Err(Rejection::Refused(reason.into())));
                }
                CommandRequest::CloseIfIdle(request) => {
                    let _ = request.reply.send(Err(Rejection::Refused(reason.into())));
                }
            }
        }
        self.incoming = crossbeam_channel::never();
    }

    /// Whether an agent may give `action` to the request pending as
    /// `request_id`.
    fn guard_agent_answer(&self, request_id: &str, action: &str) -> Result<(), &'static str> {
        let state = self.state.lock().unwrap_or_else(|p| p.into_inner());
        let request = state
            .requests
            .iter()
            .find(|request| request.id == request_id)
            .ok_or(crate::chat::PROMPT_GONE)?;
        self.guard_non_person_answer(request, action)
    }

    /// Whether anyone but the person may give `action` to the request `shown`:
    /// only where a person needn't answer, and only for that request alone,
    /// both as the provider reads them under its own id. A request the
    /// provider doesn't know, or an action it wasn't shown with, is the
    /// person's.
    fn guard_non_person_answer(
        &self,
        shown: &crate::chat::Request,
        action: &str,
    ) -> Result<(), &'static str> {
        let asked = self
            .request_ids
            .raw_request(shown)
            .ok_or(crate::chat::PROMPT_GONE)?;
        if self.adapter.only_a_person_answers(&asked) != Some(false)
            || !shown.actions.iter().any(|choice| choice.id == action)
        {
            return Err(crate::chat::PERSON_ONLY);
        }
        match self.adapter.answer_lasts(&asked.id, action) {
            Some(false) => Ok(()),
            Some(true) => Err(crate::chat::REVIEW_LASTING),
            None => Err(crate::chat::PERSON_ONLY),
        }
    }

    /// Whether the provider reads `action` as refusing the open prompt shown
    /// as `shown`.
    fn answer_declines(&self, shown: &str, action: &str) -> bool {
        self.request_ids
            .raw(shown)
            .is_some_and(|raw| self.adapter.answer_declines(raw, action))
    }

    /// Names a prompt in `command` as the provider does, or says that the
    /// prompt no longer waits.
    fn address_to_provider(&self, command: &mut Command) -> Result<(), &'static str> {
        if let Command::Answer { request_id, .. } | Command::RevisePlan { request_id, .. } = command
        {
            *request_id = self
                .request_ids
                .raw(request_id)
                .ok_or(crate::chat::PROMPT_GONE)?
                .to_owned();
        }
        Ok(())
    }

    /// Takes down what a provider process that has ended asked.
    fn withdraw_requests(&mut self) {
        let mut state = self.state.lock().unwrap_or_else(|p| p.into_inner());
        if state.requests.is_empty() {
            return;
        }
        state.requests.clear();
        state.request_readings.clear();
        state.request_asked_at.clear();
        state.generation = state.generation.saturating_add(1);
        self.dirty = true;
        self.resident_dirty = true;
    }

    /// Returns whether this batch granted an idle close.
    pub(super) fn drain_commands(&mut self, closing: bool) -> Result<bool, String> {
        let mut idle_close_granted = false;
        for _ in 0..64 {
            // Backpressure applies to queued bytes, not to the mere existence of a
            // queued write: a provider that reads stdin only between turns keeps
            // `pending` non-empty for the whole turn, and refusing to drain there left
            // UI commands unacknowledged until the caller's 10 second timeout.
            if self.queued > QUEUE_BACKPRESSURE {
                break;
            }
            let Ok(request) = self.incoming.try_recv() else {
                break;
            };
            let (command, reply) = match request {
                CommandRequest::Actor(command, reply) => (command, reply),
                CommandRequest::CloseIfIdle(request) => {
                    if matches!(request.mode, IdleClose::Retirement { .. })
                        && !closing
                        && !self.stop.load(Ordering::Acquire)
                        && self
                            .native_holder
                            .as_ref()
                            .is_some_and(Holder::can_park_codex_on_idle)
                        && self.codex_parked_launch.is_some()
                        && {
                            let state = self.state.lock().unwrap_or_else(|p| p.into_inner());
                            state.generation == request.generation
                                && self.update_readiness(&state) == UpdateReadiness::Idle
                        }
                    {
                        match self.adapter.inspect_idle_retirement() {
                            Ok(Some(step)) => self.step(step)?,
                            Ok(None) => {}
                            Err(error) => {
                                tracing::debug!(%error, "provider idle inspection failed")
                            }
                        }
                    }
                    idle_close_granted |= self.grant_idle_close(request, closing);
                    continue;
                }
            };
            let (command, effects) = match command {
                ActorCommand::RetainedProvider {
                    run,
                    command,
                    decline_only,
                    by_agent,
                    effects,
                } => (
                    ActorCommand::Provider {
                        run,
                        command,
                        decline_only,
                        by_agent,
                    },
                    Some(effects),
                ),
                command => (command, None),
            };
            let effects = InputEffects(effects);
            let refuse = |error| reply.send(Err(Rejection::Refused(error)));
            if closing || self.stop.load(Ordering::Acquire) {
                if command.chooses_mode() {
                    self.mode_refused.store(true, Ordering::Release);
                }
                let _ = refuse("Chat is closing".into());
                continue;
            }
            if match &command {
                ActorCommand::CourierPrompt { .. } | ActorCommand::SendLimitHeldQueueNow => {
                    self.adapter.compaction_pending()
                }
                ActorCommand::IdleCompact(_) => {
                    self.adapter.first_model_pending()
                        || self.adapter.compaction_admission_pending()
                }
                _ => false,
            } {
                let _ = refuse(COMPACTION_PENDING.into());
                continue;
            }
            let tracked_compaction = match &command {
                ActorCommand::IdleCompact(request) => *request,
                _ => None,
            };
            let interactive_prompt = matches!(
                &command,
                ActorCommand::Provider {
                    run: None,
                    command: Command::Prompt { .. } | Command::Slash { .. },
                    ..
                }
            );
            let scoped_interrupt = matches!(command, ActorCommand::InterruptTurn { .. });
            let reader_interrupt = matches!(
                command,
                ActorCommand::Provider {
                    run: None,
                    command: Command::Interrupt,
                    ..
                }
            );
            let interrupted_run = match &command {
                ActorCommand::Interrupt { run, .. } => *run,
                _ => None,
            };
            // Who the stop this asks for is by, where it is one. The
            // person's Stop in the window reaches the conversation as the
            // reader's own command.
            let stops_turn = matches!(
                command,
                ActorCommand::Interrupt { .. }
                    | ActorCommand::InterruptTurn { .. }
                    | ActorCommand::Provider {
                        command: Command::Interrupt,
                        ..
                    }
            );
            let stop_by = match &command {
                ActorCommand::Interrupt { by, .. } | ActorCommand::InterruptTurn { by, .. } => {
                    by.clone()
                }
                _ if reader_interrupt => Some(crate::chat::StopCause::Person),
                _ => None,
            };
            let owner_interrupt = match command {
                ActorCommand::Interrupt {
                    by_owner: true,
                    including_subagents,
                    ..
                } => Some(including_subagents),
                _ => None,
            };
            // A steer the agent refuses, such as one that reaches a turn
            // before the provider has named it, is the courier's to retry,
            // not the conversation's error.
            let courier_steer = matches!(
                command,
                ActorCommand::CourierPrompt {
                    entry: CourierEntry::Steer,
                    ..
                }
            );
            let courier_prompt = matches!(
                command,
                ActorCommand::CourierPrompt {
                    entry: CourierEntry::Prompt,
                    ..
                }
            );
            let chosen_by_person = matches!(command, ActorCommand::ChooseMode(_));
            let mut written = None;
            let mut review_note = None;
            let (run, mut command) = match command {
                ActorCommand::RetainedProvider { .. } => {
                    unreachable!("retained inputs normalized above")
                }
                ActorCommand::ChooseMode(mode) => (None, Command::SetPermissionMode { mode }),
                ActorCommand::Reviewed(review) => {
                    let crate::chat::ReviewedAnswer {
                        expected,
                        answer,
                        declines,
                        note,
                        expires_at_ms,
                    } = *review;
                    let guard = AnswerGuard {
                        late: crate::chat::REVIEW_LATE,
                        lasting: crate::chat::REVIEW_LASTING,
                        by_person: false,
                    };
                    if let Err(reason) =
                        self.guard_answer(&expected, answer.as_ref(), expires_at_ms, guard)
                    {
                        let _ = refuse(reason.into());
                        continue;
                    }
                    // The provider's reading of the answer is the one that
                    // counts: the reviewer's note says what the answer does.
                    if let Some(Command::Answer { action, .. }) = &answer
                        && self.answer_declines(&expected.id, action) != declines
                    {
                        let _ = refuse(crate::chat::REVIEW_DECLINES_OTHERWISE.into());
                        continue;
                    }
                    match answer {
                        Some(answer) => {
                            review_note = Some(note);
                            (None, answer)
                        }
                        None => {
                            let _ = reply.send(self.record_note(note).map_err(Rejection::Refused));
                            continue;
                        }
                    }
                }
                ActorCommand::Note(note) => {
                    let _ = reply.send(self.record_note(*note).map_err(Rejection::Refused));
                    continue;
                }
                ActorCommand::Pending(pending) => {
                    let crate::chat::PendingAnswer {
                        expected,
                        answer,
                        expires_at_ms,
                    } = *pending;
                    let guard = AnswerGuard {
                        late: crate::chat::ANSWER_LATE,
                        lasting: crate::chat::ANSWER_LASTING,
                        by_person: true,
                    };
                    if let Err(reason) =
                        self.guard_answer(&expected, Some(&answer), expires_at_ms, guard)
                    {
                        let _ = refuse(reason.into());
                        continue;
                    }
                    // Nor a plan approved into a mode that edits unasked.
                    if let Command::Answer { action, .. } = &answer {
                        if !expected.answers_alone(action) {
                            let _ = refuse(crate::chat::ANSWER_LASTING.into());
                            continue;
                        }
                        // Only allowing or refusing this one request, as the
                        // provider reads the action: never one that ends
                        // the turn or that it reads neither way. A reading
                        // the provider gave when it asked and no longer
                        // gives is for a request it has let go of.
                        if self
                            .request_ids
                            .raw_request(&expected)
                            .and_then(|asked| self.adapter.plain_answer(&asked, action))
                            .is_none()
                        {
                            let forgotten = self
                                .state
                                .lock()
                                .unwrap_or_else(|p| p.into_inner())
                                .request_readings
                                .get(&expected.id)
                                .is_some_and(|reading| reading.answers.contains_key(action));
                            let _ = refuse(if forgotten {
                                crate::chat::REVIEW_SUPERSEDED.into()
                            } else {
                                crate::chat::ANSWER_NOT_PLAIN.into()
                            });
                            continue;
                        }
                    }
                    (None, answer)
                }
                ActorCommand::PinnedLaunchDirectory(response) => {
                    let result = if let Some(holder) = self.native_holder.as_mut() {
                        holder.pinned_launch_directory()
                    } else if let Some(child) = self.child.as_ref() {
                        match child.observed_exit_status() {
                            Ok(None) => child
                                .directory
                                .as_ref()
                                .ok_or(
                                    "This provider has no original launch-directory descriptor"
                                        .to_owned(),
                                )
                                .and_then(|directory| {
                                    let identity =
                                        crate::agent_execution::DirectoryIdentity::from_metadata(
                                            &directory
                                                .metadata()
                                                .map_err(|error| error.to_string())?,
                                        );
                                    super::super::protocol::validate_launch_directory(
                                        directory, identity,
                                    )?;
                                    Ok((identity, directory.clone()))
                                }),
                            Ok(Some(_)) => Err("Original provider process has exited".into()),
                            Err(error) => {
                                Err(format!("Cannot prove original provider is live: {error}"))
                            }
                        }
                    } else {
                        Err("This provider has no live owned launch-directory descriptor".into())
                    };
                    let _ = response.send(result);
                    let _ = reply.send(Ok(()));
                    continue;
                }
                ActorCommand::Provider {
                    run,
                    command,
                    decline_only,
                    by_agent,
                } => {
                    if by_agent
                        && let Command::Answer {
                            request_id, action, ..
                        } = &command
                        && let Err(reason) = self.guard_agent_answer(request_id, action)
                    {
                        let _ = refuse(reason.into());
                        continue;
                    }
                    if decline_only {
                        let state = self.state.lock().unwrap_or_else(|p| p.into_inner());
                        let valid = match &command {
                            Command::Answer {
                                request_id, action, ..
                            } => {
                                state.requests.iter().any(|request| {
                                    request.id == *request_id
                                        && request.actions.iter().any(|choice| choice.id == *action)
                                }) && self.answer_declines(request_id, action)
                            }
                            _ => false,
                        };
                        let gone = matches!(
                            &command,
                            Command::Answer { request_id, .. }
                                if self.request_ids.raw(request_id).is_none()
                        );
                        drop(state);
                        if gone {
                            let _ = refuse(crate::chat::PROMPT_GONE.into());
                            continue;
                        }
                        if !valid {
                            let _ = refuse(NOT_A_DECLINE.into());
                            continue;
                        }
                    }
                    match command {
                        // The schedule the daemon keeps is shown as the
                        // provider's own, whatever the provider is doing.
                        Command::ShowSchedule(schedule) => {
                            let owned = self
                                .state
                                .lock()
                                .unwrap_or_else(|p| p.into_inner())
                                .capabilities
                                .stops_schedule;
                            if !owned {
                                let _ = refuse(crate::chat::SCHEDULE_UNOWNED.into());
                                continue;
                            }
                            self.apply(Event::Schedule(schedule));
                            let _ = reply.send(Ok(()));
                            continue;
                        }
                        // A scheduled run waits for the conversation, as the
                        // courier's messages do.
                        Command::RunScheduled { .. }
                            if run.is_some()
                                || self.adapter.compaction_pending()
                                || !accepts_courier(
                                    &self.state.lock().unwrap_or_else(|p| p.into_inner()),
                                ) =>
                        {
                            let _ = refuse(COURIER_BUSY.into());
                            continue;
                        }
                        command => (run, command),
                    }
                }
                ActorCommand::CourierPrompt {
                    text,
                    entry,
                    written: courier_written,
                } => {
                    written = courier_written;
                    let state = self.state.lock().unwrap_or_else(|p| p.into_inner());
                    let refusal = match entry {
                        CourierEntry::Prompt => (!accepts_courier(&state)
                            || self.adapter.stop_unconfirmed())
                        .then_some(COURIER_BUSY),
                        CourierEntry::Steer => {
                            (!self.courier_may_steer(&state)).then_some(COURIER_NOT_STEERABLE)
                        }
                    };
                    drop(state);
                    if let Some(refusal) = refusal {
                        let _ = refuse(refusal.into());
                        continue;
                    }
                    (None, handle::courier_command(text, entry))
                }
                ActorCommand::IdleCompact(_) => {
                    let state = self.state.lock().unwrap_or_else(|p| p.into_inner());
                    if !accepts_courier(&state) {
                        let _ = refuse(COURIER_BUSY.into());
                        continue;
                    }
                    if !state.capabilities.compact {
                        let _ = refuse(COMPACT_UNSUPPORTED.into());
                        continue;
                    }
                    (None, Command::Compact)
                }
                ActorCommand::SendLimitHeldQueueNow => {
                    let state = self.state.lock().unwrap_or_else(|p| p.into_inner());
                    let accepts = accepts_prompt(&state)
                        && !self.adapter.stop_unconfirmed()
                        && self.adapter.limit_held_queue();
                    drop(state);
                    if !accepts {
                        let _ = refuse(LIMIT_HELD_QUEUE_GONE.into());
                        continue;
                    }
                    (None, Command::SendQueuedNow)
                }
                ActorCommand::UpdateSource(update) => {
                    let SourceUpdate {
                        source,
                        execution_console,
                        paired_holder,
                    } = *update;
                    let result = self
                        .native_holder
                        .as_mut()
                        .ok_or("Native holder is unavailable".to_string())
                        .and_then(|holder| {
                            holder.update_source(source, execution_console, paired_holder)
                        });
                    let failed = result.is_err();
                    let _ = reply.send(result.map_err(Rejection::Unacknowledged));
                    // A partial control reply must never be reused.
                    if failed {
                        return Err("Native ownership update was not acknowledged".into());
                    }
                    continue;
                }
                ActorCommand::StopTask(item) => {
                    // Whoever asked hears how it went. Nothing of it touches
                    // the turn, and a refusal leaves the conversation as is.
                    match self.adapter.stop_task(&item) {
                        Ok(step) => {
                            if let Some(PromptAcknowledgement::Pending(request)) =
                                &step.prompt_acknowledgement
                            {
                                let until = Instant::now() + COMMAND_ACKNOWLEDGEMENT;
                                self.task_stops.push((request.clone(), until, reply));
                            }
                            self.step(step)?;
                        }
                        Err(error) => {
                            let _ = refuse(error);
                        }
                    }
                    continue;
                }
                ActorCommand::BranchBefore { item, name } => {
                    if self.branch_asked.is_some() {
                        let _ = refuse(crate::chat::BRANCH_UNDER_WAY.into());
                        continue;
                    }
                    let asked = self.adapter.branch_before(&item, &name).and_then(|step| {
                        if let Some(branch) = self.adapter.take_branch() {
                            self.branching
                                .as_mut()
                                .ok_or_else(|| crate::chat::protocol::BRANCH_FAILED.to_owned())?
                                .start(branch)?;
                        }
                        Ok(step)
                    });
                    match asked {
                        Ok(step) => {
                            self.branch_asked = Some(reply);
                            self.step(step)?;
                        }
                        // Its asker's to be told, and no failure of this
                        // conversation.
                        Err(error) => {
                            let _ = refuse(error);
                        }
                    }
                    continue;
                }
                interrupt @ (ActorCommand::Interrupt { .. }
                | ActorCommand::InterruptTurn { .. }) => {
                    let including_subagents = match interrupt {
                        ActorCommand::Interrupt {
                            run,
                            including_subagents,
                            by_owner: _,
                            by: _,
                        } => {
                            if run.is_some_and(|run| self.execution.active() != Some(run)) {
                                let _ = refuse(RUN_NO_LONGER_ACTIVE.into());
                                continue;
                            }
                            including_subagents
                        }
                        ActorCommand::InterruptTurn { generation, by: _ } => {
                            let state = self.state.lock().unwrap_or_else(|p| p.into_inner());
                            let turn = active_parent_turn(&state);
                            if turn != Some(generation) || self.execution.active().is_some() {
                                // With no turn under way there is nothing left
                                // to stop. Another one isn't the caller's.
                                let _ = if turn.is_none() {
                                    reply.send(Ok(()))
                                } else {
                                    refuse(ANOTHER_TURN.into())
                                };
                                continue;
                            }
                            false
                        }
                        _ => unreachable!(),
                    };
                    if !including_subagents {
                        let state = self.state.lock().unwrap_or_else(|p| p.into_inner());
                        let affected: Vec<_> = state
                            .subagents
                            .iter()
                            .filter(|agent| agent.stopped_by_interrupt(&state.capabilities))
                            .map(super::super::HeldSubagent::of)
                            .collect();
                        if !affected.is_empty() {
                            let _ = refuse(interrupt_refusal(&affected.iter().collect()));
                            continue;
                        }
                    }
                    (None, Command::Interrupt)
                }
                #[cfg(target_os = "macos")]
                ActorCommand::VerifyUpdateRelease => {
                    let result = self
                        .native_holder
                        .as_ref()
                        .ok_or_else(|| "Missing native holder".to_owned())
                        .and_then(super::super::native_holder::Holder::verify_update_release);
                    let _ = reply.send(result.map_err(Rejection::Refused));
                    continue;
                }
                ActorCommand::CheckUpdateReadiness(readiness) => {
                    let state = self.state.lock().unwrap_or_else(|p| p.into_inner());
                    let _ = readiness.send(self.update_readiness(&state));
                    let _ = reply.send(Ok(()));
                    continue;
                }
                ActorCommand::GoalStayedBehind(goal) => {
                    let step = self.adapter.goal_stayed_behind(goal);
                    let _ = reply.send(Ok(()));
                    self.step(step)?;
                    continue;
                }
                ActorCommand::ModeWait(wait) => {
                    let _ = wait.send(self.adapter.mode_wait());
                    let _ = reply.send(Ok(()));
                    continue;
                }
            };
            // Checked here, in the order the provider hears it, so an answer
            // to a prompt that has since gone never reaches another.
            if let Err(reason) = self.address_to_provider(&mut command) {
                let _ = refuse(reason.into());
                continue;
            }
            if matches!(
                command,
                Command::LoadEarlier | Command::LoadLater | Command::Refresh | Command::Seek { .. }
            ) {
                match page_command(&self.store, &command) {
                    Ok(store::PageResult::Cached) => {
                        self.touch();
                        self.apply(Event::HistoryRecovered);
                        let _ = reply.send(Ok(()));
                        continue;
                    }
                    Ok(store::PageResult::AlreadyAtEdge) => {
                        self.touch();
                        let _ = reply.send(Ok(()));
                        continue;
                    }
                    Ok(store::PageResult::AskProvider) => {
                        self.touch();
                        // An earlier page asked for to fill the window is
                        // still on its way, and it answers the reader too:
                        // a second request would be refused as a second load.
                        if command == Command::LoadEarlier
                            && self
                                .state
                                .lock()
                                .unwrap_or_else(|p| p.into_inner())
                                .history_loading
                            && self
                                .store
                                .lock()
                                .unwrap_or_else(|p| p.into_inner())
                                .adopt_fill()
                        {
                            let _ = reply.send(Ok(()));
                            continue;
                        }
                    }
                    Err(error) => {
                        let _ = refuse(error);
                        continue;
                    }
                }
            }
            let login_recovery = if let Command::ResumeAfterLogin { failure, .. } = &command {
                let state = self.state.lock().unwrap_or_else(|p| p.into_inner());
                // The adapter decides whether its own provider's sign-in
                // failed; this only refuses what is no sign-in failure at all.
                if state.error.as_ref() != Some(failure)
                    || !crate::agent::Provider::ALL
                        .into_iter()
                        .any(|provider| super::super::requires_sign_in(provider, failure))
                    || state.busy
                    || state.waiting
                    || !state.requests.is_empty()
                    || state.exited
                    || !state.ready
                {
                    let _ = refuse(
                        "The sign-in failure changed or the conversation is no longer idle".into(),
                    );
                    continue;
                }
                Some(failure.clone())
            } else {
                None
            };
            let command = if interactive_prompt {
                let state = self.state.lock().unwrap_or_else(|p| p.into_inner());
                meets_turn(&state, self.adapter.stop_unconfirmed(), command)
            } else {
                command
            };
            // A prompt made during a turn steers or queues into it; only one
            // made between turns starts a turn, and only that one may say the
            // conversation is waiting for it over what the provider last said.
            let starts_turn = matches!(
                &command,
                Command::Prompt { .. } | Command::RunScheduled { .. }
            ) && !self.state.lock().unwrap_or_else(|p| p.into_inner()).busy;
            // A scheduled run the provider refuses waits for the next idle
            // moment; the conversation has nothing to show for it.
            let scheduled_run = matches!(&command, Command::RunScheduled { .. });
            let clears_pending_scheduled = starts_turn
                || matches!(
                    &command,
                    Command::Compact
                        | Command::Slash { .. }
                        | Command::StartQueued { .. }
                        | Command::SendQueuedNow
                        | Command::ResumeAfterLogin { .. }
                );
            if run.is_some() {
                let state = self.state.lock().unwrap_or_else(|p| p.into_inner());
                if matches!(&command, Command::Prompt { .. })
                    && (!accepts_prompt(&state)
                        || self.adapter.compaction_pending()
                        || self.adapter.stop_unconfirmed())
                {
                    let _ = refuse(RUN_BUSY.into());
                    continue;
                }
            }
            let authorizes_work = match &command {
                Command::Prompt { .. }
                | Command::RunScheduled { .. }
                | Command::Compact
                | Command::Slash { .. }
                | Command::StartQueued { .. }
                | Command::SendQueuedNow
                | Command::Branch { .. }
                | Command::SetPermissionMode { .. } => true,
                Command::UpdatePermissionSettings { .. } => true,
                // No turn, but the provider still spends the account on it.
                Command::SideQuestion(_) => true,
                Command::Answer {
                    request_id, action, ..
                } => !self.adapter.answer_declines(request_id, action),
                // The files that go with it are sent as a prompt.
                Command::RevisePlan { attachments, .. } => !attachments.is_empty(),
                _ => false,
            };
            if authorizes_work
                && let Some(context) = &self.launch_context
                && let Err(error) = context.verify_directory(&self.working_directory)
            {
                let _ = refuse(error);
                continue;
            }
            if authorizes_work
                && let Some(scope) = &self.launch_account_scope
                && let Err(error) = scope.revalidate()
            {
                let _ = refuse(error);
                continue;
            }
            let loads_earlier = command == Command::LoadEarlier;
            // A side question's refusal is its asker's to show beside the
            // composer, not the conversation's error.
            let side_question = matches!(command, Command::SideQuestion(_));
            let was_selecting_first_model = self.adapter.first_model_pending();
            if matches!(command, Command::SetPermissionMode { .. }) {
                // Whoever asks reads only the answer to this.
                let mut state = self.state.lock().unwrap_or_else(|p| p.into_inner());
                state.refused_permission_mode = None;
            }
            let prepared = if scoped_interrupt {
                self.adapter.interrupt_interactive_turn()
            } else if let Some(subagents) = owner_interrupt {
                self.adapter.interrupt_by_owner(interrupted_run, subagents)
            } else if let Some(run) = interrupted_run {
                self.adapter.interrupt_run(run)
            } else if reader_interrupt {
                self.adapter.interrupt_by_reader()
            } else if tracked_compaction.is_some() {
                self.adapter.tracked_compaction()
            } else if courier_steer {
                self.adapter.courier_steer(command)
            } else if courier_prompt {
                self.adapter.courier_prompt(command)
            } else {
                match run {
                    Some(run) => self.adapter.command_for_run(run, command),
                    None if matches!(command, Command::Interrupt) => {
                        self.adapter.interrupt_for_daemon()
                    }
                    None => match command {
                        Command::SetPermissionMode { mode } if chosen_by_person => {
                            self.adapter.mode_chosen_by_person(mode)
                        }
                        command => self.adapter.command(command),
                    },
                }
            };
            match prepared {
                Ok(step) => {
                    // A message only given to the provider's queue has
                    // started nothing that would end again.
                    let starts_turn = starts_turn && !step.prompt_queued;
                    // A stop no one is named for is no earlier one's, and a
                    // turn this starts isn't the turn an earlier stop was
                    // for, even one that ended without a marker.
                    if stops_turn {
                        let currently_busy =
                            self.state.lock().unwrap_or_else(|p| p.into_inner()).busy;
                        self.stops.note_stop(stop_by, currently_busy);
                    } else if starts_turn {
                        self.stops.note_turn_started();
                    }
                    let prompt_request = match &step.prompt_acknowledgement {
                        Some(PromptAcknowledgement::Pending(request)) if interactive_prompt => {
                            Some(request.clone())
                        }
                        _ => None,
                    };
                    if let Some(failure) = login_recovery.as_ref()
                        && let Some(version) = self
                            .adapter
                            .provider_metadata()
                            .into_antigravity_login_version()
                    {
                        let result = self
                            .login_probe
                            .as_mut()
                            .ok_or_else(|| {
                                "The running Antigravity account could not be verified".to_owned()
                            })
                            .and_then(|probe| probe.start(failure.clone(), &version));
                        if let Err(error) = result {
                            let _ = refuse(error);
                            continue;
                        }
                    }
                    effects.possible();
                    if login_recovery.is_some() {
                        self.login_recovery = login_recovery;
                    }
                    if let Some(request) = tracked_compaction {
                        self.tracked_compaction = Some(request);
                    }
                    if scheduled_run {
                        self.pending_scheduled_turn = true;
                    } else if clears_pending_scheduled {
                        self.pending_scheduled_turn = false;
                    }
                    let pending_before = self.pending.len();
                    let result = self.step(step);
                    if result.is_err() {
                        self.pending_scheduled_turn = false;
                    }
                    // Busy before the caller hears back, so whoever checks
                    // for an idle conversation next sees this turn.
                    let started = starts_turn && result.is_ok();
                    if started {
                        self.apply(Event::Status {
                            busy: true,
                            detail: "Waiting for provider turn".into(),
                        });
                    }
                    if result.is_ok()
                        && !was_selecting_first_model
                        && self.adapter.first_model_pending()
                    {
                        self.first_model_reply = Some(reply);
                    } else if let Some(request) = prompt_request.filter(|_| result.is_ok()) {
                        // A provider need not answer every request, such as
                        // one a session change retired. The oldest goes
                        // first, its outcome unknown.
                        if self.prompt_replies.len() == MAX_PROMPT_REPLIES {
                            self.prompt_replies.pop_front();
                        }
                        self.prompt_replies.push_back((request, reply));
                    } else if result.is_ok()
                        && courier_steer
                        && self.adapter.courier_steer_pending()
                    {
                        // Delivered only once the provider says it took it.
                        self.courier_reply = Some(reply);
                        self.publish_activity();
                        if let Some(written) = written.take() {
                            if let Some(write) =
                                Self::staged_flush_target(&mut self.pending, pending_before)
                            {
                                write.on_flush.push(FlushedCommand::NotifyWritten(written));
                            } else {
                                let _ = written.send(());
                            }
                        }
                    } else if result.is_ok()
                        && let Some(write) =
                            Self::staged_flush_target(&mut self.pending, pending_before)
                    {
                        // Wait until the command's last non-expendable staged
                        // frame has flushed to the provider before recording
                        // any review note or acknowledging the caller.
                        write.on_flush.push(FlushedCommand::Acknowledge {
                            reply,
                            review_note: review_note.take().map(Box::new),
                            hold_written: written.take(),
                        });
                    } else {
                        // The note says who answered only once the answer went.
                        if result.is_ok()
                            && let Some(note) = review_note.take()
                            && let Err(error) = self.record_note(note)
                        {
                            tracing::warn!(%error, "cannot note who answered a prompt");
                        }
                        let _ = reply.send(result.clone().map_err(Rejection::Unacknowledged));
                    }
                    result?;
                    if self.output.is_empty() && self.adapter.queued_turn_pending() {
                        self.stage_queued_turn()?;
                    }
                    if started {
                        self.publish_activity();
                    }
                }
                Err(message) => {
                    if loads_earlier {
                        // The fill that follows must not ask again for the
                        // page the reader was just refused.
                        self.store
                            .lock()
                            .unwrap_or_else(|p| p.into_inner())
                            .history_failed();
                        self.apply(Event::HistoryError(message.clone()));
                    } else if scoped_interrupt {
                        // Whoever asked is told that nothing was stopped; the
                        // conversation goes on as it was.
                        tracing::debug!(%message, "the provider stopped no turn for a follow-up");
                    } else if courier_steer {
                        // The courier delivers the messages after the turn
                        // instead; the conversation has nothing to show.
                        tracing::debug!(%message, "the provider refused a courier steer");
                    } else if scheduled_run {
                        tracing::debug!(%message, "the provider refused a scheduled run");
                    } else if message == crate::chat::failure::delivery::TURN_BEGAN {
                        // Whoever sent it is told, and may hold it for the next
                        // turn; the one under way has not failed.
                        tracing::debug!("a message met a turn that had just begun");
                    } else if !side_question && login_recovery.is_none() {
                        self.apply(Event::Error {
                            message: message.clone(),
                            fatal: false,
                        });
                    }
                    let _ = refuse(message);
                }
            }
        }
        if !closing && !idle_close_granted {
            self.fill_history()?;
        }
        Ok(idle_close_granted)
    }

    pub(super) fn grant_idle_close(&mut self, request: IdleCloseRequest, closing: bool) -> bool {
        let state = self.state.lock().unwrap_or_else(|p| p.into_inner());
        let retirement = matches!(request.mode, IdleClose::Retirement { .. });
        let mut codex_parked = None;
        // Only a proved idle actor can return the retryable generation-change
        // receipt. A stale generation must not hide new work or pending I/O.
        // A retirement is opportunistic, so its caller hears a decline as an
        // ungranted close rather than an error.
        let decline = |reason: String| {
            if retirement {
                Ok(IdleCloseOutcome::Changed)
            } else {
                Err(Rejection::Refused(reason))
            }
        };
        let now = crate::chat::now_ms().unwrap_or_default();
        let readiness = self.update_readiness(&state);
        let result = if closing || self.stop.load(Ordering::Acquire) {
            Err(Rejection::Refused("Chat is closing".into()))
        } else if readiness == UpdateReadiness::Unready {
            Ok(IdleCloseOutcome::Unready)
        } else if readiness != UpdateReadiness::Idle {
            decline(idle_close_refusal(readiness, &state))
        } else if self.adapter.next_turn_due() {
            Ok(IdleCloseOutcome::Unready)
        } else if retirement
            && (!self.adapter.can_reopen_after_idle_retirement()
                || self
                    .native_holder
                    .as_ref()
                    .is_some_and(|holder| !holder.can_park_codex_on_idle()))
        {
            decline("The provider has no exact idle resume".into())
        } else if (retirement || matches!(request.mode, IdleClose::Capacity(_)))
            && state.background_tasks != 0
        {
            decline("The provider reports background tasks that closing would end".into())
        } else if (retirement || matches!(request.mode, IdleClose::Capacity(_)))
            && (state.schedule.pending(now) || self.adapter.timer_pending())
        {
            decline("The provider has scheduled work that closing would cancel".into())
        } else if (retirement || matches!(request.mode, IdleClose::Capacity(_)))
            && !state.queued_messages.is_empty()
        {
            decline("The provider still has queued messages".into())
        } else if (retirement || matches!(request.mode, IdleClose::Capacity(_)))
            && (self.adapter.outcome_pending() || self.adapter.control_pending())
        {
            decline("The provider still owes a response".into())
        } else if let IdleClose::Retirement { expires_at, .. } = request.mode
            // The boot clock is shared with the daemon, whose deadline this is.
            && !crate::process::clock::since_boot().is_ok_and(|now| now < expires_at)
        {
            decline("Idle provider retirement expired".into())
        } else if matches!(
            request.mode,
            // A retained chat's switch that leaves nothing running is a
            // default close.
            IdleClose::AccountSwitch(_) | IdleClose::Default
        ) && self.adapter.mode_pending()
        {
            // The conversation goes on in the mode it shows. The answer changes
            // that, and the switch can be asked for from there. Whoever tells
            // a person of this asks [`Handle::mode_wait`] what it waits for.
            Ok(IdleCloseOutcome::Changed)
        } else if state.generation == request.generation
            && retirement
            && self.native_holder.is_some()
        {
            codex_parked = self.codex_park_proof(&state, request.mode);
            Ok(if codex_parked.is_some() {
                IdleCloseOutcome::Granted
            } else {
                IdleCloseOutcome::Changed
            })
        } else if state.generation == request.generation {
            Ok(IdleCloseOutcome::Granted)
        } else {
            Ok(IdleCloseOutcome::Changed)
        };
        let granted = matches!(result, Ok(IdleCloseOutcome::Granted));
        let _guard = request
            .acknowledgement
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        if Instant::now() >= request.deadline || request.reply.try_send(result).is_err() || !granted
        {
            return false;
        }
        if let Some(detached) = request.mode.detached_work() {
            self.detached_work.decide(detached);
        }
        if request.carry_limit_queue && self.adapter.limit_held_queue() {
            self.carried_limit_queue = true;
        }
        if matches!(request.mode, IdleClose::AccountSwitch(_))
            && matches!(
                state.native_continuity,
                super::super::NativeContinuity::Durable { .. }
            )
        {
            self.retain_cleanup_receipt.store(true, Ordering::Release);
        }
        if retirement {
            self.codex_parked_proof = codex_parked;
            self.provider_parked.store(true, Ordering::Release);
        }
        if self.native_installed.load(Ordering::Acquire) {
            self.release_native.store(true, Ordering::Release);
        }
        self.stop.store(true, Ordering::Release);
        true
    }

    pub(super) fn codex_park_proof(
        &self,
        state: &Snapshot,
        mode: IdleClose,
    ) -> Option<super::super::native_holder::CodexParkedProof> {
        if mode.detached_work() != Some(DetachedWork::Spare) {
            return None;
        }
        let launch = self.codex_parked_launch.as_ref()?;
        let policy = self.adapter.provider_metadata().codex_idle_policy()?;
        let thread = self
            .confirmed_session
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .clone()?;
        Some(launch.park(
            thread,
            state.selected_model.clone(),
            state.reasoning.clone(),
            policy,
        ))
    }
    /// Asks the provider for the earlier page the transcript window has room
    /// for, which no reader asked for; see [`Store::fill`].
    ///
    /// Only while someone has the conversation shown: the host reads windows
    /// of conversations nobody shows, and a page arriving there would change
    /// the generation that its release and retirement checks hold.
    ///
    /// While pages are read on, as many as fit in [`READ_ON_SLICE`]: what the
    /// provider says and what people do is attended to between two slices.
    /// Only one page while a message from the provider is arriving, a piece of
    /// which is read between slices.
    pub(super) fn fill_history(&mut self) -> Result<(), String> {
        let started = Instant::now();
        while self.fill_page()? {
            if started.elapsed() >= READ_ON_SLICE || !self.output.is_empty() {
                self.reads_on = true;
                break;
            }
        }
        Ok(())
    }
    /// Whether a page was asked for and has arrived.
    fn fill_page(&mut self) -> Result<bool, String> {
        if self.stop.load(Ordering::Acquire)
            || !self.visible.load(Ordering::Acquire)
            || self.queued > QUEUE_BACKPRESSURE
            || self
                .state
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .history_loading
        {
            return Ok(false);
        }
        let asked = {
            let mut store = self.store.lock().unwrap_or_else(|p| p.into_inner());
            let asked = store.fill_is_asked_for();
            if !store.fill() {
                return Ok(false);
            }
            asked
        };
        let page = if asked {
            // However much has to be read for it.
            self.adapter.command(Command::LoadEarlier).map(Some)
        } else {
            self.adapter.fill_earlier()
        };
        match page {
            Ok(None) => {
                self.store
                    .lock()
                    .unwrap_or_else(|p| p.into_inner())
                    .history_put_off();
                Ok(false)
            }
            Ok(Some(step)) => {
                let arrived = step
                    .events
                    .iter()
                    .any(|event| matches!(event, Event::History { .. }));
                // A provider may decline without saying so, as one with no
                // history to page yet does.
                let answered = step.events.iter().any(|event| {
                    matches!(
                        event,
                        Event::History { .. }
                            | Event::HistoryLoading(true)
                            | Event::HistoryError(_)
                    )
                });
                self.step(step)?;
                if !answered {
                    self.store
                        .lock()
                        .unwrap_or_else(|p| p.into_inner())
                        .history_failed();
                }
                Ok(arrived)
            }
            // Nobody asked for this page, so its failure is nobody's error.
            // The reader can still ask for it, and hear why it failed.
            Err(error) => {
                tracing::debug!(%error, "No earlier history to fill the transcript window");
                self.store
                    .lock()
                    .unwrap_or_else(|p| p.into_inner())
                    .history_failed();
                Ok(false)
            }
        }
    }
    pub(super) fn update_readiness(&self, state: &Snapshot) -> UpdateReadiness {
        if !state.ready
            || state.exited
            || !self.pending.is_empty()
            || !self.output.is_empty()
            || self.adapter.compaction_pending()
            || self.adapter.first_model_pending()
            || self.adapter.queue_pending()
            // Closed now, the provider could go on with what was stopped the
            // next time it opens the conversation. A turn under way keeps it
            // open by itself.
            || (self.adapter.stop_unconfirmed() && !state.busy)
        {
            UpdateReadiness::Unready
        } else if state.holds_work() {
            UpdateReadiness::Busy
        } else {
            UpdateReadiness::Idle
        }
    }

    pub(super) fn observe_update(&self) {
        let state = self.state.lock().unwrap_or_else(|p| p.into_inner());
        let generation = state.generation;
        let observed = self.observe_next.swap(false, Ordering::AcqRel);
        // Host acknowledgement takes host -> state. Never notify under state.
        drop(state);
        if observed {
            (self.notify)(Update::Observed { generation });
        }
    }
    /// Reads what an exited provider wrote after the read loop ended, up to
    /// its end, and applies its frames. `output_read` once the end is
    /// reached and every frame was applied; a process the provider left
    /// holding the pipe keeps it unread past [`REMAINING_OUTPUT_WAIT`].
    pub(super) fn read_remaining_output(&mut self) {
        use std::io::Read;
        let Some(mut stdout) = self.stdout_reserve.take() else {
            return;
        };
        let deadline = Instant::now() + REMAINING_OUTPUT_WAIT;
        let mut buffer = [0u8; 64 * 1024];
        let ended = loop {
            match stdout.read(&mut buffer) {
                Ok(0) => break true,
                Ok(read) if self.output.len() + read <= READ_LIMIT => {
                    self.output.extend_from_slice(&buffer[..read]);
                }
                Ok(_) => break false,
                Err(error) if error.kind() == std::io::ErrorKind::Interrupted => {}
                Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                    if Instant::now() >= deadline {
                        break false;
                    }
                    thread::sleep(Duration::from_millis(10));
                }
                Err(_) => break false,
            }
        };
        let output = std::mem::take(&mut self.output);
        self.scanned = 0;
        let mut lines = output.split(|byte| *byte == b'\n').peekable();
        let mut applied = true;
        while let Some(line) = lines.next() {
            if lines.peek().is_none() {
                // What follows the last newline is an unfinished frame.
                applied &= line.is_empty();
                break;
            }
            if line.is_empty() {
                continue;
            }
            let Ok(frame) = serde_json::from_slice(line) else {
                continue;
            };
            match self.adapter.receive(frame) {
                Ok(step) => {
                    if self.provider_step(step).is_err() {
                        applied = false;
                    }
                }
                Err(_) => {
                    applied = false;
                    break;
                }
            }
        }
        self.output_read = ended && applied;
    }

    pub(super) fn provider_step(&mut self, step: Step) -> Result<(), String> {
        self.provider_step_inner(step, true)
    }

    pub(super) fn provider_step_inner(
        &mut self,
        mut step: Step,
        stage_queued: bool,
    ) -> Result<(), String> {
        // An account report is not output of this conversation, so it does
        // not mark an offscreen pane as having something new to read.
        let observed = step.events.iter().any(|event| {
            !matches!(
                event,
                Event::AccountUsage(_)
                    | Event::AgentAddress(_)
                    | Event::PromptCache(_)
                    | Event::SideAnswer(_)
            )
        });
        let login_recovered = !self.stop.load(Ordering::Acquire)
            && self.login_recovery.as_ref().is_some_and(|pending| {
                step.events.iter().any(|event| {
                    matches!(event, Event::LoginRecovered { failure } if failure == pending)
                })
            })
            && self
                .state
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .error
                .as_ref()
                == self.login_recovery.as_ref();
        let identity = step.events.iter().rev().find_map(|event| match event {
            Event::Session { id, .. } => Some(Some(id.clone())),
            Event::Reset { .. } => Some(None),
            _ => None,
        });
        #[cfg(target_os = "macos")]
        if let Some(Some(_)) = &identity
            && let Some(peer) = self.native_peer.as_ref()
            && let Some(holder) = self.native_holder.as_mut()
            && self.adapter.server_identity().is_some_and(|server| {
                super::super::native_holder::codex_version(&server.user_agent).is_none()
            })
            && !self.reconnect_only_reported
            && let Err(error) = holder.observe_update_server(peer)
        {
            tracing::warn!(%error, "native app-server did not provide update release evidence");
        }
        if let Some(Some(thread)) = &identity
            && self.native_holder.is_some()
            && let Some(identity) = self.adapter.server_identity()
            && super::super::native_holder::codex_version(&identity.user_agent).is_none()
            && !std::mem::replace(&mut self.reconnect_only_reported, true)
        {
            // Without a version there is nothing to recognize the server by
            // later, so its holder ends it when the daemon's connection is
            // lost. Say which conversation that leaves without continuity.
            tracing::warn!(
                %thread,
                user_agent = %identity.user_agent,
                "This Codex server doesn't say which version it is; this conversation's \
                 server ends if the daemon exits or restarts, and the conversation then \
                 resumes from disk without its running turn"
            );
        }
        // The holder keeps one conversation for good. One that was never used
        // gets its thread, and with it another ID, only once it starts.
        if let Some(Some(thread)) = &identity
            && self.adapter.thread_loaded()
            && let Some(holder) = &mut self.native_holder
            && let Some(identity) = self.adapter.server_identity()
            && let Some(version) = super::super::native_holder::codex_version(&identity.user_agent)
        {
            let process = self
                .native_peer
                .clone()
                .ok_or("Missing verified app-server peer")?;
            holder.confirm(thread.clone(), identity.clone(), process)?;
            // Durable continuity is a claim about this thread. Name it first,
            // so nobody can observe the claim without its conversation.
            *self
                .confirmed_session
                .lock()
                .unwrap_or_else(|p| p.into_inner()) = Some(thread.clone());
            self.state
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .native_continuity = super::super::NativeContinuity::Durable {
                provider_version: version.to_owned(),
            };
            self.dirty = true;
        }
        if self.adapter.queued_turn_pending() {
            // Save the complete predecessor evidence before attempting its
            // control writes or preparing the next prompt. The busy
            // projection and exact queued input stay in place here.
            let writes = std::mem::take(&mut step.writes);
            self.apply_step(step, identity)?;
            self.stage_writes(writes)?;
            if stage_queued {
                self.stage_queued_turn()?;
            }
        } else {
            self.apply_step(step, identity)?;
            if login_recovered
                && !self.stop.load(Ordering::Acquire)
                && self.login_recovery.is_none()
                && self
                    .state
                    .lock()
                    .unwrap_or_else(|p| p.into_inner())
                    .error
                    .is_none()
            {
                self.adapter.login_recovered();
                if stage_queued && self.adapter.queued_turn_pending() {
                    self.stage_queued_turn()?;
                }
            }
        }
        if observed {
            self.observe_update();
        }
        Ok(())
    }
    pub(super) fn step(&mut self, step: Step) -> Result<(), String> {
        if matches!(step.held_prompt, Some(HeldPrompt::Turn(_))) {
            return self.project_queued_turn(step);
        }
        self.apply_step(step, None)
    }
    pub(super) fn settle_compaction(
        &mut self,
        mut outcome: crate::agent_execution::CompactionOutcome,
    ) {
        use crate::agent_execution::CompactionOutcome::{Completed, Failed, Unconfirmed};
        if let Some(request) = self.tracked_compaction.take() {
            const MAX_REASON_BYTES: usize = 2048;
            match &mut outcome {
                Failed(reason) | Unconfirmed(reason) => {
                    reason.truncate(reason.floor_char_boundary(MAX_REASON_BYTES));
                }
                Completed => {}
            }
            let mut receipts = self
                .compaction_receipts
                .lock()
                .unwrap_or_else(|p| p.into_inner());
            if receipts.outcomes.len() == 32 {
                receipts.outcomes.pop_front();
            }
            receipts.outcomes.push_back((request, outcome));
        }
    }

    pub(super) fn stage_queued_turn(&mut self) -> Result<(), String> {
        if let Some(scope) = &self.launch_account_scope
            && !self.stop.load(Ordering::Acquire)
        {
            scope.revalidate()?;
        }
        // Admission follows the predecessor's settlement. A close that
        // wins here leaves the queue held. An admitted turn continues
        // through normal writes and interruption, including partial frames.
        if self.stop.load(Ordering::Acquire) {
            self.adapter.defer_queued_turn();
            self.apply(Event::Status {
                busy: false,
                detail: "Ready".into(),
            });
            self.publish_activity();
            return Ok(());
        }
        let step = self.adapter.prepare_queued_turn()?;
        self.pending_scheduled_turn = false;
        if matches!(step.held_prompt, Some(HeldPrompt::Turn(_))) {
            self.project_queued_turn(step)
        } else {
            self.apply_step(step, None)
        }
    }

    /// Starts a turn with messages from an adapter-held queue. Their transcript
    /// rows belong to the prompt's write until its last byte is written.
    pub(super) fn project_queued_turn(&mut self, step: Step) -> Result<(), String> {
        let Step {
            writes,
            events,
            notification_preview: None,
            released_reservation: None,
            history_append: None,
            compaction: None,
            suppress_current_notification: false,
            thinking_progress: false,
            detached_turn_content: None,
            execution_without_usage: None,
            execution_capture: None,
            prompt_acknowledgement: None,
            prompt_queued: false,
            branched: None,
            // Its messages begin the turn it starts, as follow-ups would.
            follow_ups: _,
            held_prompt: Some(HeldPrompt::Turn(request)),
        } = step
        else {
            return Err("Unexpected provider effects in a queued turn".into());
        };
        let prompt = held_prompt_write(&writes, request)?;
        let pending_len = self.pending.len();
        let queued = self.queued;
        let write_started = self.write_started;
        let applied = self
            .stage_writes(writes)
            .and_then(|()| self.publish_queued_turn(events));
        let item_ids = match applied {
            Ok(item_ids) => item_ids,
            Err(error) => {
                // The actor has not reached the transport. Drop the entire
                // successor suffix and retain its exact input for recovery.
                self.pending.truncate(pending_len);
                self.queued = queued;
                self.write_started = write_started;
                return Err(error);
            }
        };
        // The prompt can be between older control writes and optional title
        // requests. Only its final byte discharges the recovery receipt.
        let write = &mut self.pending[pending_len + prompt];
        debug_assert!(!write.expendable);
        write.queued_turn = Some(QueuedPromptWrite { request, item_ids });
        Ok(())
    }

    pub(super) fn publish_queued_turn(
        &mut self,
        mut events: Vec<Event>,
    ) -> Result<Vec<String>, String> {
        self.recognize_live_items(&mut events);
        // The turn the queued messages begin is the one later steers reach.
        for event in &mut events {
            self.place_in_turn(event, &[]);
        }
        let store = self.store.clone();
        let state = self.state.clone();
        let mut preview = state
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .notification_preview
            .as_ref()
            .clone();
        let (name_changed, error_changed, item_ids) = {
            let mut store = store.lock().unwrap_or_else(|p| p.into_inner());
            let (queue, events, item_ids) = store.apply_queued_turn(events, |event| {
                super::super::notification::observe(
                    &mut preview,
                    event,
                    &self.receipt_retries.pending,
                );
            })?;
            // Readers acquire Store before state. Publish the queue and the
            // successor's turn boundary with the committed transcript.
            let mut state = state.lock().unwrap_or_else(|p| p.into_inner());
            state.queued_messages = queue;
            state.notification_preview = Arc::new(preview);
            let mut name_changed = false;
            for event in events {
                if matches!(event, Event::TurnStarted) {
                    self.attention.start();
                }
                name_changed |= self.project_resident_event(&mut state, event, true);
            }
            self.resident_dirty |= self.retained_observer.is_some();
            (name_changed, self.account_projection(&mut state), item_ids)
        };
        self.notify_projection(name_changed, error_changed);
        self.publish_activity();
        Ok(item_ids)
    }

    pub(super) fn recover_exited_queue(
        &mut self,
        recovery: &Mutex<Option<Arc<[super::super::QueuedMessage]>>>,
    ) {
        let queue: Option<Arc<[_]>> = self.adapter.recovery_queue().map(Arc::from);
        let ended = queue.as_ref().is_some_and(|queue| !queue.is_empty());
        let ids: Vec<_> = self
            .pending
            .iter_mut()
            .filter_map(|write| write.queued_turn.take())
            .flat_map(|prompt| prompt.item_ids)
            .collect();
        let mut store = self.store.lock().unwrap_or_else(|p| p.into_inner());
        // Publish the recovery receipt under the same Store lock used by
        // snapshot readers. Completed frames have already been popped from
        // the write queue, leaving only the row IDs of incomplete frames.
        let removal = if ids.is_empty() {
            Ok(())
        } else {
            store.apply(Event::ItemsRemoved { ids }).map(|_| ())
        };
        *recovery.lock().unwrap_or_else(|p| p.into_inner()) = queue;
        drop(store);
        if self.carried_limit_queue {
            self.state
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .queued_messages
                .clear();
        }
        if ended {
            (self.notify)(Update::QueueEnded);
        }
        if let Err(error) = removal {
            tracing::warn!(%error, "undelivered queued rows could not be removed");
            let warning =
                "The transcript may still show queued messages that did not reach the agent.";
            let message = self
                .state
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .error
                .as_ref()
                .map_or_else(
                    || warning.to_owned(),
                    |cause| format!("{warning}\n\n{cause}"),
                );
            self.apply(Event::Error {
                message,
                fatal: false,
            });
        }
    }

    pub(super) fn stage_writes(&mut self, writes: Vec<serde_json::Value>) -> Result<(), String> {
        // Provider startup and queued turns can issue these requests after
        // the command that led to them has returned. Recheck at the wire
        // boundary while leaving interrupts and cleanup usable.
        if let Some(context) = &self.launch_context
            && writes.iter().any(|frame| {
                matches!(
                    frame["method"].as_str(),
                    Some(
                        "thread/start"
                            | "thread/resume"
                            | "session/new"
                            | "session/load"
                            | "turn/start"
                            | "session/prompt"
                    )
                )
            })
        {
            context.verify_directory(&self.working_directory)?;
        }
        for value in writes {
            let expendable = self.adapter.expendable_write(&value);
            let mut frame = BoundedFrame(Vec::new());
            serde_json::to_writer(&mut frame, &value)
                .map_err(|error| format!("Provider JSON request: {error}"))?;
            let mut bytes = frame.0;
            if self.child.is_some() {
                reserve_frame(&mut bytes, 1)?;
                bytes.push(b'\n');
            }
            if self.queued + bytes.len() > QUEUE_LIMIT {
                return Err("Provider stdin queue exceeds 64 MiB; no frames discarded".into());
            }
            self.queued += bytes.len();
            self.pending.push_back(QueuedWrite {
                bytes,
                expendable,
                queued_turn: None,
                on_flush: Vec::new(),
            });
            if self.write_started.is_none() {
                self.write_started = Some(Instant::now());
            }
        }
        Ok(())
    }

    pub(super) fn recognize_live_items(&mut self, events: &mut [Event]) {
        let items = events.iter_mut().filter_map(|event| match event {
            Event::Item(item) if item.role == super::super::Role::User => Some(item),
            _ => None,
        });
        let lookup = recognize_prompts(self.messages.as_deref(), items);
        self.receipt_retries.observe_lookup(lookup, Instant::now());
    }

    /// Starts a close-time interrupt on the adapter and records `close_cause`
    /// in stop attribution so both pipe and WebSocket transports attribute
    /// close stops identically.
    pub(super) fn begin_close_interrupt(&mut self) -> Result<Step, String> {
        let step = self.adapter.interrupt_for_close()?;
        // Whoever closed the chat stopped its turn, and a later one it stops
        // too. A close no one was named for says no one did.
        let cause = self
            .close_cause
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .clone();
        let busy = self.state.lock().unwrap_or_else(|p| p.into_inner()).busy;
        self.stops.note_stop(cause, busy);
        Ok(step)
    }

    /// Says who stopped the turn on the stop marker the provider draws, which
    /// knows only that it stopped: the one who asked for the stop under way,
    /// or the one already found for a marker drawn again. The adapter keeps
    /// it with the conversation, so reading the conversation back says it
    /// too. A stop no one here asked for, such as one in the provider's own
    /// window, stays no one's.
    pub(super) fn attribute_stops(&mut self, events: &mut [Event]) {
        let adapter = &mut self.adapter;
        let reach = adapter.stop_reach();
        self.stops.attribute_events(events, reach, |marker, cause| {
            adapter.remember_stop(marker, cause)
        });
    }

    pub(super) fn settle_execution(
        &mut self,
        run: crate::model::RunId,
        without_usage: Option<crate::model::RunId>,
    ) -> Result<(), String> {
        let usage = if without_usage == Some(run) {
            Default::default()
        } else {
            self.state
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .usage
                .clone()
        };
        self.execution.settle(run, usage)
    }

    /// Applies one frame. `confirmed` is the conversation identity the
    /// provider left the frame with, when the frame changed it.
    pub(super) fn apply_step(
        &mut self,
        mut step: Step,
        confirmed: Option<Option<String>>,
    ) -> Result<(), String> {
        // Everything that names a turn by what began it, from the live
        // preview to the notifications this frame sends, reads it as the
        // transcript shows it: a prompt cagents or another agent sent is
        // theirs, never the person's words.
        self.recognize_live_items(&mut step.events);
        self.attribute_stops(&mut step.events);
        if let Some(outcome) = step.compaction {
            self.settle_compaction(outcome);
        }
        let suppress_current_notification = step.suppress_current_notification;
        if !suppress_current_notification && let Some(mut preview) = step.notification_preview {
            let mut pending = None;
            preview.open_frames(|item| {
                if crate::chat::recognize_internal_prompt(item) || self.messages.is_none() {
                    return;
                }
                // Codex can transfer a preview from a frame already committed
                // to the transcript. Use its classification, including a
                // completed retry, without reading the receipt database again.
                let live = step.events.iter().find_map(|event| match event {
                    Event::Item(live) if live.id == item.id && live.role == item.role => Some(live),
                    _ => None,
                });
                let delivery = match live.map(|live| &live.content) {
                    Some(ItemContent::Delivery {
                        kind,
                        from,
                        sender,
                        summary,
                        ..
                    }) => Some(ItemContent::Delivery {
                        kind: *kind,
                        from: from.clone(),
                        sender: sender.clone(),
                        summary: summary.clone(),
                        body: String::new(),
                    }),
                    Some(_) => None,
                    None => self
                        .store
                        .lock()
                        .unwrap_or_else(|p| p.into_inner())
                        .recognized_receipt_content(&item.id),
                };
                if let Some(delivery) = delivery {
                    item.content = delivery;
                } else if self.receipt_retries.pending.contains(&item.id)
                    && crate::agent_execution::mailbox::may_need_receipt(item)
                {
                    pending = Some(item.clone());
                }
            });
            if let Some(item) = pending {
                preview.defer_receipt(&item);
            }
            self.state
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .notification_preview = Arc::new(preview);
        }
        // A steer's rows join the transcript only once the agent reads it, so
        // an incomplete frame has none to retract.
        let steer = match step.held_prompt {
            Some(HeldPrompt::Steer(request)) => Some((
                self.pending.len() + held_prompt_write(&step.writes, request)?,
                request,
            )),
            _ => None,
        };
        self.stage_writes(step.writes)?;
        if let Some((position, request)) = steer {
            self.pending[position].queued_turn = Some(QueuedPromptWrite {
                request,
                item_ids: Vec::new(),
            });
        }
        use super::super::protocol::ExecutionCapture;
        let provisional = matches!(step.execution_capture, Some(ExecutionCapture::Provisional));
        match step.execution_capture {
            Some(ExecutionCapture::Confirm(run)) => self.execution.set_provisional(run, false)?,
            Some(ExecutionCapture::Discard { run, diagnostic }) => {
                self.execution.discard_capture(run, diagnostic)?;
            }
            Some(ExecutionCapture::Provisional) | None => {}
        }
        let execution_scope = step.events.iter().find_map(|event| match event {
            Event::Execution {
                run,
                event: crate::agent_execution::ProviderEvent::Scope,
            } => Some(*run),
            _ => None,
        });
        let mut execution_events = Vec::new();
        let mut interrupted_executions = HashSet::new();
        let mut addresses = Vec::new();
        let mut commands_listed = false;
        let mut cleared_stopping_detail: Option<String> = None;
        let mut frame_contents = if !suppress_current_notification
            && step
                .events
                .iter()
                .any(|event| matches!(event, Event::TurnFinished { .. }))
        {
            let frame_context = {
                let state = self.state.lock().unwrap_or_else(|p| p.into_inner());
                super::super::notification::FrameContext::capture(&state)
            };
            frame_context.project_outcomes(
                self.adapter.provider(),
                &step.events,
                &self.receipt_retries.pending,
            )
        } else {
            Default::default()
        };
        // Preserve decoded outcomes even when the transcript cache fails.
        // Stop further Store writes, then report the original error after
        // this bounded frame's semantic proof has been published.
        let mut frame_error = None;
        if let Some(mut append) = step.history_append {
            let lookup = recognize_prompts(self.messages.as_deref(), append.items.iter_mut());
            self.receipt_retries.observe_lookup(lookup, Instant::now());
            let result = {
                let store = self.store.clone();
                let mut store = store.lock().unwrap_or_else(|p| p.into_inner());
                let result = store.append_history(append);
                if result.is_ok() {
                    // As in `store_event`.
                    self.touch();
                }
                result
            };
            match result {
                Ok(warnings) => {
                    step.events
                        .extend(warnings.into_iter().map(|message| Event::Error {
                            message,
                            fatal: false,
                        }));
                }
                Err(error) => frame_error = Some(error),
            }
        }
        let follow_ups = step.follow_ups;
        let mut step_events = step.events.into_iter();
        let mut deferred_idle: Option<String> = None;
        while let Some(mut event) = step_events.next() {
            let starting_busy = !suppress_current_notification
                && matches!(event, Event::TurnStarted | Event::TurnAdopted)
                && step_becomes_busy_after(step_events.as_slice());
            if suppress_current_notification
                && let Event::TurnFinished {
                    key: Some(key),
                    outcome,
                } = &event
                && let Some(content) = step.detached_turn_content.take()
            {
                (self.notify)(Update::AttentionContext {
                    evidence: crate::notifications::Evidence {
                        key: key.clone(),
                        kind: *outcome,
                    },
                    content: Some(content),
                });
                continue;
            }
            if matches!(event, Event::TurnStartConfirmed) {
                if !suppress_current_notification {
                    self.resident_dirty = true;
                    let generation = {
                        let mut state = self.state.lock().unwrap_or_else(|p| p.into_inner());
                        state.turn_confirmed = true;
                        state.turn_generation
                    };
                    (self.notify)(Update::TurnStarted { generation });
                }
                continue;
            }
            if let Event::Execution { run, event } = event {
                use crate::{agent_execution::ProviderEvent, notifications::Kind};
                match event {
                    ProviderEvent::Started { key } => {
                        let update = self.execution.start(run, key)?;
                        if provisional {
                            self.execution.set_provisional(run, true)?;
                        }
                        (self.notify)(Update::Execution { run, update });
                    }
                    ProviderEvent::Finished {
                        outcome: Kind::Interrupted,
                    } => {
                        // Capture the old conversation's usage before a
                        // following Reset or Session can replace it.
                        self.settle_execution(run, step.execution_without_usage)?;
                        let update = self.execution.finish(run, Kind::Interrupted)?;
                        interrupted_executions.insert(run);
                        (self.notify)(Update::Execution { run, update });
                    }
                    event => execution_events.push((run, event)),
                }
                continue;
            }
            // An answer beside the conversation is not part of it: the
            // surfaces get it, and the store, snapshot and any automation run
            // never do.
            if let Event::SideAnswer(answer) = event {
                (self.notify)(Update::SideAnswer(answer));
                continue;
            }
            if let Some(run) = execution_scope {
                self.execution.observe(run, &event);
            }
            if let Event::AccountUsage(report) = event {
                (self.notify)(Update::AccountUsage {
                    report,
                    observed_at: observed_at().unwrap_or_default(),
                });
                continue;
            }
            if let Event::ActiveModel(model) = event {
                self.prompt_cache
                    .model(model.as_ref().map(|model| model.id.as_str()));
                let changed = {
                    let mut state = self.state.lock().unwrap_or_else(|p| p.into_inner());
                    if state.active_model != model {
                        state.active_model = model.clone();
                        state.active_model_revision = state.active_model_revision.saturating_add(1);
                        Some(state.active_model_revision)
                    } else {
                        None
                    }
                };
                if let Some(revision) = changed {
                    (self.notify)(Update::ActiveModel { revision, model });
                }
                continue;
            }
            if let Event::PromptCache(evidence) = event {
                // A frame of an earlier turn says nothing about the cache now.
                if !suppress_current_notification && self.prompt_cache.observe(evidence) {
                    self.resident_dirty = true;
                }
                continue;
            }
            if let Event::AgentAddress(address) = event {
                addresses.push(address);
                continue;
            }
            let fatal = match &event {
                Event::Error {
                    message,
                    fatal: true,
                } => Some(message.clone()),
                _ => None,
            };
            // The disk-backed transcript store consumes text/tool items. Keep
            // their bounded live excerpt before that boundary, without ever
            // hydrating the page a window happens to be reading.
            if !suppress_current_notification
                && matches!(
                    &event,
                    Event::Item(_)
                        | Event::TextDelta { .. }
                        | Event::TurnStarted
                        | Event::Reset { .. }
                )
            {
                let mut state = self.state.lock().unwrap_or_else(|p| p.into_inner());
                super::super::notification::observe(
                    Arc::make_mut(&mut state.notification_preview),
                    &event,
                    &self.receipt_retries.pending,
                );
            }
            // Only clone semantic metadata, never transcript/tool bodies.
            let authority = matches!(
                &event,
                Event::TurnStarted
                    | Event::TurnAdopted
                    | Event::TurnSettled
                    | Event::TurnFinished { .. }
                    | Event::Usage(_)
                    | Event::ContextBudgetInvalidated
                    | Event::Session { .. }
            )
            .then(|| event.clone());
            // A frame of an earlier turn says nothing about the turn now.
            if !suppress_current_notification {
                self.place_in_turn(&mut event, &follow_ups);
            }
            commands_listed |= matches!(event, Event::Commands(_) | Event::Skills(_));
            let events = if frame_error.is_some() {
                None
            } else {
                if matches!(event, Event::History { .. } | Event::LatestHistory { .. }) {
                    let lookup = recognize_event(self.messages.as_deref(), &mut event);
                    self.receipt_retries.observe_lookup(lookup, Instant::now());
                }
                match self.store_event(event, suppress_current_notification) {
                    Ok(events) => Some(events),
                    Err(error) => {
                        frame_error = Some(error);
                        None
                    }
                }
            };
            if let Some(events) = events {
                for event in events {
                    // Preserve history and independently identified children
                    // and requests. Old parent-turn scalar metadata cannot
                    // replace the current turn's state or notification input.
                    if suppress_current_notification
                        && matches!(
                            &event,
                            Event::Error { .. }
                                | Event::Usage(_)
                                | Event::ContextBudgetInvalidated
                                | Event::Plan { .. }
                                | Event::Status { .. }
                                | Event::Waiting(_)
                                | Event::TurnStarted
                                | Event::TurnAdopted
                                | Event::TurnSettled
                                | Event::TurnFinished { .. }
                        )
                    {
                        if let Event::Status { busy: true, detail } = event
                            && detail != crate::chat::TURN_STOPPING
                        {
                            cleared_stopping_detail = Some(detail);
                        }
                        continue;
                    }
                    if let Event::Status {
                        busy: false,
                        detail,
                    } = event
                    {
                        self.pending_scheduled_turn = false;
                        self.resident_dirty |= self.retained_observer.is_some();
                        deferred_idle = Some(detail);
                        continue;
                    }
                    let mut flushed_idle = None;
                    match &event {
                        Event::Status { busy: true, .. } | Event::Reset { .. } => {
                            deferred_idle = None;
                        }
                        Event::Exited { .. }
                        | Event::Error { fatal: true, .. }
                        | Event::PromptSuggestion { .. } => {
                            flushed_idle = deferred_idle.take();
                        }
                        Event::TurnStarted | Event::TurnAdopted => {
                            if starting_busy {
                                deferred_idle = None;
                            } else {
                                flushed_idle = deferred_idle.take();
                            }
                        }
                        _ => {}
                    }
                    let content = matches!(&event, Event::TurnFinished { .. })
                        .then(|| frame_contents.pop_front())
                        .flatten();
                    self.apply_with_attention(event, content, true, starting_busy, flushed_idle);
                }
            } else if let Some(event) = authority {
                if suppress_current_notification {
                    continue;
                }
                let mut flushed_idle = None;
                if matches!(event, Event::TurnStarted | Event::TurnAdopted) {
                    if starting_busy {
                        deferred_idle = None;
                    } else {
                        flushed_idle = deferred_idle.take();
                    }
                }
                let content = matches!(&event, Event::TurnFinished { .. })
                    .then(|| frame_contents.pop_front())
                    .flatten();
                self.apply_with_attention(event, content, true, starting_busy, flushed_idle);
            }
            if self.retained > STATE_LIMIT {
                frame_error.get_or_insert_with(|| {
                    "Provider request/model metadata exceeds native IPC presentation capacity"
                        .into()
                });
            }
            if let Some(message) = fatal {
                frame_error.get_or_insert(message);
            }
        }
        if commands_listed {
            let state = self.state.lock().unwrap_or_else(|p| p.into_inner());
            self.listed_commands.observe(&state.commands, &state.skills);
        }
        if let Some(detail) = step.released_reservation {
            self.apply(Event::Waiting(false));
            let mut idle = Event::Status {
                busy: false,
                detail,
            };
            self.place_in_turn(&mut idle, &[]);
            if let Event::Status { detail, .. } = idle {
                deferred_idle = Some(detail);
            }
        } else if let Some(detail) = cleared_stopping_detail
            && self.adapter.held_stop() == HeldStop::Dropped
            && self
                .state
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .stopping()
        {
            self.apply(Event::Status { busy: true, detail });
        }
        if !addresses.is_empty() && self.agent_addresses.learn(addresses) {
            (self.notify)(Update::AgentAddresses(self.agent_addresses.list()));
        }
        // An outcome is acted on as soon as it is published, and its reader
        // asks which conversation produced it. Answer before announcing.
        if let Some(confirmed) = confirmed {
            *self
                .confirmed_session
                .lock()
                .unwrap_or_else(|p| p.into_inner()) = confirmed;
        }
        // Commit any deferred idle transition together with `finished_at` once
        // every event in this step (including trailing Error, TurnFinished,
        // Subagent, or Exited) has projected, so no concurrent reader observes
        // `busy == false` before failure/outcome/finished_at are on record.
        self.finish_step_idle(deferred_idle);
        // The provider's final usage/items may follow its settlement in this
        // same frame. Freeze only after applying the whole frame, then publish
        // its final outcome (which may arrive in a much later frame).
        for (run, event) in execution_events {
            match event {
                crate::agent_execution::ProviderEvent::Settled => {
                    // An inline interruption already froze and published this run.
                    if !interrupted_executions.contains(&run) {
                        self.settle_execution(run, step.execution_without_usage)?;
                    }
                }
                crate::agent_execution::ProviderEvent::Finished { outcome } => {
                    let update = self.execution.finish(run, outcome)?;
                    (self.notify)(Update::Execution { run, update });
                }
                crate::agent_execution::ProviderEvent::Started { .. } => unreachable!(),
                crate::agent_execution::ProviderEvent::Scope => {}
            }
        }
        let courier_answer = self.courier_steer_answer();
        self.publish_activity();
        // After publishing, so a courier that hears back sees whether the
        // conversation now takes its next message.
        if let Some((reply, outcome)) = courier_answer {
            let _ = reply.send(outcome);
        }
        for (request, result) in step
            .prompt_acknowledgement
            .map_or_else(Vec::new, PromptAcknowledgement::settled)
        {
            let result = result.map_err(|reason| {
                // The adapter may be unable to tell what became of it.
                if crate::chat::failure::DeliveryOutcome::parse(&reason)
                    .is_some_and(|outcome| outcome.unknown)
                {
                    Rejection::Unacknowledged(reason)
                } else {
                    Rejection::Refused(reason)
                }
            });
            if let Some(index) = self
                .prompt_replies
                .iter()
                .position(|(pending, _)| *pending == request)
                && let Some((_, reply)) = self.prompt_replies.remove(index)
            {
                let _ = reply.send(result);
            } else if let Some(index) = self
                .task_stops
                .iter()
                .position(|(pending, ..)| *pending == request)
            {
                let (_, _, reply) = self.task_stops.swap_remove(index);
                let _ = reply.send(result);
            }
        }
        if self.first_model_reply.is_some()
            && !self.adapter.first_model_pending()
            && let Some(reply) = self.first_model_reply.take()
        {
            let _ = reply.send(
                frame_error
                    .clone()
                    .map_or(Ok(()), |error| Err(Rejection::Unacknowledged(error))),
            );
        }
        // After the events, which tell what is known of that conversation.
        if let Some(made) = step.branched {
            self.branch_settled(made);
        }
        match frame_error {
            Some(error) => Err(error),
            None => Ok(()),
        }
    }
    pub(super) fn publish_current_attention(&self, evidence: crate::notifications::Evidence) {
        let content = {
            let state = self.state.lock().unwrap_or_else(|p| p.into_inner());
            super::super::notification::notification_content(&state, evidence.kind)
        };
        (self.notify)(Update::AttentionContext {
            evidence,
            content: Some(content),
        });
    }
    pub(super) fn apply(&mut self, mut event: Event) {
        self.place_in_turn(&mut event, &[]);
        self.apply_with_attention(event, None, false, false, None);
    }
    /// Follows `event` into the parent turn, ahead of the store keeping it,
    /// placing a reader's message in it; `follow_ups` names the messages the
    /// adapter knows were queued for after the turn.
    fn place_in_turn(&mut self, event: &mut Event, follow_ups: &[String]) {
        let store = &self.store;
        self.turn_work.place(
            event,
            |id| follow_ups.iter().any(|follow_up| follow_up == id),
            |id| store.lock().unwrap_or_else(|p| p.into_inner()).holds(id),
            || {
                store
                    .lock()
                    .unwrap_or_else(|p| p.into_inner())
                    .worked_since_reader()
            },
        );
    }
    /// Adds an item the daemon wrote itself, such as who answered a prompt,
    /// to the transcript: kept in the store, as the provider's items are, so
    /// it outlives the resident window.
    pub(super) fn record_note(&mut self, item: super::super::Item) -> Result<(), String> {
        for event in self.store_event(Event::Item(item), false)? {
            self.apply_with_attention(event, None, true, false, None);
        }
        // The provider may say nothing for a while that would publish it.
        self.publish_activity();
        Ok(())
    }
    /// Has the store take `event`, and returns what is left of it for the
    /// resident state. A change the store alone keeps, or any if `touch`,
    /// raises the generation before the store can be read again: one reader
    /// would otherwise take the change as part of the old generation, and
    /// another already there would never be sent it.
    fn store_event(&mut self, event: Event, touch: bool) -> Result<Vec<Event>, String> {
        let store = self.store.clone();
        let mut store = store.lock().unwrap_or_else(|p| p.into_inner());
        let events = store.apply(event)?;
        if touch || events.is_empty() {
            self.touch();
        }
        Ok(events)
    }
    fn finish_step_idle(&mut self, deferred_idle: Option<String>) {
        let shared_state = self.state.clone();
        let mut state = shared_state.lock().unwrap_or_else(|p| p.into_inner());
        let mut changed = false;
        if let Some(detail) = deferred_idle {
            self.project_resident_event(
                &mut state,
                Event::Status {
                    busy: false,
                    detail,
                },
                true,
            );
            self.resident_dirty |= self.retained_observer.is_some();
            changed = true;
        }
        if self.attention.finish(&mut state, observed_at()) {
            self.resident_dirty = true;
            changed = true;
        }
        if changed {
            let error_changed = self.account_projection(&mut state);
            drop(state);
            self.notify_projection(false, error_changed);
        }
    }

    pub(super) fn apply_with_attention(
        &mut self,
        event: Event,
        outcome: Option<super::super::notification::FrameOutcome>,
        preview_observed: bool,
        starting_busy: bool,
        flushed_idle: Option<String>,
    ) {
        if matches!(&event, Event::Session { .. })
            && let Some(policy) = self.adapter.provider_metadata().codex_idle_policy()
        {
            self.provider_policy
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .codex_idle = Some(policy);
        }
        // The Store consumes parent bodies. Child bodies still project here,
        // and Claude repeats the same identity on ordinary body frames.
        // Neither should turn hidden streaming into metadata RPCs.
        if self.retained_observer.is_some() {
            self.resident_dirty |= match &event {
                Event::Item(_)
                | Event::TextDelta { .. }
                | Event::OutputDelta { .. }
                | Event::SubagentItem { .. }
                | Event::SubagentHistory { .. }
                | Event::SubagentTextDelta { .. }
                | Event::SubagentOutputDelta { .. }
                | Event::ToolSettlement { .. } => false,
                Event::Session { id, title } => {
                    let state = self.state.lock().unwrap_or_else(|p| p.into_inner());
                    let changed = state.session_id.as_deref() != Some(id.as_str())
                        || title
                            .as_ref()
                            .is_some_and(|title| state.title.as_ref() != Some(title));
                    drop(state);
                    changed
                        || self
                            .confirmed_session
                            .lock()
                            .unwrap_or_else(|p| p.into_inner())
                            .as_deref()
                            != Some(id.as_str())
                }
                _ => true,
            };
        }
        let reset = matches!(event, Event::Reset { .. });
        let child_changed = matches!(
            &event,
            Event::Subagent { .. }
                | Event::SubagentRetired { .. }
                | Event::SubagentItem { .. }
                | Event::SubagentHistory { .. }
                | Event::SubagentTextDelta { .. }
                | Event::SubagentOutputDelta { .. }
                | Event::SubagentItemsRemoved { .. }
                | Event::SubagentMerged { .. }
                | Event::ToolSettlement {
                    parent: Some(_),
                    ..
                }
                | Event::Reset { .. }
        );
        if matches!(
            event,
            Event::TurnStarted
                | Event::TurnAdopted
                | Event::TurnSettled
                | Event::TurnFinished { .. }
        ) {
            let starting = matches!(event, Event::TurnStarted | Event::TurnAdopted);
            if !starting {
                self.pending_scheduled_turn = false;
                let evidence = self.attention.apply(&event);
                {
                    let mut state = self.state.lock().unwrap_or_else(|p| p.into_inner());
                    state.parent_turn_active = false;
                    // An outcome can come late, for a turn before this one, so
                    // only the turn settling says that it ended.
                    if matches!(event, Event::TurnSettled) {
                        end_confirmed_turn(&mut state);
                    }
                    if let Event::TurnFinished { outcome, .. } = &event
                        && record_turn_outcome(&mut state, *outcome)
                    {
                        // An outcome after the conversation came to rest changes
                        // what it says without any other event to publish it.
                        state.generation = state.generation.saturating_add(1);
                        self.resident_dirty = true;
                        self.dirty = true;
                    }
                }
                if let Some(mut evidence) = evidence {
                    let content = outcome.map(|outcome| {
                        if outcome.out_of_usage {
                            evidence.mark_out_of_usage();
                        }
                        outcome.content
                    });
                    (self.notify)(Update::AttentionContext { evidence, content });
                }
                return;
            }
            if let Some(evidence) = self.attention.apply(&event) {
                // Only a finished turn has an outcome to tell about.
                (self.notify)(Update::AttentionContext {
                    evidence,
                    content: None,
                });
            }
        }
        if reset {
            self.attention.apply(&event);
            *self
                .confirmed_session
                .lock()
                .unwrap_or_else(|p| p.into_inner()) = None;
        }
        let mark_busy = starting_busy && matches!(event, Event::TurnStarted | Event::TurnAdopted);
        let settle_attention = matches!(
            event,
            Event::Exited { .. }
                | Event::Error { fatal: true, .. }
                | Event::PromptSuggestion { .. }
        );
        let diagnostic_store = child_changed.then(|| self.store.clone());
        let mut diagnostic_store = diagnostic_store
            .as_ref()
            .map(|store| store.lock().unwrap_or_else(|p| p.into_inner()));
        let shared_state = self.state.clone();
        let mut state = shared_state.lock().unwrap_or_else(|p| p.into_inner());
        let count_stands = self.retained <= STATE_LIMIT
            && (lengthens_child_item(&state, &event) || repeats_identity(&state, &event));
        if let Some(detail) = flushed_idle {
            self.project_resident_event(
                &mut state,
                Event::Status {
                    busy: false,
                    detail,
                },
                true,
            );
        }
        let name_changed = self.project_resident_event(&mut state, event, preview_observed);
        if mark_busy {
            state.busy = true;
        }
        if settle_attention && self.attention.finish(&mut state, observed_at()) {
            self.resident_dirty = true;
        }
        if let Some(store) = &mut diagnostic_store {
            if reset {
                // The Store resets before resident state. Invalidate again
                // after projecting this event so hydration between those
                // steps cannot retain pre-reset child rows.
                store.invalidate_presentations();
            }
            let owners = store.diagnostics.owners(&state);
            drop(state);
            // Keep the store lock across projection and source publication so
            // no snapshot caches this generation without its final authority.
            // Disk pruning itself never holds the resident-state lock.
            store.diagnostics.retain(&owners);
            state = shared_state.lock().unwrap_or_else(|p| p.into_inner());
            store.diagnostics.publish(&mut state);
        }
        let error_changed = if count_stands {
            self.publish_projection(&mut state)
        } else {
            self.account_projection(&mut state)
        };
        drop(state);
        drop(diagnostic_store);
        self.notify_projection(name_changed, error_changed);
    }

    pub(super) fn project_resident_event(
        &mut self,
        state: &mut Snapshot,
        mut event: Event,
        preview_observed: bool,
    ) -> bool {
        if !matches!(
            event,
            Event::Request(_) | Event::RequestResolved { .. } | Event::Reset { .. }
        ) {
            self.request_ids.end_reset();
        }
        match &mut event {
            Event::Request(request) => {
                // How the provider reads the request, kept while it waits, so
                // a one-tap answer is chosen by what it gives, not by its ID,
                // for a request the provider says its line shows whole.
                let answers = request
                    .actions
                    .iter()
                    .filter_map(|action| {
                        self.adapter
                            .plain_answer(request, &action.id)
                            .map(|reading| (action.id.clone(), reading))
                    })
                    .collect();
                let reading = crate::chat::RequestReading {
                    line: self.adapter.approval_line(request),
                    answers,
                };
                // Made from the whole request, before what is too large for
                // it goes, so any difference makes another id.
                let (shown, replaced, asked_at_ms) =
                    self.request_ids.bind(request, crate::chat::now_ms());
                request.id = shown;
                if let Some(replaced) = replaced
                    && let Some(old) = state.requests.iter_mut().find(|old| old.id == replaced)
                {
                    // The one it replaces gives up its place to it below.
                    old.id.clone_from(&request.id);
                }
                // Before anything else reads the request, so all of it is one
                // size.
                self.change_files.carry(request, &state.requests);
                state.request_readings.insert(request.id.clone(), reading);
                if let Some(asked_at_ms) = asked_at_ms {
                    state
                        .request_asked_at
                        .insert(request.id.clone(), asked_at_ms);
                }
            }
            Event::RequestResolved { id } => match self.request_ids.resolve(id) {
                Some(shown) => *id = shown,
                // It asked nothing under this id, or it is settled already.
                None => return false,
            },
            Event::Reset { .. } => self.request_ids.reset(),
            _ => {}
        }
        recover_login_error(&mut state.error, &mut self.login_recovery, &event);
        if self.login_recovery.is_none()
            && let Some(probe) = self.login_probe.as_mut()
        {
            probe.cancel();
        }
        recover_history_error(&mut state.error, &mut self.history_error, &event);
        let name_changed = match &event {
            Event::OpeningTitle(title) => state.opening_title.as_ref() != Some(title),
            Event::ProviderTitleCleared { id } => {
                state.session_id.as_ref() == Some(id) && !state.provider_title_cleared
            }
            Event::Session { id, title } => {
                state.session_id.as_ref() != Some(id)
                    || title
                        .as_ref()
                        .is_some_and(|title| state.title.as_ref() != Some(title))
            }
            Event::Reset { .. } => state.session_id.is_some() || state.opening_title.is_some(),
            _ => false,
        };
        match &event {
            Event::Models { models, .. } if !models.is_empty() => {
                self.catalog_bytes.models = None;
            }
            Event::Commands(_) => self.catalog_bytes.commands = None,
            Event::Skills(_) => self.catalog_bytes.skills = None,
            Event::Reset { .. } => self.catalog_bytes = CatalogBytes::default(),
            _ => {}
        }
        match &event {
            Event::TurnStarted => {
                state.scheduled_turn = std::mem::take(&mut self.pending_scheduled_turn);
            }
            Event::TurnAdopted | Event::Reset { .. } => {
                self.pending_scheduled_turn = false;
                state.scheduled_turn = false;
            }
            Event::Status { busy: false, .. } => {
                self.pending_scheduled_turn = false;
            }
            _ => {}
        }
        apply_projected_event(
            state,
            &mut self.indices,
            &mut self.retired,
            event,
            preview_observed,
        );
        if !state.request_readings.is_empty() {
            let requests = &state.requests;
            state
                .request_readings
                .retain(|id, _| requests.iter().any(|request| &request.id == id));
        }
        if !state.request_asked_at.is_empty() {
            let requests = &state.requests;
            state
                .request_asked_at
                .retain(|id, _| requests.iter().any(|request| &request.id == id));
        }
        name_changed
    }

    pub(super) fn account_projection(&mut self, state: &mut Snapshot) -> bool {
        self.retained = presentation_bytes_cached(state, &mut self.catalog_bytes);
        if self.retained > STATE_LIMIT && trim_presentation(state, self.retained - TRIMMED_STATE) {
            let trimmed = presentation_bytes_cached(state, &mut self.catalog_bytes);
            tracing::warn!(
                bytes = self.retained,
                trimmed,
                "Shortened a chat's refused calls and queue preview"
            );
            self.retained = trimmed;
        }
        self.publish_projection(state)
    }

    /// The rest of [`Self::account_projection`], for a change that leaves what
    /// it counts as it was.
    fn publish_projection(&mut self, state: &mut Snapshot) -> bool {
        let error_changed = self.published_error != state.error;
        if error_changed {
            self.published_error.clone_from(&state.error);
        }
        state.generation = state.generation.saturating_add(1);
        self.dirty = true;
        error_changed
    }

    pub(super) fn notify_projection(&self, name_changed: bool, error_changed: bool) {
        if name_changed {
            (self.notify)(Update::ConversationNameChanged);
        }
        if error_changed {
            (self.notify)(Update::FailureChanged);
        }
    }
    /// The provider's answer to the courier's steer, once it has one, with
    /// the courier waiting for it.
    pub(super) fn courier_steer_answer(&mut self) -> Option<(CommandReply, Result<(), Rejection>)> {
        let outcome = self.adapter.take_courier_steer()?;
        let Some(reply) = self.courier_reply.take() else {
            // The courier stopped waiting, so it counts the message delivered.
            if let Err(error) = outcome {
                tracing::warn!(
                    ?error,
                    "the provider refused a courier steer after the courier stopped waiting"
                );
            }
            return None;
        };
        Some((reply, outcome))
    }
    /// Whether the courier may steer messages into the running turn: the
    /// snapshot allows it, the provider takes them into this turn, it is
    /// neither compacting nor being stopped, and no earlier steer awaits the
    /// provider's answer. What the courier is told and what the actor admits
    /// are this one judgement.
    ///
    /// A turn that answers a correlated run takes them too. The run stays
    /// that turn's, which its provider names, and its reply is all the agent
    /// says in it.
    pub(super) fn courier_may_steer(&self, state: &Snapshot) -> bool {
        accepts_courier_steer(state)
            && !self.adapter.compaction_pending()
            && !self.adapter.stop_unconfirmed()
            && !self.stop.load(Ordering::Acquire)
            && self.adapter.courier_steers()
            && self.courier_reply.is_none()
    }

    pub(super) fn publish_activity(&mut self) {
        let mut state = self.state.lock().unwrap_or_else(|p| p.into_inner());
        // Evaluate after the whole provider frame, including any children or
        // attention requests reported after the parent result.
        if self.attention.finish(&mut state, observed_at()) {
            self.resident_dirty = true;
            state.generation = state.generation.saturating_add(1);
            self.dirty = true;
        }
        // The adapter's own account of a compaction, read after the whole
        // frame or command, so the snapshot drops it however it ended. A
        // provider that has exited compacts nothing.
        let compacting = !state.exited && self.adapter.compacting();
        if state.compacting != compacting {
            state.compacting = compacting;
            state.generation = state.generation.saturating_add(1);
            self.dirty = true;
        }
        // Before the state is let go of, which says that the chat is at rest.
        self.mode_tells_all
            .store(self.adapter.mode_tells_all(), Ordering::Release);
        // No reader is shown these, so they publish nothing.
        state.unread_prompts = if state.exited {
            crate::chat::UnreadPrompts::Known(Vec::new())
        } else {
            self.adapter.unread_prompts()
        };
        let activity = state.activity();
        let background = state.background();
        let unknown = (state.has_finished()
            && state.turn_outcome == Some(crate::notifications::Kind::Interrupted))
        .then_some(
            state
                .finished_at
                .map(|finished_at| super::super::UnknownTurnOutcome {
                    finished_at,
                    stopped_by_reader: state.unknown_turn_stopped_by_reader,
                }),
        )
        .flatten();
        let limit_held_queue = !state.exited && self.adapter.limit_held_queue();
        let limit_held_changed = self
            .limit_held_queue
            .swap(limit_held_queue, Ordering::AcqRel)
            != limit_held_queue;
        if limit_held_changed {
            state.generation += 1;
            self.dirty = true;
            self.resident_dirty |= self.retained_observer.is_some();
        }
        let generation = state.generation;
        let waiting_fingerprint = if activity.waits_on_user() {
            super::super::notification::waiting_fingerprint(&state.requests, |shown| {
                self.request_ids.raw(shown)
            })
        } else {
            None
        };
        let waiting_changed = waiting_fingerprint != self.waiting_fingerprint;
        self.waiting_fingerprint = waiting_fingerprint;
        let became_ready = state.ready && !self.ready;
        self.ready = state.ready;
        let held = self.adapter.compaction_pending() || self.adapter.stop_unconfirmed();
        self.compaction_pending.store(held, Ordering::Release);
        let prompt_available = !held
            && !self.adapter.first_model_pending()
            && accepts_prompt(&state)
            && !self.stop.load(Ordering::Acquire);
        let became_available = prompt_available && !self.prompt_available;
        self.prompt_available = prompt_available;
        let limit_move_released = limit_held_changed && limit_held_queue && prompt_available;
        // The person's queue can empty while the conversation stays idle,
        // which changes neither activity nor prompt availability.
        let courier_available = prompt_available && state.queued_messages.is_empty();
        let courier_released = courier_available && !self.courier_available;
        self.courier_available = courier_available;
        // A running turn can come to take messages with no change of
        // activity: what the person queued is taken, a question is
        // answered, or the provider takes an earlier message.
        let courier_steers = self.courier_may_steer(&state);
        self.courier_steering
            .now
            .store(courier_steers, Ordering::Release);
        self.courier_steering
            .turns
            .store(self.adapter.takes_courier_steers(), Ordering::Release);
        let steer_released = courier_steers && !self.courier_steers;
        self.courier_steers = courier_steers;
        let schedule = (state.schedule != self.published_schedule).then(|| {
            self.published_schedule = state.schedule.clone();
            state.schedule.outline()
        });
        let commands = (state.background_commands != self.published_commands).then(|| {
            self.published_commands
                .clone_from(&state.background_commands);
            state.background_commands.clone()
        });
        let left_changed = state.left_to_do != self.published_left;
        if left_changed {
            self.published_left.clone_from(&state.left_to_do);
        }
        let fork = if state.fork_made == self.published_fork {
            None
        } else {
            self.published_fork.clone_from(&state.fork_made);
            state.fork_made.clone()
        };
        let latest = state
            .observe_latest(observed_at())
            .then(|| state.latest.clone());
        drop(state);
        self.adapter.maintain_turn_outcome(unknown);
        let baselined = std::mem::replace(&mut self.attention_baselined, true);
        let activity_changed = activity != self.activity;
        if activity_changed {
            self.activity = activity;
            if let Some((run, update)) = self.execution.activity(activity) {
                (self.notify)(Update::Execution { run, update });
            }
        }
        if activity.waits_on_user() && baselined && (activity_changed || waiting_changed) {
            self.publish_current_attention(crate::notifications::Evidence {
                key: format!("{}:waiting:{generation}", self.attention.key),
                kind: crate::notifications::Kind::Waiting,
            });
        }
        if activity_changed || background != self.background {
            self.background.clone_from(&background);
            (self.notify)(Update::Activity {
                state: activity,
                generation,
                background,
            });
        }
        if let Some(schedule) = schedule {
            (self.notify)(Update::Schedule {
                generation,
                schedule,
            });
        }
        if let Some(commands) = commands {
            (self.notify)(Update::BackgroundCommands(commands));
        }
        if left_changed {
            (self.notify)(Update::LeftToDo);
        }
        if let Some(fork) = fork {
            (self.notify)(Update::ForkMade(fork));
        }
        if let Some(latest) = latest {
            self.resident_dirty = true;
            (self.notify)(Update::Latest(latest));
        }
        if became_ready {
            (self.notify)(Update::Ready);
        }
        if became_available {
            // `provider_step` follows removal of its complete JSON line from
            // `output`, so an accepting provider has no framing bytes whose
            // ownership we could discard here. A large tool result otherwise
            // leaves its geometric allocation resident for the lifetime of a
            // retained actor, one process per Claude conversation.
            self.reclaim_idle_frame_buffer();
        }
        if became_available || courier_released || steer_released || limit_move_released {
            (self.notify)(Update::PromptAvailable);
        }
        if let Some(previous) = &mut self.followed_generation
            && std::mem::replace(previous, generation) != generation
            && let Some(observer) = &self.record_observer
            && observer.tell()
        {
            (self.notify)(Update::RecordChanged);
        }
        // apply_step has installed confirmed_session before reaching here.
        self.publish_resident_metadata();
    }
    pub(super) fn publish_resident_metadata(&mut self) {
        if std::mem::take(&mut self.resident_dirty)
            && let Some(observer) = &self.retained_observer
        {
            (observer.changed)();
        }
    }
    pub(super) fn touch(&mut self) {
        self.state
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .generation += 1;
        self.dirty = true;
    }

    pub(super) fn reclaim_idle_frame_buffer(&mut self) {
        if release_idle_frame_buffer(&mut self.output) {
            // Do not call process-wide malloc_trim here: ordinary ACP/OMP
            // actors share cagentsd's allocator and would serialize its
            // unrelated arenas.
            #[cfg(any(test, feature = "test-support"))]
            self.idle_frame_buffer_capacity
                .store(self.output.capacity(), Ordering::Release);
        }
    }
}

/// Whether the remaining events in the current `Step` mark the conversation
/// busy before going idle, resetting, or exiting. Keeping `state.busy = true`
/// inside the same lock acquisition as `Event::TurnStarted` / `TurnAdopted`
/// prevents concurrent readers from seeing an incremented `turn_generation` or
/// cleared `finished_at` while the conversation still reports idle.
fn step_becomes_busy_after(events: &[Event]) -> bool {
    for event in events {
        match event {
            Event::Status { busy: true, .. } => return true,
            Event::Status { busy: false, .. } | Event::Reset { .. } | Event::Exited { .. } => {
                return false;
            }
            _ => {}
        }
    }
    false
}

/// What trimming aims for. It counts text before encoding, which can come to a
/// little more, and leaves room for what follows.
const TRIMMED_STATE: usize = STATE_LIMIT - 64 * 1024;

/// Whether `event` only adds text to an item a listed subagent already has,
/// as nearly every event of a working subagent does. [`presentation_bytes`]
/// leaves items out, so beyond the digits of a length its count can't grow,
/// and counting means writing out everything else the chat keeps. One that
/// lists a subagent or an item is counted.
fn lengthens_child_item(state: &Snapshot, event: &Event) -> bool {
    let (Event::SubagentTextDelta { id, item_id, .. }
    | Event::SubagentOutputDelta { id, item_id, .. }) = event
    else {
        return false;
    };
    state
        .subagents
        .iter()
        .find(|agent| agent.id == *id)
        .is_some_and(|agent| agent.items.iter().any(|item| item.id == *item_id))
}

/// Whether `event` only names the conversation the chat already has, as Claude
/// does before the content of every frame, and so for every word it streams.
/// It leaves what [`presentation_bytes`] counts as it was.
fn repeats_identity(state: &Snapshot, event: &Event) -> bool {
    matches!(event, Event::Session { id, title: None }
        if state.session_id.as_deref() == Some(id.as_str()))
}

/// Cached JSON byte lengths for the large, rarely-changing catalog arrays on
/// [`Snapshot`]. Invalidated whenever [`Event::Models`], [`Event::Commands`],
/// [`Event::Skills`], or [`Event::Reset`] is projected.
#[derive(Default)]
pub(super) struct CatalogBytes {
    pub(super) models: Option<usize>,
    pub(super) commands: Option<usize>,
    pub(super) skills: Option<usize>,
}

fn json_bytes<T: serde::Serialize + ?Sized>(value: &T) -> usize {
    let mut counter = ByteCounter(0);
    let _ = serde_json::to_writer(&mut counter, value);
    counter.0
}

/// How much a chat keeps in memory besides its transcript, which is on disk.
///
/// Exact equivalent of [`presentation_bytes`] that reuses cached JSON lengths
/// for `models`, `commands`, and `skills` (each replaced by `[]`, 2 bytes,
/// while measuring the rest of the snapshot).
fn presentation_bytes_cached(state: &mut Snapshot, cache: &mut CatalogBytes) -> usize {
    const EMPTY_ARRAY_BYTES: usize = 2;
    let items = std::mem::take(&mut state.items);
    let child_items: Vec<_> = state
        .subagents
        .iter_mut()
        .map(|agent| std::mem::take(&mut agent.items))
        .collect();
    // Owned edit summaries have their own item/byte budgets; they do not
    // count toward the provider's request/model identity budget.
    let file_changes = std::mem::take(&mut state.file_changes);
    let models = std::mem::take(&mut state.models);
    let commands = std::mem::take(&mut state.commands);
    let skills = std::mem::take(&mut state.skills);
    let models_bytes = *cache.models.get_or_insert_with(|| json_bytes(&models));
    let commands_bytes = *cache.commands.get_or_insert_with(|| json_bytes(&commands));
    let skills_bytes = *cache.skills.get_or_insert_with(|| json_bytes(&skills));
    let base = json_bytes(&*state);
    state.skills = skills;
    state.commands = commands;
    state.models = models;
    state.file_changes = file_changes;
    state.items = items;
    for (agent, items) in state.subagents.iter_mut().zip(child_items) {
        agent.items = items;
    }
    base.saturating_add(models_bytes.saturating_sub(EMPTY_ARRAY_BYTES))
        .saturating_add(commands_bytes.saturating_sub(EMPTY_ARRAY_BYTES))
        .saturating_add(skills_bytes.saturating_sub(EMPTY_ARRAY_BYTES))
}

/// How much a chat keeps in memory besides its transcript, which is on disk.
#[cfg(test)]
fn presentation_bytes(state: &mut Snapshot) -> usize {
    let items = std::mem::take(&mut state.items);
    let child_items: Vec<_> = state
        .subagents
        .iter_mut()
        .map(|agent| std::mem::take(&mut agent.items))
        .collect();
    // Owned edit summaries have their own item/byte budgets; they do not
    // count toward the provider's request/model identity budget.
    let file_changes = std::mem::take(&mut state.file_changes);
    let mut counter = ByteCounter(0);
    let _ = serde_json::to_writer(&mut counter, &*state);
    state.file_changes = file_changes;
    state.items = items;
    for (agent, items) in state.subagents.iter_mut().zip(child_items) {
        agent.items = items;
    }
    counter.0
}

/// Drops at least `excess` bytes of what a chat can do without, if it has that
/// much, and says whether it dropped any: first the inputs of refused calls,
/// oldest first, then the ends of long queued messages. The adapter keeps the
/// messages themselves.
fn trim_presentation(state: &mut Snapshot, excess: usize) -> bool {
    const QUEUED_BYTES: usize = 1024;
    let mut dropped = 0;
    for denial in &mut state.permission_denials {
        if dropped >= excess {
            return true;
        }
        dropped += denial.tool_input.take().map_or(0, |input| input.len());
    }
    for message in state.queued_messages.iter_mut().rev() {
        if dropped >= excess {
            break;
        }
        if message.text.len() > QUEUED_BYTES {
            let end = message.text.floor_char_boundary(QUEUED_BYTES);
            let before = message.text.len();
            message.text.truncate(end);
            message.text.push_str(crate::chat::QueuedMessage::CUT);
            dropped += before.saturating_sub(message.text.len());
            message.editable = false;
        }
    }
    dropped > 0
}

#[cfg(test)]
mod trim_tests {
    use super::*;
    use crate::chat::{
        Item, ItemContent, PermissionDenial, Phase, QueuedMessage, Role, ToolStatus,
    };

    #[test]
    fn a_subagents_text_is_not_counted_again_only_where_the_count_stays() {
        let item = |id: &str, content| Event::SubagentItem {
            id: "child".into(),
            item: Item {
                id: id.into(),
                role: Role::Assistant,
                content,
                started_at: None,
                at: None,
            },
        };
        let text = |child: &str, id: &str, bytes: usize| Event::SubagentTextDelta {
            id: child.into(),
            item_id: id.into(),
            role: Role::Assistant,
            thinking: false,
            delta: "x".repeat(bytes),
        };
        let mut state = Snapshot::default();
        let mut apply = |event: Event| {
            let before = presentation_bytes(&mut state);
            let skipped = lengthens_child_item(&state, &event);
            apply_event(&mut state, &mut BTreeMap::new(), event);
            let after = presentation_bytes(&mut state);
            (skipped, after.saturating_sub(before))
        };
        // What it lists is counted.
        let (skipped, grown) = apply(text("child", "streamed", 10));
        assert!(!skipped && grown > 0, "a subagent: {grown}");
        let (skipped, grown) = apply(text("child", "next", 10));
        assert!(!skipped && grown > 0, "an item: {grown}");
        let whole = ItemContent::Text {
            text: "x".into(),
            thinking: false,
            phase: Phase::Final,
        };
        assert!(!apply(item("whole", whole)).0);
        let tool = ItemContent::Tool {
            name: "Bash".into(),
            input: String::new(),
            output: String::new(),
            status: ToolStatus::Running,
        };
        assert!(!apply(item("tool", tool)).0);

        assert_eq!(apply(text("child", "streamed", 10_000)), (true, 0));
        let output = Event::SubagentOutputDelta {
            id: "child".into(),
            item_id: "tool".into(),
            offset: 0,
            delta: "x".repeat(10_000),
        };
        assert_eq!(apply(output), (true, 0));
        // An item it has whole also says how long it is: 1, then 10001.
        assert_eq!(apply(text("child", "whole", 10_000)), (true, 4));
    }

    #[test]
    fn only_a_repeat_of_the_conversations_name_is_not_counted() {
        let named = |id: &str, title: Option<&str>| Event::Session {
            id: id.into(),
            title: title.map(str::to_owned),
        };
        let mut state = Snapshot::default();
        let mut apply = |event: Event| {
            let before = presentation_bytes(&mut state);
            let skipped = repeats_identity(&state, &event);
            apply_event(&mut state, &mut BTreeMap::new(), event);
            (skipped, presentation_bytes(&mut state) != before)
        };
        assert_eq!(apply(named("first", None)), (false, true));
        assert_eq!(apply(named("first", None)), (true, false));
        assert_eq!(apply(named("first", Some("A title"))), (false, true));
        assert_eq!(apply(named("first", None)), (true, false));
        assert_eq!(apply(named("another", None)), (false, true));
    }

    #[test]
    fn a_chat_with_many_refused_calls_and_queued_messages_stays_within_its_limit() {
        let input = |byte: &str| Some(byte.repeat(PermissionDenial::INPUT_LIMIT));
        let mut state = Snapshot {
            permission_denials: (0..PermissionDenial::LIMIT)
                .map(|index| PermissionDenial {
                    tool_use_id: format!("call-{index}"),
                    tool_name: "Write".into(),
                    tool_input: input("x"),
                    reason: "Not allowed".into(),
                    reason_type: None,
                    agent_id: None,
                })
                .collect(),
            ..Snapshot::default()
        };
        let excess = presentation_bytes(&mut state) - TRIMMED_STATE;
        assert!(trim_presentation(&mut state, excess));
        assert!(presentation_bytes(&mut state) <= STATE_LIMIT);
        // Every refusal is still listed, and the newest can be tried again.
        assert_eq!(state.permission_denials.len(), PermissionDenial::LIMIT);
        assert!(state.permission_denials[0].tool_input.is_none());
        assert_eq!(
            state.permission_denials.last().unwrap().tool_input,
            input("x")
        );

        state.queued_messages = (0..QueuedMessage::LIMIT)
            .map(|index| {
                QueuedMessage::new(format!("{index}"), "y".repeat(QueuedMessage::PREVIEW_BYTES))
            })
            .collect();
        let excess = presentation_bytes(&mut state) - TRIMMED_STATE;
        assert!(trim_presentation(&mut state, excess));
        assert!(presentation_bytes(&mut state) <= STATE_LIMIT);
        assert_eq!(state.queued_messages.len(), QueuedMessage::LIMIT);
        // What runs next is still whole; a shortened one can't be edited.
        assert!(state.queued_messages[0].editable);
        assert!(!state.queued_messages.last().unwrap().editable);

        assert!(!trim_presentation(&mut Snapshot::default(), 1));
    }

    #[test]
    fn step_becomes_busy_after_is_positional_and_stops_at_idle_reset_or_exit() {
        assert!(step_becomes_busy_after(&[
            Event::TurnStartConfirmed,
            Event::Status {
                busy: true,
                detail: "Working".into(),
            },
        ]));
        assert!(!step_becomes_busy_after(&[]));
        assert!(!step_becomes_busy_after(&[
            Event::Status {
                busy: false,
                detail: "Done".into(),
            },
            Event::Status {
                busy: true,
                detail: "Later".into(),
            },
        ]));
        assert!(!step_becomes_busy_after(&[
            Event::Reset {
                reason: "reset".into(),
            },
            Event::Status {
                busy: true,
                detail: "Later".into(),
            },
        ]));
        assert!(!step_becomes_busy_after(&[
            Event::Exited { code: Some(0) },
            Event::Status {
                busy: true,
                detail: "Later".into(),
            },
        ]));
    }

    #[test]
    fn catalog_bytes_cache_matches_full_presentation_bytes_across_updates() {
        let mut state = Snapshot::default();
        let mut cache = CatalogBytes::default();
        assert_eq!(
            presentation_bytes_cached(&mut state, &mut cache),
            presentation_bytes(&mut state)
        );

        state.models = (0..24)
            .map(|index| crate::chat::Model {
                id: format!("model-{index}"),
                label: format!("Model {index} with detailed description"),
                reasoning: vec!["low".into(), "medium".into(), "high".into()],
            })
            .collect();
        state.commands = (0..60)
            .map(|index| crate::chat::SlashCommand {
                name: format!("cmd-{index}"),
                description: format!("Slash command {index} description text for benchmarking"),
            })
            .collect();
        state.skills = (0..80)
            .map(|index| crate::chat::Skill {
                name: format!("skill-{index}"),
                description: format!(
                    "Detailed skill {index} description explaining triggers and usage"
                ),
                invocation: format!("/skill-{index}"),
            })
            .collect();
        cache = CatalogBytes::default();
        assert_eq!(
            presentation_bytes_cached(&mut state, &mut cache),
            presentation_bytes(&mut state)
        );

        let full_started = std::time::Instant::now();
        let mut full_sum = 0usize;
        for step in 0..200 {
            state.detail = format!("Working step {step}");
            full_sum = full_sum.wrapping_add(presentation_bytes(&mut state));
        }
        let full_elapsed = full_started.elapsed();

        let cached_started = std::time::Instant::now();
        let mut cached_sum = 0usize;
        for step in 0..200 {
            state.detail = format!("Working step {step}");
            cached_sum = cached_sum.wrapping_add(presentation_bytes_cached(&mut state, &mut cache));
        }
        let cached_elapsed = cached_started.elapsed();
        assert_eq!(cached_sum, full_sum);
        eprintln!(
            "presentation_bytes x200 (24 models, 60 commands, 80 skills): full={full_elapsed:?} cached={cached_elapsed:?}"
        );

        // Mutating each catalog and invalidating its slot stays bit-exact.
        state.models.truncate(3);
        cache.models = None;
        assert_eq!(
            presentation_bytes_cached(&mut state, &mut cache),
            presentation_bytes(&mut state)
        );
        state.commands.clear();
        cache.commands = None;
        assert_eq!(
            presentation_bytes_cached(&mut state, &mut cache),
            presentation_bytes(&mut state)
        );
        state.skills.truncate(5);
        cache.skills = None;
        assert_eq!(
            presentation_bytes_cached(&mut state, &mut cache),
            presentation_bytes(&mut state)
        );
    }
}
