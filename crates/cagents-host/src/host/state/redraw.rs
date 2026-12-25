//! Terminal redraw planning, coalesced frame encoding, and output/event broadcast for [`HostState`].

use super::*;
use crate::host::delivery::publish;

pub(super) fn broadcast_output(host: &Weak<HostLock>, terminal_id: TerminalId, sequence: u64) {
    let Some(host) = host.upgrade() else { return };
    let presentation = host.presentation();
    let proof = presentation.proof();
    let watchers = presentation.watchers();
    let mut inner = presentation.lock();
    let presentation::PresentationState {
        subscriptions,
        workers,
        ..
    } = &mut *inner;
    let Some(subscribers) = subscriptions.by_terminal.get(&terminal_id) else {
        return;
    };
    let mut needs_output = false;
    for (&client, &visibility) in subscribers {
        if visibility == TerminalVisibility::Visible {
            continue;
        }
        let Some(observation) = subscriptions.output.get_mut(&(client, terminal_id)) else {
            continue;
        };
        if observation.notified {
            continue;
        }
        if sequence > observation.after_sequence
            && let Some(delivery) = watchers.delivery(client)
        {
            observation.notified = delivery
                .push(Outbound::broadcast(
                    proof,
                    ServerMessage::TerminalObserved {
                        terminal_id,
                        epoch: observation.epoch,
                    },
                ))
                .is_ok();
        }
        needs_output |= !observation.notified;
    }
    if let Some(worker) = workers.get(&terminal_id) {
        if needs_output {
            worker.handle.observe_next_output();
        } else {
            worker.handle.stop_observing_output();
        }
    }
}

type RedrawSender = crossbeam_channel::Sender<Weak<TerminalRedraw>>;

/// One sleeping dispatcher for steady-state redraws, separate from terminal events.
pub(super) fn redraw_notifier() -> Option<&'static RedrawSender> {
    static NOTIFIER: OnceLock<Option<RedrawSender>> = OnceLock::new();
    NOTIFIER
        .get_or_init(|| {
            // Live workers need at most one slot each. Cap retired tickets
            // too, in case terminals churn while delivery is delayed.
            let (send, pending) = crossbeam_channel::bounded::<Weak<TerminalRedraw>>(MAX_TERMINALS);
            match thread::Builder::new()
                .name("terminal-redraw".into())
                .spawn(move || {
                    for redraw in pending {
                        if let Some(redraw) = redraw.upgrade() {
                            redraw.deliver_pending();
                        }
                    }
                }) {
                Ok(_) => Some(send),
                Err(error) => {
                    tracing::warn!(%error, "terminal redraws will run synchronously");
                    None
                }
            }
        })
        .as_ref()
}

/// Binds redraw wakes before Host publication without a strong callback cycle.
pub(super) struct TerminalRedraw {
    host: Weak<HostLock>,
    terminal_id: TerminalId,
    pub(super) worker: OnceLock<crate::terminal::WeakTerminalHandle>,
    pending_generation: AtomicU64,
    pub(super) notifier: Option<RedrawSender>,
}

impl TerminalRedraw {
    pub(super) fn new(
        host: Weak<HostLock>,
        terminal_id: TerminalId,
        notifier: Option<RedrawSender>,
    ) -> Self {
        Self {
            host,
            terminal_id,
            worker: OnceLock::new(),
            pending_generation: AtomicU64::new(0),
            notifier,
        }
    }

    pub(super) fn publish(self: &Arc<Self>, generation: u64) {
        if generation == 0 || self.worker.get().is_none() {
            return;
        }
        // Queue one weak ticket for this worker. A newer wake can replace a
        // queued generation, or enqueue another ticket while it is delivered.
        if self
            .pending_generation
            .fetch_max(generation, Ordering::AcqRel)
            == 0
            && self
                .notifier
                .as_ref()
                .is_none_or(|send| send.try_send(Arc::downgrade(self)).is_err())
        {
            // A full or unavailable dispatcher falls back to synchronous
            // delivery. This wake is needed to return the worker's credit.
            self.deliver_pending();
        }
    }

    pub(super) fn deliver_pending(&self) {
        let generation = self.pending_generation.swap(0, Ordering::AcqRel);
        if generation != 0
            && let Some(worker) = self.worker.get().and_then(|worker| worker.upgrade())
        {
            self.broadcast(generation, &worker, Recipients::Acknowledged);
        }
    }

    fn broadcast(&self, generation: u64, worker: &TerminalHandle, recipients: Recipients) {
        // A visual callback can fail without taking down the dispatcher or
        // dropping a terminal event that still needs to be recorded.
        let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            broadcast_redraw_to(&self.host, self.terminal_id, generation, worker, recipients);
        }));
    }

    pub(super) fn record_event(self: &Arc<Self>, worker: &TerminalHandle, event: TerminalEvent) {
        let completed = matches!(
            event,
            TerminalEvent::Completed { .. } | TerminalEvent::CompletedWithoutStatus
        );
        let retires_surface = match &event {
            TerminalEvent::Exited {
                exit_code, signal, ..
            } => *exit_code != 0 || signal.is_some(),
            _ => completed,
        };
        if retires_surface {
            // The published grid may still have a queued visual wake. Give
            // visible readers its frame before the event can hibernate their
            // surface. A clean root exit leaves presentation active. A
            // subscriber still drawing its last frame gets this one too: it
            // stops acknowledging once its surface retires.
            self.broadcast(worker.generation(), worker, Recipients::Final);
        }
        record_event_from(&self.host, self.terminal_id, event, Some(worker));
        if completed {
            // Keep the follow-up wake for view changes during completion.
            self.publish(worker.generation());
        }
    }
}

/// How long one redraw broadcast holds the host lock, for the opt-in
/// `cagents::terminal_pipeline` trace. Disabled, it reads no clock.
pub(super) struct HostHold {
    enabled: bool,
    since: Option<Instant>,
    held: Duration,
}

impl HostHold {
    fn new() -> Self {
        Self {
            enabled: tracing::enabled!(target: "cagents::terminal_pipeline", tracing::Level::TRACE),
            since: None,
            held: Duration::ZERO,
        }
    }

    fn acquired(&mut self) {
        if self.enabled {
            self.since = Some(Instant::now());
        }
    }

    fn released(&mut self) {
        if let Some(since) = self.since.take() {
            self.held += since.elapsed();
        }
    }

    /// Records one sample, the total hold, per broadcast that queued at least
    /// one frame. Broadcasts that queued only notifications or a Hide are not
    /// sampled.
    fn report(&self, queued_frames: usize) {
        if self.enabled && queued_frames > 0 {
            tracing::trace!(target: "cagents::terminal_pipeline", stage = "redraw_host_lock",
                elapsed_ns = self.held.as_nanos() as u64, frames = queued_frames);
        }
    }
}

/// Publishes a repaint to every visible subscriber of this exact worker.
///
/// A subscriber for which the daemon already recorded the exact capture it last
/// delivered receives the repaint itself, diff-encoded against that capture,
/// rather than a `Redraw` notification the client would have to answer with a
/// `ClientRequest::Snapshot` naming the very base the daemon already knew. That
/// request carried no information and cost a socket round trip on every frame,
/// so steady-state frame rate was set by IPC latency instead of by work.
/// `Redraw` remains the message for a subscriber with no recorded base — attach,
/// resume and reveal still fetch a full grid through the request path.
///
/// The worker's capture credit is shared: it captures again once any visible
/// subscriber acknowledges, so the fastest one sets the pace. Each subscriber
/// still holds at most one unacknowledged frame. A redraw skips a subscriber
/// that has not acknowledged the last frame it was sent, and its
/// acknowledgement brings it the current screen ([`acknowledge_redraw`]). A
/// slow subscriber beside a fast one, such as a device window over ssh beside
/// the phone, so skips frames instead of filling its delivery queue with
/// frames that cannot be coalesced until the daemon disconnects it.
///
/// Building wire rows copies every changed cell, and every cell of a full
/// repaint, once per subscriber. That work happens outside the host lock,
/// which every client request, chat actor and scheduler shares. The lock is
/// taken twice: [`plan_redraw`] validates the worker, reads visibility and
/// each subscriber's base, and [`commit_redraw`] queues each frame only if
/// nothing presented that subscriber in between. Recording a frame as sent
/// and queuing it happen under one hold, so the queue holds frames in the
/// order they were recorded and every delta is relative to the frame queued
/// before it.
#[cfg(test)]
pub(super) fn broadcast_redraw(
    host: &Weak<HostLock>,
    terminal_id: TerminalId,
    generation: u64,
    worker: &TerminalHandle,
) {
    broadcast_redraw_to(
        host,
        terminal_id,
        generation,
        worker,
        Recipients::Acknowledged,
    );
}

/// Which visible subscribers a redraw broadcast may send a frame.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Recipients {
    /// Each subscriber that acknowledged the last frame it was sent.
    Acknowledged,
    /// Every subscriber: the last screen before an exit retires surfaces.
    Final,
    /// Only this subscriber, which just acknowledged the frame it held while
    /// a redraw skipped it.
    Owed(ClientId),
}

pub(super) fn broadcast_redraw_to(
    host: &Weak<HostLock>,
    terminal_id: TerminalId,
    generation: u64,
    worker: &TerminalHandle,
    recipients: Recipients,
) {
    let Some(host) = host.upgrade() else {
        return;
    };
    let presentation = host.presentation();
    let mut hold = HostHold::new();
    let planned = {
        let mut inner = presentation.lock();
        hold.acquired();
        let planned = plan_redraw_locked(
            &mut inner,
            presentation.proof(),
            presentation.watchers(),
            terminal_id,
            generation,
            worker,
            recipients,
        );
        hold.released();
        planned
    };
    if planned.is_empty() {
        return;
    }
    let encoded = planned
        .into_iter()
        .map(PlannedFrame::encode)
        .collect::<Vec<_>>();
    let committed = {
        let mut inner = presentation.lock();
        hold.acquired();
        let committed = commit_redraw_locked(
            &mut inner,
            presentation.proof(),
            presentation.watchers(),
            terminal_id,
            worker,
            encoded,
        );
        hold.released();
        committed
    };
    hold.report(committed.queued);
    // Dropped here, outside the lock: the replaced bases free the rows only
    // they still referenced, and refused frames free their wire rows.
    drop(committed);
}

/// Settles a subscriber's `AcknowledgeRedraw`. One presentation-lock hold
/// records it; the worker's capture credit is returned after releasing the
/// lock, since that may wake the host synchronously. A subscriber a redraw
/// skipped while this frame was in flight is then sent the current screen, as
/// a delta against the frame it just acknowledged.
pub(in crate::host) fn acknowledge_redraw(
    host: &SharedHost,
    client_id: ClientId,
    terminal_id: TerminalId,
    generation: u64,
) -> Result<(), ProtocolError> {
    let acknowledgement =
        host.presentation()
            .acknowledge_redraw(client_id, terminal_id, generation)?;
    let presentation::RedrawAcknowledgement {
        handle,
        source,
        owed,
    } = acknowledgement;
    handle.acknowledge_redraw(source);
    if owed {
        // As on the redraw dispatcher, a failed visual callback must not take
        // down the connection that acknowledged.
        let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            broadcast_redraw_to(
                &Arc::downgrade(host),
                terminal_id,
                handle.generation(),
                &handle,
                Recipients::Owed(client_id),
            );
        }));
    }
    Ok(())
}

/// A repaint whose subscriber state was read under the host lock, to be
/// encoded outside it.
pub(super) struct PlannedFrame {
    client_id: ClientId,
    delivery: Arc<DeliveryQueue>,
    /// The viewport's identity and geometry when planned. Presentation
    /// revisions can repeat across attachments to the same worker.
    viewport_epoch: u64,
    /// The subscriber's presentation revision when planned.
    pub(super) revision: u64,
    /// The worker generation `projected` was captured at.
    source: u64,
    /// The capture, numbered with the subscriber's presentation revision.
    projected: Arc<RenderSnapshot>,
    /// The frame this subscriber was last recorded as sent.
    recorded: Option<Arc<RenderSnapshot>>,
    /// Whether `recorded` is known to be queued ahead of this frame, and so
    /// can be its delta base.
    delta: bool,
}

pub(super) struct EncodedFrame {
    planned: PlannedFrame,
    wire: TerminalSnapshot,
}

impl PlannedFrame {
    /// Builds the wire frame. Pure: both snapshots are immutable.
    pub(super) fn encode(self) -> EncodedFrame {
        let wire = match &self.recorded {
            Some(base) if self.delta => TerminalSnapshot::diff(&self.projected, base),
            _ => TerminalSnapshot::full(&self.projected),
        };
        EncodedFrame {
            planned: self,
            wire,
        }
    }
}

/// The first hold of a redraw broadcast. Returns the frames to encode; every
/// other outcome is settled here.
#[cfg(test)]
pub(super) fn plan_redraw(
    state: &mut HostState,
    terminal_id: TerminalId,
    generation: u64,
    worker: &TerminalHandle,
    recipients: Recipients,
) -> Vec<PlannedFrame> {
    let mut inner = state.presentation.lock();
    plan_redraw_locked(
        &mut inner,
        state.presentation.proof(),
        state.presentation.watchers(),
        terminal_id,
        generation,
        worker,
        recipients,
    )
}

fn plan_redraw_locked(
    inner: &mut presentation::PresentationState,
    proof: &Arc<HostSessionProof>,
    watchers: &watchers::SharedWatchers,
    terminal_id: TerminalId,
    generation: u64,
    worker: &TerminalHandle,
    recipients: Recipients,
) -> Vec<PlannedFrame> {
    // Retirement does not drain queued callbacks. Validate the original
    // worker under the same lock as visibility and viewport work; an earlier
    // identity check could race a same-ID replacement.
    if !inner
        .workers
        .get(&terminal_id)
        .is_some_and(|entry| entry.handle.same_worker(worker))
    {
        return Vec::new();
    }
    let visible = inner
        .subscriptions
        .by_terminal
        .get(&terminal_id)
        .into_iter()
        .flat_map(|clients| clients.iter())
        .filter(|(_, visibility)| **visibility == TerminalVisibility::Visible)
        .map(|(client_id, _)| *client_id)
        .collect::<Vec<_>>();
    if visible.is_empty() {
        // Requested under the lock, as attachment and reveal changes are, so
        // a newer request from either always replaces this one.
        if inner.subscriptions.visibility(terminal_id) == TerminalVisibility::Hidden {
            worker.set_host_visibility(TerminalVisibility::Hidden);
        }
        return Vec::new();
    }
    // The identity check above makes this the record's own published capture.
    let capture = worker.snapshot();
    let mut planned = Vec::new();
    for client_id in visible {
        if let Recipients::Owed(owed) = recipients
            && owed != client_id
        {
            continue;
        }
        // A closed connection refuses every frame. Building one for it would
        // only free it under the commit's hold.
        let Some(delivery) = watchers
            .delivery(client_id)
            .filter(|delivery| !delivery.is_closed())
        else {
            continue;
        };
        let key = (client_id, terminal_id);
        let mut revision = inner.presentation_observed(client_id, terminal_id, generation);
        let Subscriptions {
            viewports, sent, ..
        } = &mut inner.subscriptions;
        let Some(view) = viewports.get_mut(&key) else {
            continue;
        };
        let direct = !capture.detached
            && capture.scroll.offset == capture.scroll.max_offset()
            && view.scrolled().is_none()
            && view.size.is_none_or(|size| size.rows == capture.rows);
        if !direct {
            let _ = delivery.push(Outbound::broadcast(
                proof,
                ServerMessage::Redraw {
                    terminal_id,
                    generation: revision,
                },
            ));
            continue;
        }
        let recorded = sent.get(&key);
        if recorded.is_some_and(|sent| sent.snapshot.generation >= revision) {
            // The subscriber was already sent a frame with this number; it
            // drops another. A stale wake carries nothing newer. A newer
            // capture under an old wake needs a number of its own, or it
            // would be recorded as sent while the subscriber discards it.
            if view.acknowledged_source == capture.generation {
                continue;
            }
            view.advance(capture.generation);
            revision = view.revision;
        }
        // One frame in flight per subscriber. Snapshots cannot be coalesced
        // in its delivery queue, so pushing every capture the fastest
        // subscriber paces would overflow a slower one.
        if recipients != Recipients::Final
            && recorded.is_some_and(|sent| sent.snapshot.generation > view.acknowledged)
        {
            view.owed = true;
            continue;
        }
        let mut projected = (*capture).clone();
        projected.generation = revision;
        planned.push(PlannedFrame {
            client_id,
            delivery,
            viewport_epoch: view.epoch,
            revision,
            source: capture.generation,
            projected: Arc::new(projected),
            recorded: recorded.map(|sent| Arc::clone(&sent.snapshot)),
            delta: recorded.is_some_and(|sent| sent.queued),
        });
    }
    planned
}

/// What a commit queued, and what it no longer needs. The caller drops it
/// after releasing the lock.
pub(super) struct Committed {
    queued: usize,
    /// Each planned frame's recorded base, now replaced or abandoned.
    bases: Vec<Option<Arc<RenderSnapshot>>>,
    /// Frames refused because their subscriber changed or left.
    refused: Vec<EncodedFrame>,
}

/// The second hold of a redraw broadcast: queues each encoded frame whose
/// subscriber is still exactly as planned, and records it as sent.
///
/// A subscriber presented in between — a resize, scroll, snapshot reply,
/// reveal, or a concurrent broadcast's frame — gets a `Redraw` at its current
/// revision instead. The frame would be numbered or based on a presentation
/// the subscriber no longer has; the notification lets it fetch the current
/// one through the request path.
#[cfg(test)]
pub(super) fn commit_redraw(
    state: &mut HostState,
    terminal_id: TerminalId,
    worker: &TerminalHandle,
    frames: Vec<EncodedFrame>,
) -> Committed {
    let mut inner = state.presentation.lock();
    commit_redraw_locked(
        &mut inner,
        state.presentation.proof(),
        state.presentation.watchers(),
        terminal_id,
        worker,
        frames,
    )
}

fn commit_redraw_locked(
    inner: &mut presentation::PresentationState,
    proof: &Arc<HostSessionProof>,
    watchers: &watchers::SharedWatchers,
    terminal_id: TerminalId,
    worker: &TerminalHandle,
    frames: Vec<EncodedFrame>,
) -> Committed {
    let mut committed = Committed {
        queued: 0,
        bases: Vec::with_capacity(frames.len()),
        refused: Vec::new(),
    };
    // A same-ID replacement may have been installed while encoding. Nothing
    // from the retired worker may reach its subscribers.
    if !inner
        .workers
        .get(&terminal_id)
        .is_some_and(|entry| entry.handle.same_worker(worker))
    {
        committed.refused = frames;
        return committed;
    }
    let subscriptions = &mut inner.subscriptions;
    for frame in frames {
        let planned = &frame.planned;
        let key = (planned.client_id, terminal_id);
        let still_visible = subscriptions
            .by_terminal
            .get(&terminal_id)
            .and_then(|subscribers| subscribers.get(&planned.client_id))
            == Some(&TerminalVisibility::Visible);
        let same_connection = watchers.same_delivery(planned.client_id, &planned.delivery)
            && !planned.delivery.is_closed();
        let unchanged_base = match (subscriptions.sent.get(&key), &planned.recorded) {
            (Some(sent), Some(recorded)) => Arc::ptr_eq(&sent.snapshot, recorded),
            (None, None) => true,
            _ => false,
        };
        let current_view = subscriptions
            .viewports
            .get_mut(&key)
            .filter(|_| still_visible && same_connection);
        match current_view {
            Some(view)
                if view.epoch == planned.viewport_epoch
                    && view.revision == planned.revision
                    && unchanged_base =>
            {
                let EncodedFrame { planned, wire } = frame;
                view.acknowledged_source = planned.source;
                subscriptions.record_sent(planned.client_id, terminal_id, planned.projected, true);
                let _ = planned.delivery.push(Outbound::broadcast(
                    proof,
                    ServerMessage::Snapshot {
                        terminal_id,
                        snapshot: wire,
                    },
                ));
                committed.queued += 1;
                committed.bases.push(planned.recorded);
            }
            Some(view) => {
                let _ = planned.delivery.push(Outbound::broadcast(
                    proof,
                    ServerMessage::Redraw {
                        terminal_id,
                        generation: view.revision,
                    },
                ));
                committed.refused.push(frame);
            }
            None => committed.refused.push(frame),
        }
    }
    committed
}

#[cfg(test)]
pub(in crate::host) fn record_event(
    host: &Weak<HostLock>,
    terminal_id: TerminalId,
    event: TerminalEvent,
) {
    record_event_from(host, terminal_id, event, None);
}
pub(super) fn record_event_from(
    host: &Weak<HostLock>,
    terminal_id: TerminalId,
    event: TerminalEvent,
    worker: Option<&TerminalHandle>,
) {
    let Some(host) = host.upgrade() else {
        return;
    };
    let recipient = match &event {
        TerminalEvent::SearchResults { owner, .. } => *owner,
        _ => None,
    };
    let completed_without_status = matches!(event, TerminalEvent::CompletedWithoutStatus);
    let completed = completed_without_status || matches!(event, TerminalEvent::Completed { .. });
    let wire_event = WireTerminalEvent::from(event);
    let (proof, sequence, deliveries, wake_exit) = {
        let mut state = host.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        let client_ids = state.presentation.clients(terminal_id);
        let proof = state.proof_handle();
        let Some(record) = state.terminals.get_mut(&terminal_id) else {
            return;
        };
        if worker.is_some_and(|worker| !record.handle.same_worker(worker)) {
            return;
        }
        let mut terminal_origin = None;
        let mut ownership_changed = match &wire_event {
            WireTerminalEvent::ResumeHintChanged { hint } => {
                if record.set_resume_hint(hint.as_deref()) {
                    host.presentation()
                        .set_resume_hint(terminal_id, &record.handle, hint.clone());
                    if let Some(updates) = host.services().terminal_metadata() {
                        updates.offer(terminal_id);
                    }
                    terminal_origin = Some((
                        record.session.agent_resume_recipe(),
                        record.execution_environment.clone(),
                    ));
                    true
                } else {
                    false
                }
            }
            _ => false,
        };
        record.event_sequence = record.event_sequence.saturating_add(1);
        let sequence = record.event_sequence;
        // A spinner retitles the terminal several times a second; only a
        // change in what the title calls its agent reaches the phone.
        let mut agent_renamed = false;
        if let WireTerminalEvent::TitleChanged { title } = &wire_event {
            let before = record.agent_terminal_title().map(str::to_owned);
            let clamped: String = title
                .chars()
                .take(crate::terminal_ipc::MAX_TERMINAL_TITLE_CHARACTERS)
                .collect();
            record.display_title = Some(clamped.clone());
            host.presentation()
                .set_display_title(terminal_id, &record.handle, Some(clamped));
            agent_renamed = record.agent_terminal_title() != before.as_deref();
            record.agent_titled = record.agent_provider.is_some();
        }
        if let WireTerminalEvent::ConversationTitleChanged { title } = &wire_event {
            if title.is_empty() {
                // The provider now reports an unnamed conversation. A newly
                // attached window must not suggest the former name again.
                record.conversation_title = None;
                record.events.retain(|(_, event)| {
                    !matches!(event, WireTerminalEvent::ConversationTitleChanged { .. })
                });
                host.presentation()
                    .set_conversation_title(terminal_id, &record.handle, None);
            } else {
                record.conversation_title = Some((sequence, title.clone()));
                host.presentation().set_conversation_title(
                    terminal_id,
                    &record.handle,
                    Some(title.clone()),
                );
            }
        }
        if let WireTerminalEvent::WorkingDirectoryChanged { path } = &wire_event {
            record.working_directory = Some((sequence, path.clone()));
            host.presentation()
                .set_working_directory(terminal_id, &record.handle, path.clone());
        }
        let provider_changed = match &wire_event {
            WireTerminalEvent::AgentActivityChanged { activity } => {
                let provider = activity.as_ref().map(|activity| activity.provider);
                std::mem::replace(&mut record.agent_provider, provider) != provider
            }
            _ => false,
        };
        if matches!(
            wire_event,
            WireTerminalEvent::AgentActivityChanged { activity: Some(_) }
        ) {
            let process = record
                .handle
                .cached_agent_process()
                .map(|process| process.identity());
            // The same agent may be back from the background or a missed look.
            if process.map_or(provider_changed, |_| process != record.last_agent) {
                record.agent_titled = false;
            }
            record.last_agent = process.or(record.last_agent);
        }
        let agent_left = provider_changed && record.agent_provider.is_none();
        // Not an agent's arrival, nor a name withdrawn, as its arrival does
        // to the last one's: neither names anything. Nor a title under a name
        // that stands, which could be read once it is gone.
        let named = match &wire_event {
            WireTerminalEvent::ConversationTitleChanged { title } => !title.is_empty(),
            _ => agent_renamed && record.conversation_title.is_none(),
        };
        let names_channel = named && record.channel_name().is_some();
        let exit = if let WireTerminalEvent::Exited {
            exit_code, signal, ..
        } = &wire_event
        {
            let code = signal
                .is_none()
                .then(|| i32::try_from(*exit_code).ok())
                .flatten();
            let occurred_at_unix_ms = record
                .handle
                .completed_exit()
                .filter(|completed| completed.code == code && completed.signal == *signal)
                .map_or_else(unix_time_ms, |completed| completed.occurred_at_unix_ms);
            Some(TerminalExit {
                code,
                signal: signal.clone(),
                occurred_at_unix_ms,
            })
        } else if completed_without_status {
            record.handle.completed_without_status().cloned()
        } else if completed && record.last_exit.is_none() {
            record.handle.completed_exit().cloned()
        } else {
            None
        };
        let root_ended = exit.is_some();
        if let Some(exit) = exit {
            ownership_changed = true;
            record.running = false;
            record.last_exit = Some(exit);
        }
        if !matches!(
            wire_event,
            WireTerminalEvent::ClipboardText { .. }
                | WireTerminalEvent::SearchResults { .. }
                // What a program copied is news once. Replayed to a window that
                // attaches later, it would replace what is on the clipboard by then.
                | WireTerminalEvent::ClipboardWrite { .. }
        ) {
            record.events.push_back((sequence, wire_event.clone()));
        }
        while record.events.len() > EVENT_REPLAY_CAPACITY {
            record.events.pop_front();
        }
        if let Some((Some(recipe), execution)) = terminal_origin
            && !state.chats.contains_key(&terminal_id)
        {
            state.record_terminal_recipe_origin(&recipe, execution.as_ref());
        }
        if ownership_changed {
            state.inventory_generation += 1;
        }
        if completed
            || agent_renamed
            || matches!(
                wire_event,
                WireTerminalEvent::ConversationTitleChanged { .. }
                    | WireTerminalEvent::WorkingDirectoryChanged { .. }
                    | WireTerminalEvent::AgentActivityChanged { .. }
                    | WireTerminalEvent::Exited { .. }
            )
        {
            state.mobile_sessions_changed();
        }
        let deliveries = client_ids
            .into_iter()
            .filter(|client_id| recipient.is_none_or(|owner| owner == *client_id))
            .filter_map(|client_id| state.clients.get(&client_id).cloned())
            .collect::<Vec<_>>();
        // This observer is already installed before adoption commit. It
        // covers natural completion even when later publication failed, and
        // a restored original has no local child-reaper reservation to wake.
        let wake_exit = state.ordinary_exit_cleanup_pending() && worker.is_some() && completed;
        if root_ended || matches!(wire_event, WireTerminalEvent::AgentActivityChanged { .. }) {
            state.tally_updates.notify_one();
            if let Some(work) = state.services.work() {
                work.activity_changed(terminal_id);
            }
        }
        // Another agent may name the channel once this one is gone.
        if (names_channel || agent_left || root_ended)
            && let Some(titles) = state.services.channel_titles()
        {
            titles.offer(crate::host::workspace::titles::Target::Terminal(
                terminal_id,
            ));
        }
        // The exact worker's provider can now receive inbox attention, or
        // its departure can leave a single live member of a lineage.
        if (provider_changed || completed)
            && let Some(courier) = state.services.mailbox()
        {
            courier.wake();
        }
        (proof, sequence, deliveries, wake_exit)
    };
    if wake_exit {
        crate::daemon::wake();
    }
    publish(&proof, deliveries.iter().map(Arc::as_ref), || {
        ServerMessage::Event {
            terminal_id,
            sequence,
            event: wire_event,
        }
    });
}
