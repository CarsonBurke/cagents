use super::*;
use crate::model::{
    BootId, HostIncarnation, HostSessionId, HostSessionProof, LaunchRecipe, TerminalContinuity,
};
use std::{
    collections::VecDeque,
    sync::{
        Mutex,
        atomic::{AtomicBool, AtomicUsize},
    },
};

type Record = crate::upgrade::floor::Record;

#[test]
fn inherited_checkpoint_input_opens_at_the_start_in_the_child() {
    let expected = br#"{"checkpoint":"private update input"}"#;
    let mut file = anonymous_file().unwrap();
    file.write_all(expected).unwrap();
    let mut file = seal_file(file).unwrap();
    file.seek(SeekFrom::Start(0)).unwrap();
    let fd = file.as_raw_fd();
    let mut command = Command::new("cat");
    command.arg(crate::descriptor::inherited_file_path(fd));
    candidate::inherit(&mut command, fd);
    let output = command.output().unwrap();
    assert!(output.status.success(), "{:?}", output.stderr);
    assert_eq!(output.stdout, expected);
}

struct FakeSource {
    preparation_mode: PreparationMode,
    preview: impact::Preview,
    inventory: Inventory,
    events: Arc<Mutex<Vec<String>>>,
    observations: Arc<AtomicUsize>,
    settled: Arc<AtomicBool>,
    records: Arc<Mutex<Vec<Record>>>,
    outcomes: VecDeque<ShutdownOutcome>,
    prepare_refusals: usize,
    prepare_busy: bool,
    shutdown_busy: bool,
    transient_task_at_shutdown_preflight: bool,
    transient_task_at_shutdown_confirm: bool,
    lose_prepare_ack: bool,
    predicted_service: bool,
    predict_service_once: bool,
    fail_inventory: bool,
    existing_checkpoint: bool,
    work_arrives_during_preparation: bool,
    /// The carried terminal is given input as preparation begins, which its
    /// program reads once the source has been observed this many times.
    terminal_input_read_after: Option<usize>,
    turn_after_terminal_input: Option<TerminalId>,
    paired_input_during_window_save: Option<TerminalId>,
    /// Cancels the update while it waits for that terminal's input.
    cancel_while_terminal_settles: Option<PathBuf>,
    /// A conversation starts a turn the confirmation did not cover while
    /// the update waits for that terminal's input.
    turn_while_terminal_settles: bool,
    /// How many times a conversation's provider starts a turn of its own
    /// after its interruption, each as the windows save.
    late_turns: usize,
    /// The conversation whose turn started that way, until it is stopped.
    late_turn: Option<TerminalId>,
    /// A conversation left, once interrupted, with background tasks
    /// nothing the update sends stops, as the windows save.
    background_after_interrupt: Option<TerminalId>,
    window_close_refused: bool,
    windows_drained: bool,
    close_attempts: usize,
    fail_close_at: Option<usize>,
    lose_first_close_reply: bool,
    change_on_first_close: bool,
    retain_attempts: usize,
    fail_retain_at: Option<usize>,
    fail_stopped: bool,
    fail_archive: bool,
    change_after_capture: bool,
    add_chat_after_capture: bool,
    block_chat_during_stop: Option<(TerminalId, Arc<AtomicBool>)>,
    cancel_on_capture: Option<PathBuf>,
    cancel_after_close: Option<PathBuf>,
    queue_census: Option<super::super::resume_census::Capture>,
    captured_chats: Vec<crate::chat::Session>,
    captured_queue_work: Vec<super::super::in_flight::InFlight>,
    final_queue_empty: bool,
    interrupt_polls: usize,
    never_confirm_interrupts: bool,
    paired_input_during_interrupt: Option<TerminalId>,
    confirmed_interruptions: Vec<TerminalId>,
    /// What remains pending waits for background agents nothing stops.
    background_wait: bool,
    /// What the census, read before any interruption, refuses.
    preflight_refusal: Option<&'static str>,
    interrupt_pending: Vec<TerminalId>,
    replace_kept_chat: Option<(TerminalId, Arc<AtomicBool>)>,
    replace_kept_chat_on_capture: bool,
    retire_kept_terminal: Option<Arc<AtomicBool>>,
    retire_listed_chat_in_inventory: Option<(TerminalId, Arc<AtomicBool>)>,
    change_after_interrupt: bool,
    title_after_interrupt: Option<(TerminalId, String)>,
    /// A conversation given a title as the windows save.
    title_before_window_close: Option<(TerminalId, String)>,
    cancel_on_interrupt: Option<PathBuf>,
}

impl FakeSource {
    fn event(&self, event: &str) {
        self.events.lock().unwrap().push(event.into());
    }
    fn ledger(&self) -> crate::upgrade::floor::Ledger {
        crate::upgrade::floor::Ledger {
            records: self.records.lock().unwrap().clone(),
        }
    }
    fn assert_running_panes_are_unmarked(&self) {
        let ledger = self.ledger();
        for chat in &self.inventory.chats {
            assert!(!ledger.blocks_chat(chat), "running chat was marked stopped");
            assert!(
                ledger.resume_source(chat).is_none(),
                "later ordinary update would skip a running chat"
            );
        }
        for terminal in &self.inventory.terminals {
            assert!(
                !ledger.blocks_terminal(terminal.session.id),
                "running terminal was marked stopped"
            );
        }
    }
}

impl FloorSource for FakeSource {
    fn preparation_mode(&self) -> PreparationMode {
        self.preparation_mode
    }
    fn observe(&mut self) -> Result<impact::Preview, UpdateError> {
        let observed = self.observations.fetch_add(1, Ordering::Release) + 1;
        if let Some((id, block)) = &self.block_chat_during_stop
            && block.load(Ordering::Acquire)
            && let Some(item) = self
                .preview
                .daemon
                .as_mut()
                .unwrap()
                .sessions
                .iter_mut()
                .find(|item| item.id == *id)
        {
            item.disposition = impact::Disposition::Blocked;
        }
        if self
            .retire_kept_terminal
            .as_ref()
            .is_some_and(|retire| retire.load(Ordering::Acquire))
        {
            self.retire_kept_terminal = None;
            let terminal = self.inventory.terminals.remove(0);
            self.preview
                .daemon
                .as_mut()
                .unwrap()
                .sessions
                .retain(|item| item.id != terminal.session.id);
        }
        if self
            .replace_kept_chat
            .as_ref()
            .is_some_and(|(_, replace)| replace.load(Ordering::Acquire))
        {
            let (id, _) = self.replace_kept_chat.take().unwrap();
            let chat = self
                .preview
                .daemon
                .as_mut()
                .unwrap()
                .sessions
                .iter_mut()
                .find(|item| item.id == id)
                .unwrap();
            chat.identity = "replacement-kept-chat".into();
            chat.disposition = impact::Disposition::Interrupted;
        }
        let settling = self
            .preview
            .daemon
            .as_ref()
            .unwrap()
            .sessions
            .iter()
            .any(impact::SessionImpact::settles_terminal_input);
        if settling && self.turn_while_terminal_settles {
            for item in &mut self.preview.daemon.as_mut().unwrap().sessions {
                if item.kind == impact::SessionKind::NativeChat {
                    item.disposition = impact::Disposition::Blocked;
                    item.reason = "A turn started after the update was confirmed.".into();
                }
            }
        }
        for item in &mut self.preview.daemon.as_mut().unwrap().sessions {
            if !item.settles_terminal_input() {
                continue;
            }
            if let Some(state) = self.cancel_while_terminal_settles.take() {
                let job: UpdateJob = serde_json::from_slice(&fs::read(state.join("status.json"))?)?;
                assert!(confirmation::cancel_at(&state, &job.id)?);
            }
            if self
                .terminal_input_read_after
                .is_some_and(|after| observed >= after)
            {
                if item.paired_input_pending {
                    item.paired_input_pending = false;
                } else {
                    item.disposition =
                        match (item.kind, self.turn_after_terminal_input == Some(item.id)) {
                            (impact::SessionKind::Terminal, _) => impact::Disposition::Continues,
                            (impact::SessionKind::NativeChat, false) => {
                                impact::Disposition::Resumes
                            }
                            (impact::SessionKind::NativeChat, true) => {
                                self.turn_after_terminal_input = None;
                                self.late_turn = Some(item.id);
                                impact::Disposition::WaitsForIdle
                            }
                        };
                    item.reason = "".into();
                }
                self.events
                    .lock()
                    .unwrap()
                    .push("terminal input read".into());
            }
        }
        if self.settled.load(Ordering::Acquire) {
            for item in &mut self.preview.daemon.as_mut().unwrap().sessions {
                if item.disposition == impact::Disposition::WaitsForIdle {
                    item.disposition = impact::Disposition::Resumes;
                }
            }
        }
        Ok(self.preview.clone())
    }
    fn observe_policy(&mut self, policy: impact::Policy) -> Result<impact::Preview, UpdateError> {
        let daemon = self.preview.daemon.as_mut().unwrap();
        daemon.policy = policy;
        for session in &mut daemon.sessions {
            if Some(session.id) == self.late_turn {
                session.disposition = match policy {
                    impact::Policy::Interrupt => impact::Disposition::Interrupted,
                    impact::Policy::WhenIdle => impact::Disposition::WaitsForIdle,
                };
            }
        }
        if policy == impact::Policy::Interrupt && needs_service_stop(daemon) {
            for session in &mut daemon.sessions {
                if session.disposition == impact::Disposition::WaitsForIdle {
                    session.disposition = impact::Disposition::Interrupted;
                    session.interrupted_subagents = vec!["reviewed-background-task".into()];
                }
            }
        }
        self.observe()
    }
    fn inventory(&mut self, _: &impact::DaemonImpact, _: bool) -> Result<Inventory, UpdateError> {
        if self.fail_inventory {
            return Err(invalid("this source has no pane inventory API"));
        }
        if self
            .retire_listed_chat_in_inventory
            .as_ref()
            .is_some_and(|(_, retire)| retire.load(Ordering::Acquire))
        {
            let (id, _) = self.retire_listed_chat_in_inventory.take().unwrap();
            self.inventory.chats.retain(|chat| chat.id != id);
            self.preview
                .daemon
                .as_mut()
                .unwrap()
                .sessions
                .retain(|item| item.id != id);
            // A prediction from these straddled reads also sees a transient
            // owner. Only the following, coherent read can select the scope.
            self.predict_service_once = true;
        }
        Ok(self.inventory.clone())
    }
    fn preflight_floor(
        &mut self,
        _: &Path,
        _: &UpdateJob,
        _: &impact::DaemonImpact,
    ) -> Result<(), UpdateError> {
        self.event("census preflight");
        self.preflight_refusal
            .map_or(Ok(()), |refusal| Err(invalid(refusal)))
    }
    fn capture_before_floor(
        &mut self,
        state: &Path,
        job: &UpdateJob,
        daemon: &impact::DaemonImpact,
    ) -> Result<(), UpdateError> {
        self.event("capture original census");
        self.captured_chats.clone_from(&self.inventory.chats);
        let Some(census) = &mut self.queue_census else {
            return Ok(());
        };
        *census = super::super::resume_census::Capture::new();
        self.captured_queue_work.clear();
        for chat in &self.inventory.chats {
            if self
                .block_chat_during_stop
                .as_ref()
                .is_some_and(|(id, _)| *id == chat.id)
                && !daemon.sessions.iter().any(|item| {
                    item.id == chat.id && item.disposition == impact::Disposition::Blocked
                })
            {
                continue;
            }
            let (work, snapshot) = queued_fixture(chat);
            census.observe(&work, &snapshot);
            self.captured_queue_work.push(work);
        }
        census.save(state, &job.id)
    }
    fn captured_chats(&self) -> &[crate::chat::Session] {
        &self.captured_chats
    }
    fn begin_preparation(
        &mut self,
        _: &Path,
        _: &UpdateJob,
        _: &impact::DaemonImpact,
    ) -> Result<(), UpdateError> {
        if self.existing_checkpoint {
            // The real source refuses an earlier checkpoint in recovery::capture_before_floor
            // and again in Preparation::begin; this fake models the begin refusal.
            return Err(invalid(
                "A checkpoint already exists; it was kept without preparing the source",
            ));
        }
        if self
            .terminal_input_read_after
            .is_some_and(|after| self.observations.load(Ordering::Acquire) < after)
            || self.cancel_while_terminal_settles.is_some()
            || self.turn_while_terminal_settles
        {
            self.event("terminal given input");
            for item in &mut self.preview.daemon.as_mut().unwrap().sessions {
                if item.kind == impact::SessionKind::Terminal {
                    item.disposition = impact::Disposition::WaitsForIdle;
                    item.reason = impact::SessionCause::TerminalInputSettling;
                }
            }
        }
        if self.work_arrives_during_preparation {
            let item = &mut self.preview.daemon.as_mut().unwrap().sessions[0];
            item.disposition = impact::Disposition::WaitsForIdle;
            item.reason = impact::SessionCause::PendingDelivery;
        }
        if let Some(id) = self.paired_input_during_window_save.take() {
            let item = self
                .preview
                .daemon
                .as_mut()
                .unwrap()
                .sessions
                .iter_mut()
                .find(|item| item.id == id)
                .unwrap();
            item.disposition = impact::Disposition::WaitsForIdle;
            item.reason = impact::SessionCause::TerminalInputSettling;
        }
        Ok(())
    }
    fn observe_before_window_close(
        &mut self,
        daemon: &impact::DaemonImpact,
    ) -> Result<Option<impact::Preview>, UpdateError> {
        if let Some((id, title)) = self.title_before_window_close.take() {
            for item in &mut self.preview.daemon.as_mut().unwrap().sessions {
                if item.id == id {
                    item.title.clone_from(&title);
                }
            }
        }
        if self.late_turns > 0 && self.late_turn.is_none() {
            self.late_turns -= 1;
            self.late_turn = self
                .preview
                .daemon
                .as_ref()
                .unwrap()
                .sessions
                .iter()
                .find(|item| item.kind == impact::SessionKind::NativeChat)
                .map(|item| item.id);
            self.event("turn started after interrupting");
            if let Some(id) = self.background_after_interrupt {
                for item in &mut self.preview.daemon.as_mut().unwrap().sessions {
                    if item.id == id {
                        item.disposition = impact::Disposition::WaitsForIdle;
                        item.reason = impact::SessionCause::BackgroundUnstoppable;
                    }
                }
            }
        }
        if self.windows_drained || self.window_close_refused {
            return self.observe_policy(daemon.policy).map(Some);
        }
        Ok(None)
    }
    fn close_saved_windows(&mut self) -> Result<bool, UpdateError> {
        if self.window_close_refused {
            self.event("window close refused");
            return Err(invalid("A saved window kept its lease"));
        }
        Ok(self.windows_drained)
    }
    fn prepare(&mut self, daemon: &impact::DaemonImpact) -> Result<(), source::PrepareError> {
        assert_eq!(daemon.policy, impact::Policy::WhenIdle);
        if self.lose_prepare_ack {
            self.event("PrepareConfirmedUpgrade sent; acknowledgement lost");
            return Err(source::PrepareError::Unconfirmed(invalid(
                "connection closed",
            )));
        }
        if self.prepare_busy {
            self.event("PrepareConfirmedUpgrade busy");
            return Err(source::PrepareError::Busy(invalid(
                "The source daemon stayed busy; nothing was stopped",
            )));
        }
        if self.prepare_refusals > 0 {
            self.prepare_refusals -= 1;
            self.event("PrepareConfirmedUpgrade refused");
            Err(source::PrepareError::Refused(invalid(
                "No exact resumable conversation",
            )))
        } else {
            self.event("PrepareConfirmedUpgrade accepted");
            Ok(())
        }
    }
    fn begin_interrupts(
        &mut self,
        daemon: &impact::DaemonImpact,
        _: Instant,
    ) -> Result<(), UpdateError> {
        self.event("Interrupt acknowledged; provider still working");
        self.interrupt_pending = daemon
            .sessions
            .iter()
            .filter(|item| item.disposition == impact::Disposition::Interrupted)
            .map(|item| item.id)
            .collect();
        if let Some(state) = &self.cancel_on_interrupt {
            let job: UpdateJob = serde_json::from_slice(&fs::read(state.join("status.json"))?)?;
            assert!(confirmation::cancel_at(state, &job.id)?);
        }
        Ok(())
    }
    fn waiting_for_background(&self, pending: &[TerminalId]) -> Vec<TerminalId> {
        if self.background_wait {
            pending.to_vec()
        } else {
            Vec::new()
        }
    }
    fn pending_interrupts(&mut self) -> Result<Vec<TerminalId>, UpdateError> {
        if self.never_confirm_interrupts || self.interrupt_polls > 0 {
            self.interrupt_polls = self.interrupt_polls.saturating_sub(1);
            self.event("provider still working");
            return Ok(self.interrupt_pending.clone());
        }
        self.event("provider interruption confirmed; run inactive");
        for item in &mut self.preview.daemon.as_mut().unwrap().sessions {
            if let Some((id, title)) = &self.title_after_interrupt
                && item.id == *id
            {
                item.title.clone_from(title);
            }
            if self.interrupt_pending.contains(&item.id) {
                if self.paired_input_during_interrupt == Some(item.id) {
                    self.paired_input_during_interrupt = None;
                    item.disposition = impact::Disposition::WaitsForIdle;
                    item.reason = impact::SessionCause::TerminalInputSettling;
                } else {
                    item.disposition = impact::Disposition::Resumes;
                    self.confirmed_interruptions.push(item.id);
                }
                item.interrupted_subagents.clear();
                if self.change_after_interrupt {
                    item.identity.push_str(" replacement owner");
                }
            } else if self.paired_input_during_interrupt == Some(item.id) {
                self.paired_input_during_interrupt = None;
                item.paired_input_pending = true;
            }
        }
        if self
            .late_turn
            .is_some_and(|id| self.interrupt_pending.contains(&id))
        {
            self.late_turn = None;
        }
        self.interrupt_pending.clear();
        Ok(Vec::new())
    }
    fn interrupt_impact(&self) -> Result<impact::DaemonImpact, UpdateError> {
        let mut daemon = self.preview.daemon.clone().unwrap();
        daemon.policy = impact::Policy::WhenIdle;
        Ok(daemon)
    }
    fn close_chat(
        &mut self,
        _: &impact::DaemonImpact,
        chat: crate::chat::Session,
    ) -> Result<crate::chat::Snapshot, ChatCloseError<UpdateError>> {
        self.close_attempts += 1;
        if self.change_on_first_close && self.close_attempts == 1 {
            self.event("ChatClose descriptor changed");
            let changed = self
                .inventory
                .chats
                .iter_mut()
                .find(|source| source.id == chat.id)
                .unwrap();
            changed.launch.session_id = Some("replacement-conversation".into());
            self.preview
                .daemon
                .as_mut()
                .unwrap()
                .sessions
                .iter_mut()
                .find(|item| item.id == chat.id)
                .unwrap()
                .identity
                .push_str(" replacement owner");
            return Err(ChatCloseError::not_sent(invalid(
                "chat attachment no longer matches the reviewed descriptor",
            )));
        }
        if self.fail_close_at == Some(self.close_attempts) {
            self.event("ChatClose refused");
            return Err(ChatCloseError {
                error: invalid("fake close refused"),
                sent: true,
            });
        }
        self.inventory.chats.retain(|current| current.id != chat.id);
        let daemon = self.preview.daemon.as_mut().unwrap();
        daemon.sessions.retain(|item| item.id != chat.id);
        daemon.capability.inventory_generation += 1;
        if self.lose_first_close_reply && self.close_attempts == 1 {
            return Err(ChatCloseError {
                error: invalid("fake close reply lost"),
                sent: true,
            });
        }
        self.event("ChatClose acknowledged");
        if let Some(state) = &self.cancel_after_close {
            let bytes = fs::read(state.join("status.json")).unwrap();
            let job: UpdateJob = serde_json::from_slice(&bytes).unwrap();
            assert!(!confirmation::cancel_at(state, &job.id).unwrap());
            self.event("cancellation refused after close");
        }
        Ok(crate::chat::Snapshot {
            session_id: chat.launch.session_id,
            exited: true,
            ..Default::default()
        })
    }
    fn retain_closed_queue(
        &mut self,
        chat: &crate::chat::Session,
        _: crate::upgrade::floor::Record,
    ) {
        let Some(mut census) = self.queue_census.take() else {
            return;
        };
        assert!(
            self.ledger().blocks_chat(chat),
            "save the stopped pane before sampling its queue"
        );
        if chat.native_continuity.retains_provider() && !census.contains(chat.id) {
            self.queue_census = Some(census);
            return;
        }
        self.event("attest the closed queue");
        let exit = crate::chat::ExitedQueue {
            account_scope: Some([1; 32]),
            confirmed_session: chat.launch.session_id.clone(),
            messages: if self.final_queue_empty {
                Vec::new()
            } else {
                queued_fixture(chat).1.queued_messages
            },
        };
        assert!(census.confirm_exit(chat, &exit));
        self.queue_census = Some(census);
    }
    fn final_queue_census(&self) -> Option<&super::super::resume_census::Capture> {
        if self.queue_census.is_some() {
            self.event("flush the final queue census");
        }
        self.queue_census.as_ref()
    }
    fn capture_record(
        &mut self,
        daemon: &impact::DaemonImpact,
        chats: Vec<crate::chat::Session>,
        terminals: Vec<TerminalId>,
        service: bool,
    ) -> Result<Record, UpdateError> {
        self.event("capture record");
        let mut record = Record::new(daemon.capability.proof.clone(), chats, terminals);
        record.service_stopped = service;
        record.protocol = 156;
        record.snapshots = record
            .chats
            .iter()
            .map(|chat| crate::upgrade::floor::StoppedSnapshot {
                source: chat.clone(),
                snapshot: crate::chat::Snapshot::default(),
                limitation: None,
            })
            .collect();
        Ok(record)
    }
    fn predict_service(&mut self, _: &impact::Preview, _: &Inventory) -> Result<bool, UpdateError> {
        Ok(self.predicted_service || std::mem::take(&mut self.predict_service_once))
    }
    fn preflight(
        &mut self,
        daemon: &impact::DaemonImpact,
    ) -> Result<ShutdownCapability, UpdateError> {
        self.event("ShutdownV1 Preflight");
        let mut capability = daemon.capability.clone();
        if self.transient_task_at_shutdown_preflight
            && self
                .events
                .lock()
                .unwrap()
                .iter()
                .any(|event| event == "capture record")
        {
            self.transient_task_at_shutdown_preflight = false;
            capability.background_subagents += 1;
            capability.background_identity = "transient-unreviewed-subagent".into();
            self.event("shutdown preflight saw a transient subagent");
        }
        Ok(capability)
    }
    fn shutdown(
        &mut self,
        daemon: &impact::DaemonImpact,
        capability: ShutdownCapability,
    ) -> Result<ShutdownOutcome, UpdateError> {
        assert_eq!(daemon.capability.proof, capability.proof);
        assert_eq!(
            daemon.capability.background_identity, capability.background_identity,
            "the shutdown request must bind the reviewed background tasks"
        );
        if self.shutdown_busy {
            // What `source::Client::confirm_shutdown` says once the source
            // refused the stop as busy past its patience.
            self.event("ShutdownV1 Confirm busy");
            return Err(UpdateError::SourceBusy {
                serving: Box::new(capability.proof),
                message: source::STILL_BUSY_TO_STOP.into(),
            });
        }
        self.event("ShutdownV1 Confirm");
        if std::mem::take(&mut self.transient_task_at_shutdown_confirm) {
            self.event("shutdown refused a transient subagent");
            return Ok(ShutdownOutcome::InventoryChanged { current_count: 1 });
        }
        let outcome = self
            .outcomes
            .pop_front()
            .unwrap_or(ShutdownOutcome::Accepted {
                live_terminals_before: 1,
                termination_requested: true,
            });
        if matches!(outcome, ShutdownOutcome::InventoryChanged { .. }) {
            self.inventory.terminals[0]
                .session
                .launch
                .arguments
                .push("new foreground owner".into());
            self.preview
                .daemon
                .as_mut()
                .unwrap()
                .capability
                .inventory_generation += 1;
        } else if matches!(outcome, ShutdownOutcome::Accepted { .. }) {
            self.inventory.chats.clear();
            self.inventory.terminals.clear();
        }
        Ok(outcome)
    }
    fn retain(&mut self, _: &impact::DaemonImpact, record: Record) -> Result<(), UpdateError> {
        self.retain_attempts += 1;
        if self.fail_retain_at == Some(self.retain_attempts) {
            self.event("retain failed");
            return Err(invalid("fake retention failed"));
        }
        self.event("retain acknowledged");
        self.records.lock().unwrap().push(record);
        Ok(())
    }
    fn capture(&mut self, _: &StopList) -> Result<(), UpdateError> {
        if self.replace_kept_chat_on_capture {
            self.replace_kept_chat_on_capture = false;
            if let Some((_, replace)) = &self.replace_kept_chat {
                replace.store(true, Ordering::Release);
            }
        }
        if let Some(state) = &self.cancel_on_capture {
            let job: UpdateJob = serde_json::from_slice(&fs::read(state.join("status.json"))?)?;
            assert!(confirmation::cancel_at(state, &job.id)?);
            self.event("cancelled during capture");
        }
        if std::mem::take(&mut self.add_chat_after_capture) {
            add_chat(self, impact::Disposition::Blocked, true);
            self.inventory.chats.last_mut().unwrap().native_continuity =
                crate::chat::NativeContinuity::RetainedClaudeActor { protocol: 2 };
        }
        if self.change_after_capture {
            self.change_after_capture = false;
            self.inventory.terminals[0]
                .session
                .launch
                .arguments
                .push("changed command".into());
            self.preview.daemon.as_mut().unwrap().sessions[0]
                .identity
                .push_str(" changed owner");
        }
        Ok(())
    }
    fn archive(&mut self) -> Result<(), UpdateError> {
        self.event("archive checkpoint");
        if self.fail_archive {
            Err(invalid("fake archive failed"))
        } else {
            Ok(())
        }
    }
    fn stopped(&mut self, _: &Path, _: &mut UpdateJob, service: bool) -> Result<(), UpdateError> {
        self.event(if service {
            "handoff without checkpoint"
        } else {
            "handoff with checkpoint"
        });
        if self.fail_stopped {
            Err(invalid("fake wait failed"))
        } else {
            Ok(())
        }
    }
}

fn fixture() -> FakeSource {
    let proof = HostSessionProof {
        host_session_id: HostSessionId::new("host"),
        boot_id: BootId::new("boot"),
        host_incarnation: HostIncarnation::new("source"),
    };
    let mut terminal = TerminalDescriptor::relaunchable(
        TerminalId::new(),
        LaunchRecipe {
            program: "bash".into(),
            arguments: Vec::new(),
            working_directory: "/work".into(),
            environment: Default::default(),
            unset_environment: Default::default(),
        },
        None,
    );
    terminal.session.continuity = TerminalContinuity::Live {
        host_session_id: proof.host_session_id.clone(),
        boot_id: proof.boot_id.clone(),
        host_incarnation: proof.host_incarnation.clone(),
    };
    let daemon = impact::DaemonImpact {
        capability: ShutdownCapability {
            proof,
            token: "capability".into(),
            inventory_generation: 1,
            live_terminals: 1,
            background_subagents: 0,
            background_identity: String::new(),
            expires_at_unix_ms: i64::MAX,
        },
        policy: impact::Policy::WhenIdle,
        sessions: vec![impact::SessionImpact {
            id: terminal.session.id,
            kind: impact::SessionKind::Terminal,
            title: "build".into(),
            identity: "exact terminal owner".into(),
            disposition: impact::Disposition::Continues,
            reason: "".into(),
            paired_input_pending: false,
            input_only_consent: None,
            interrupted_subagents: Vec::new(),
        }],
        blockers: Vec::new(),
    };
    FakeSource {
        preparation_mode: PreparationMode::AllowsReviewedStops,
        preview: impact::Preview {
            editors: Vec::new(),
            candidate: impact::Candidate {
                version: "new".into(),
                protocol: 160,
                digest: "verified".into(),
            },
            replaces_daemon: true,
            daemon: Some(daemon),
            from_version: "old".into(),
            windows: 1,
            stopped: Vec::new(),
            stopped_windows: Vec::new(),
            labels: Default::default(),
        },
        inventory: Inventory {
            terminals: vec![terminal],
            ..Inventory::default()
        },
        events: Arc::new(Mutex::new(Vec::new())),
        observations: Arc::new(AtomicUsize::new(0)),
        settled: Arc::new(AtomicBool::new(false)),
        records: Arc::new(Mutex::new(Vec::new())),
        outcomes: VecDeque::new(),
        prepare_refusals: 1,
        prepare_busy: false,
        shutdown_busy: false,
        transient_task_at_shutdown_preflight: false,
        transient_task_at_shutdown_confirm: false,
        lose_prepare_ack: false,
        predicted_service: false,
        predict_service_once: false,
        fail_inventory: false,
        existing_checkpoint: false,
        work_arrives_during_preparation: false,
        terminal_input_read_after: None,
        turn_after_terminal_input: None,
        paired_input_during_window_save: None,
        cancel_while_terminal_settles: None,
        turn_while_terminal_settles: false,
        late_turns: 0,
        late_turn: None,
        background_after_interrupt: None,
        window_close_refused: false,
        windows_drained: false,
        close_attempts: 0,
        fail_close_at: None,
        lose_first_close_reply: false,
        change_on_first_close: false,
        retain_attempts: 0,
        fail_retain_at: None,
        fail_stopped: false,
        fail_archive: false,
        change_after_capture: false,
        add_chat_after_capture: false,
        block_chat_during_stop: None,
        cancel_on_capture: None,
        cancel_after_close: None,
        queue_census: None,
        captured_chats: Vec::new(),
        captured_queue_work: Vec::new(),
        final_queue_empty: false,
        interrupt_polls: 0,
        background_wait: false,
        preflight_refusal: None,
        never_confirm_interrupts: false,
        paired_input_during_interrupt: None,
        confirmed_interruptions: Vec::new(),
        interrupt_pending: Vec::new(),
        replace_kept_chat: None,
        replace_kept_chat_on_capture: false,
        retire_kept_terminal: None,
        retire_listed_chat_in_inventory: None,
        change_after_interrupt: false,
        title_after_interrupt: None,
        title_before_window_close: None,
        cancel_on_interrupt: None,
    }
}

#[test]
fn acknowledged_only_leaves_the_source_running_if_preparation_is_unavailable() {
    for blocked in [false, true] {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path();
        let mut source = fixture();
        source.preparation_mode = PreparationMode::AcknowledgedOnly;
        source.windows_drained = false;
        if blocked {
            source.preview.daemon.as_mut().unwrap().sessions[0].disposition =
                impact::Disposition::Blocked;
        }
        let preview = source.preview.clone();
        let mut job = job(path);
        let error = quiesce_source(path, &mut job, &preview, true, &mut source)
            .unwrap_err()
            .to_string();
        let events = source.events.lock().unwrap();
        assert_eq!(
            events.as_slice(),
            if blocked {
                vec![]
            } else {
                vec!["capture original census", "PrepareConfirmedUpgrade refused"]
            },
            "{error}"
        );
        assert!(
            job.confirmation
                .as_ref()
                .and_then(|item| item.stop.as_ref())
                .is_none()
        );
    }
}

fn add_chat(
    source: &mut FakeSource,
    disposition: impact::Disposition,
    recorded: bool,
) -> TerminalId {
    let id = TerminalId::new();
    let chat = crate::chat::Session {
        id,
        launch: crate::chat::Launch {
            provider: crate::agent::Provider::Claude,
            recipe: source.inventory.terminals[0].session.launch.clone(),
            session_id: recorded.then(|| format!("recorded-{id}")),
            draft_model: None,
        },
        proof: Some(
            source
                .preview
                .daemon
                .as_ref()
                .unwrap()
                .capability
                .proof
                .clone(),
        ),
        terminal: None,
        owned_codex_listener: None,
        native_continuity: Default::default(),
    };
    source.inventory.chats.push(chat);
    source
        .preview
        .daemon
        .as_mut()
        .unwrap()
        .sessions
        .push(impact::SessionImpact {
            id,
            kind: impact::SessionKind::NativeChat,
            title: format!("chat-{id}"),
            identity: id.to_string(),
            disposition,
            reason: "cannot checkpoint".into(),
            paired_input_pending: false,
            input_only_consent: None,
            interrupted_subagents: Vec::new(),
        });
    id
}

fn job(directory: &Path) -> UpdateJob {
    let job = UpdateJob {
        id: uuid::Uuid::new_v4().to_string(),
        version: "new".into(),
        phase: UpdatePhase::Verifying,
        message: String::new(),
        log_path: directory.join("worker.log"),
        confirmation: None,
        refusal: None,
        in_flight: Vec::new(),
        recorded_by: None,
    };
    let file = private_create(&directory.join(format!("{}.request", job.id))).unwrap();
    serde_json::to_writer(
        file,
        &UpdateRequest::InstalledFromTerminal {
            root: "/fake".into(),
            window_owner_bin: None,
        },
    )
    .unwrap();
    confirmation::initialize(directory, &job.id).unwrap();
    write_job(directory, &job).unwrap();
    job
}

fn interrupt_fixture() -> (FakeSource, TerminalId) {
    let mut source = fixture();
    let daemon = source.preview.daemon.as_mut().unwrap();
    daemon.policy = impact::Policy::Interrupt;
    daemon.blockers.clear();
    for item in &mut daemon.sessions {
        item.disposition = impact::Disposition::Continues;
    }
    source.prepare_refusals = 0;
    let id = add_chat(&mut source, impact::Disposition::Interrupted, true);
    source
        .preview
        .labels
        .names
        .insert(id, "Offline tool rows · alpha".into());
    (source, id)
}

#[test]
fn interrupted_unblocked_source_waits_for_provider_and_inactive_run_before_prepare() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path();
    let (mut source, _) = interrupt_fixture();
    source.interrupt_polls = 2;
    let preview = source.preview.clone();
    assert!(!preview.daemon.as_ref().unwrap().blocked());
    quiesce_source(path, &mut job(path), &preview, true, &mut source).unwrap();
    let events = source.events.lock().unwrap();
    let confirmed = events
        .iter()
        .position(|event| event == "provider interruption confirmed; run inactive")
        .unwrap();
    let prepared = events
        .iter()
        .position(|event| event == "PrepareConfirmedUpgrade accepted")
        .unwrap();
    assert!(confirmed < prepared, "{events:?}");
    assert_eq!(
        events
            .iter()
            .filter(|event| *event == "provider still working")
            .count(),
        2
    );
    assert!(
        !events.iter().any(|event| event.contains("ChatClose")
            || event.contains("shutdown")
            || event.contains("archive")),
        "{events:?}"
    );
}

#[test]
fn lost_prepare_ack_does_not_reach_stop_review_or_automatic_recovery() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path();
    let (mut source, _) = interrupt_fixture();
    source.lose_prepare_ack = true;
    let preview = source.preview.clone();
    let mut current_job = job(path);
    let error = quiesce_source(path, &mut current_job, &preview, true, &mut source)
        .unwrap_err()
        .to_string();
    assert!(error.contains("preparation was not confirmed"), "{error}");
    assert!(
        error.contains("automatic recovery was not authorized"),
        "{error}"
    );
    assert!(current_job.confirmation.is_none());
    let events = source.events.lock().unwrap();
    assert!(
        events
            .iter()
            .any(|event| event.contains("acknowledgement lost"))
    );
    assert!(
        !events.iter().any(|event| event.contains("ChatClose")
            || event.contains("shutdown")
            || event.contains("handoff")
            || event.contains("archive")),
        "{events:?}"
    );
    drop(events);
    source.assert_running_panes_are_unmarked();
}

#[test]
fn settled_interruption_preserves_known_blocked_panes_for_their_stop_review() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path();
    let (mut source, interrupted) = interrupt_fixture();
    let blocked = add_chat(&mut source, impact::Disposition::Blocked, true);
    let before = source.preview.clone();
    let settled = settle_interrupts(
        path,
        &mut job(path),
        before.clone(),
        true,
        &mut source,
        Duration::from_secs(1),
    )
    .unwrap();
    let daemon = settled.daemon.as_ref().unwrap();
    assert_eq!(daemon.policy, impact::Policy::WhenIdle);
    assert!(daemon.sessions.iter().any(|item| {
        item.id == interrupted && item.disposition == impact::Disposition::Resumes
    }));
    assert!(
        daemon
            .sessions
            .iter()
            .any(|item| { item.id == blocked && item.disposition == impact::Disposition::Blocked })
    );
    assert!(daemon.blocked());
    assert_no_destructive_actions(&source);
    source.assert_running_panes_are_unmarked();
}

#[test]
fn recovered_paused_conversations_name_the_manual_resume_action() {
    let (mut source, chat) = interrupt_fixture();
    let unrecorded = add_chat(&mut source, impact::Disposition::Resumes, false);
    let mut survivors = Survivors::default();
    survivors.record_prepared(&source.preview, source.preview.daemon.as_ref().unwrap());
    let terminal = TerminalId::new();
    survivors
        .labels
        .insert(chat, "Offline tool rows · alpha".into());
    survivors
        .labels
        .insert(terminal, "Build shell · alpha".into());
    survivors
        .labels
        .insert(unrecorded, "Unrecorded chat · alpha".into());
    let before_verification = survivors.prepared_report();
    assert!(survivors.paused_report().is_empty());
    survivors.record_verified_pauses(
        &recovery::Outcome::Usable {
            serving: source
                .preview
                .daemon
                .as_ref()
                .unwrap()
                .capability
                .proof
                .clone(),
            terminals: 0,
            chats: 0,
            paused_chats: vec![chat, unrecorded],
            paused_terminals: vec![terminal],
        },
        |id| *id == chat,
    );
    let report = survivors.paused_report();
    assert!(
        report.contains("Offline tool rows · alpha: open its tab to continue"),
        "{report}"
    );
    assert!(
        report.contains("Build shell · alpha: reopen a terminal to continue"),
        "{report}"
    );
    assert!(!report.contains("resumes after the update"), "{report}");
    assert!(
        report.contains("Unrecorded chat · alpha: start a new chat to continue"),
        "{report}"
    );
    assert!(
        !report.contains("Unrecorded chat · alpha: choose Resume"),
        "{report}"
    );
    assert_eq!(survivors.prepared_report(), before_verification);

    let list = stop_list(&source.preview, &source.inventory, true).unwrap();
    let stopped = list.items.into_iter().find(|item| item.id == chat).unwrap();
    survivors.ended.insert((stopped.kind, stopped.id), stopped);
    assert!(
        !survivors
            .paused_report()
            .contains("Offline tool rows · alpha")
    );
}

#[test]
#[cfg_attr(
    not(target_os = "linux"),
    ignore = "self-update is Linux-only: it relies on memfd seals and /proc"
)]
fn zombie_source_metadata_does_not_mask_prepared_failure_or_start_another_daemon() {
    use std::os::unix::fs::PermissionsExt;

    const CHILD: &str = "CAGENTS_TEST_UPDATE_ZOMBIE_CLEANUP";
    const TEST: &str = "update::floor::tests::zombie_source_metadata_does_not_mask_prepared_failure_or_start_another_daemon";
    let Some(root) = std::env::var_os(CHILD) else {
        let root = tempfile::tempdir().unwrap();
        let runtime = root.path().join("runtime");
        fs::create_dir(&runtime).unwrap();
        fs::set_permissions(&runtime, fs::Permissions::from_mode(0o700)).unwrap();
        let output = Command::new(std::env::current_exe().unwrap())
            .args(["--exact", TEST, "--nocapture", "--test-threads=1"])
            .env(CHILD, root.path())
            .env("HOME", root.path())
            .env("XDG_RUNTIME_DIR", &runtime)
            .env("XDG_DATA_HOME", root.path().join("data"))
            .env("XDG_CONFIG_HOME", root.path().join("config"))
            .output()
            .unwrap();
        assert!(output.status.success(), "{output:?}");
        return;
    };
    let root = PathBuf::from(root);
    let paths = crate::daemon::RuntimePaths::discover().unwrap();
    fs::create_dir_all(&paths.directory).unwrap();
    fs::set_permissions(&paths.directory, fs::Permissions::from_mode(0o700)).unwrap();
    let mut daemon = fixture().preview.daemon.unwrap();
    daemon.sessions.clear();
    daemon.capability.live_terminals = 0;
    daemon.capability.proof.boot_id = crate::daemon::read_boot_id().unwrap();
    let child = Command::new("/usr/bin/python3")
        .arg("-c")
        .arg(
            r#"import fcntl,json,os,socket,sys
lock=os.open(sys.argv[1],os.O_RDWR|os.O_CREAT,0o600)
fcntl.flock(lock,fcntl.LOCK_EX)
os.write(lock,json.dumps({'pid':os.getpid(),'proof':json.loads(sys.argv[3])}).encode())
listener=socket.socket(socket.AF_UNIX,socket.SOCK_STREAM)
listener.bind(sys.argv[2]);listener.listen()
"#,
        )
        .arg(&paths.lock)
        .arg(&paths.socket)
        .arg(serde_json::to_string(&daemon.capability.proof).unwrap())
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .process_group(0)
        .spawn()
        .unwrap();
    let mut source = StreamingChild::new(child).unwrap();
    let deadline = Instant::now() + Duration::from_secs(5);
    while source.observed_exit_status().unwrap().is_none() {
        assert!(Instant::now() < deadline, "private source did not exit");
        thread::sleep(Duration::from_millis(10));
    }
    assert!(source.observed_exit_status().unwrap().unwrap().success());
    // WNOWAIT pins this real exited child as a zombie through the handoff.
    let stat = fs::read_to_string(format!("/proc/{}/stat", source.child.id())).unwrap();
    assert_eq!(
        stat.rsplit_once(')').unwrap().1.split_whitespace().next(),
        Some("Z")
    );
    let mut handoff =
        Some(crate::daemon::lease_handoff::LeaseHandoff::wait(&paths, source.child.id()).unwrap());
    assert!(
        crate::daemon::running_executable_at(&paths).is_err(),
        "a stale source PID cannot authenticate the worker's held handoff"
    );
    let store = crate::upgrade::handoff::Store::discover().unwrap();
    let checkpoint = serde_json::to_vec(&serde_json::json!({
        "version": 5, "proof": daemon.capability.proof, "phase": "Prepared",
        "terminals": [], "carried": [], "chats": []
    }))
    .unwrap();
    let mut file = private_create(&store.path).unwrap();
    file.write_all(&checkpoint).unwrap();
    file.sync_all().unwrap();
    let original_proof = daemon.capability.proof.clone();
    let mut survivors = Survivors {
        source_prepared: true,
        prepared_source: Some(PreparationEvidence {
            daemon,
            census: crate::upgrade::recovery::Census::default(),
        }),
        ..Default::default()
    };
    let state = root.join("update");
    fs::create_dir(&state).unwrap();
    let mut job = job(&state);
    let guard = crate::instance::UiUpdateGuard::acquire().unwrap();
    let installation = Installation {
        prefix: root.join("install"),
        root: root.join("install/versions/old"),
        version: "old".into(),
    };
    let marker = root.join("unexpected-daemon-start");
    let bin = installation.prefix.join("current/bin");
    fs::create_dir_all(&bin).unwrap();
    let cli = bin.join("cagents");
    fs::write(
        &cli,
        format!("#!/bin/sh\ntouch '{}'\nexit 1\n", marker.display()),
    )
    .unwrap();
    fs::set_permissions(&cli, fs::Permissions::from_mode(0o700)).unwrap();
    let original = "the original accepted preparation could not produce a recovery receipt";
    let census: recovery::Census = serde_json::from_value(serde_json::json!({
        "version": 1, "transaction": job.id, "source": original_proof,
        "terminals": [], "chats": [], "checkpoint_before": null,
    }))
    .unwrap();
    census
        .save(&recovery::census_path(&state, &job.id))
        .unwrap();
    let recovery = recovery::Context {
        shutdown_requested: true,
        census: Some(census),
    };
    let error = finish_handoff(
        &installation,
        &state,
        &mut job,
        &mut Err(invalid(original)),
        &mut handoff,
        &recovery,
        &mut survivors,
        &guard,
    )
    .unwrap_err();
    assert!(
        matches!(error, UpdateError::TargetRecoveryRequired(_)),
        "{error}"
    );
    let error = error.to_string();
    assert!(error.contains("Prepared checkpoint"), "{error}");
    assert!(
        error.contains("--no-start daemon recover-update --checkpoint"),
        "{error}"
    );
    assert!(!error.contains("PID does not own"), "{error}");
    let saved: UpdateJob =
        serde_json::from_slice(&fs::read(state.join("status.json")).unwrap()).unwrap();
    assert_eq!(saved.phase, UpdatePhase::Failed);
    // The original failure leads; the recovery instruction follows it.
    assert_eq!(saved.message, format!("{original} {error}"));
    assert!(
        !marker.exists(),
        "Prepared must never reach ordinary daemon start"
    );
    assert_eq!(fs::read(&store.path).unwrap(), checkpoint);
    assert!(handoff.is_none());
    let next = crate::daemon::lease_handoff::LeaseHandoff::try_acquire(&paths).unwrap();
    assert!(
        next.is_some(),
        "the explicit target recovery must be able to acquire daemon custody"
    );
    drop(next);
    source.finish(false).unwrap();
}

#[test]
fn unconfirmed_interrupt_times_out_before_prepare_and_keeps_panes_running() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path();
    let (mut source, id) = interrupt_fixture();
    source.never_confirm_interrupts = true;
    let preview = source.preview.clone();
    let mut current_job = job(path);
    let error = settle_interrupts(
        path,
        &mut current_job,
        preview,
        true,
        &mut source,
        Duration::from_millis(20),
    )
    .unwrap_err()
    .to_string();
    assert!(
        error.contains("Offline tool rows · alpha did not stop in time; nothing was changed"),
        "{error}"
    );
    let events = source.events.lock().unwrap();
    assert!(
        !events.iter().any(|event| event.contains("Prepare")
            || event.contains("ChatClose")
            || event.contains("shutdown")
            || event.contains("archive")),
        "{events:?}"
    );
    assert!(source.inventory.chats.iter().any(|chat| chat.id == id));
    source.assert_running_panes_are_unmarked();
    assert!(
        confirmation::cancel_at(path, &current_job.id).unwrap(),
        "preparation did not revoke cancellation"
    );
}

/// Once the windows are saved, the update does not wait out background agents
/// it cannot stop: it gives up after the interrupt bound, names the
/// conversation and says how to go on, rather than calling them stuck.
#[test]
fn unstoppable_background_agents_are_named_when_the_interrupt_bound_passes() {
    for background_wait in [true, false] {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path();
        let (mut source, _) = interrupt_fixture();
        source.never_confirm_interrupts = true;
        source.background_wait = background_wait;
        let preview = source.preview.clone();
        let mut current_job = job(path);
        let started = Instant::now();
        let error = settle_interrupts(
            path,
            &mut current_job,
            preview,
            true,
            &mut source,
            Duration::from_millis(50),
        )
        .unwrap_err()
        .to_string();
        assert!(started.elapsed() < Duration::from_secs(5));
        assert!(
            error.contains("nothing was changed in the installation"),
            "{error}"
        );
        assert_eq!(
            error.contains("still has background tasks the update cannot stop"),
            background_wait,
            "{error}"
        );
        assert_eq!(
            error.contains("Update again once those tasks finish"),
            background_wait,
            "{error}"
        );
        assert_eq!(
            error.contains("did not stop in time"),
            !background_wait,
            "{error}"
        );
    }
}

#[test]
fn changed_owner_after_interrupt_never_prepares_or_stops_service() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path();
    let (mut source, _) = interrupt_fixture();
    source.change_after_interrupt = true;
    let preview = source.preview.clone();
    let error = quiesce_source(path, &mut job(path), &preview, true, &mut source)
        .unwrap_err()
        .to_string();
    assert!(error.contains("Chats changed"), "{error}");
    assert!(
        !source
            .events
            .lock()
            .unwrap()
            .iter()
            .any(|event| event.contains("Prepare") || event.contains("shutdown"))
    );
    source.assert_running_panes_are_unmarked();
}

/// A title names a reviewed chat, whichever chat gets one and whether or not
/// the sidebar names it already. Another owner is still refused.
#[test]
fn stopping_a_turn_can_publish_the_title_of_a_reviewed_conversation() {
    for (interrupted_title, saved_label, owner_changed) in [
        (true, true, false),
        (true, false, false),
        (false, true, false),
        (false, false, false),
        (true, true, true),
        (true, false, true),
    ] {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path();
        let (mut source, interrupted) = interrupt_fixture();
        let idle = add_chat(&mut source, impact::Disposition::Resumes, true);
        source.preview.labels.names.insert(idle, "Idle chat".into());
        let renamed = if interrupted_title { interrupted } else { idle };
        if !saved_label {
            source.preview.labels.names.remove(&renamed);
        }
        source.change_after_interrupt = owner_changed;
        let title = "Title published by the provider";
        source.title_after_interrupt = Some((renamed, title.into()));
        let preview = source.preview.clone();
        let settled = settle_interrupts(
            path,
            &mut job(path),
            preview.clone(),
            true,
            &mut source,
            Duration::from_secs(1),
        );
        if owner_changed {
            assert!(settled.unwrap_err().to_string().contains("Chats changed"));
        } else {
            let settled = settled.unwrap();
            assert_eq!(settled.labels.names, preview.labels.names);
            let renamed = settled
                .daemon
                .unwrap()
                .sessions
                .into_iter()
                .find(|item| item.id == renamed)
                .unwrap();
            assert_eq!(renamed.title, title);
            assert_eq!(renamed.disposition, impact::Disposition::Resumes);
        }
    }
}

/// A chat can also get its title only as the windows save, whether the update
/// interrupted turns or waited for them.
#[test]
fn a_title_published_while_windows_save_does_not_end_a_confirmed_update() {
    for policy in [impact::Policy::Interrupt, impact::Policy::WhenIdle] {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path();
        let (mut source, chat) = interrupt_fixture();
        source.preview.labels.names.remove(&chat);
        if policy == impact::Policy::WhenIdle {
            let daemon = source.preview.daemon.as_mut().unwrap();
            daemon.policy = policy;
            for item in &mut daemon.sessions {
                if item.id == chat {
                    item.disposition = impact::Disposition::Resumes;
                }
            }
        }
        source.windows_drained = true;
        source.title_before_window_close = Some((chat, "Title published by the provider".into()));
        let preview = source.preview.clone();
        quiesce_source(path, &mut job(path), &preview, true, &mut source).unwrap();
        let events = source.events.lock().unwrap().clone();
        assert!(
            events
                .iter()
                .any(|event| event == "PrepareConfirmedUpgrade accepted"),
            "{events:?}"
        );
    }
}

#[test]
fn interrupt_settlement_remains_cancellable_before_prepare() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path();
    let (mut source, _) = interrupt_fixture();
    source.never_confirm_interrupts = true;
    source.cancel_on_interrupt = Some(path.into());
    let preview = source.preview.clone();
    let error = quiesce_source(path, &mut job(path), &preview, true, &mut source).unwrap_err();
    assert!(matches!(error, UpdateError::Cancelled));
    assert!(
        !source
            .events
            .lock()
            .unwrap()
            .iter()
            .any(|event| event.contains("Prepare") || event.contains("shutdown"))
    );
    source.assert_running_panes_are_unmarked();
}

/// What the census would refuse is refused before the update interrupts
/// anything, and a census that would pass is checked before the first
/// interruption, never after.
#[test]
fn a_census_refusal_comes_before_any_interruption() {
    for refusal in [Some("Close 2 chats before updating"), None] {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path();
        let (mut source, _) = interrupt_fixture();
        source.preflight_refusal = refusal;
        let preview = source.preview.clone();
        let result = quiesce_source(path, &mut job(path), &preview, true, &mut source);
        let events = source.events.lock().unwrap().clone();
        let preflight = events.iter().position(|event| event == "census preflight");
        let interrupt = events
            .iter()
            .position(|event| event.starts_with("Interrupt acknowledged"));
        match refusal {
            Some(refusal) => {
                let error = result.unwrap_err().to_string();
                assert!(error.contains(refusal), "{error}");
                assert!(preflight.is_some() && interrupt.is_none(), "{events:?}");
                source.assert_running_panes_are_unmarked();
            }
            None => assert!(
                preflight.is_some_and(|preflight| interrupt.is_some_and(|i| preflight < i)),
                "{events:?}"
            ),
        }
    }
}

/// A blocked source, under the Interrupt policy, with one conversation the
/// update ends and one whose turn it interrupts. With `service`, a source
/// blocker makes the update stop the whole service instead.
fn blocked_interrupt_fixture(service: bool) -> (FakeSource, TerminalId, TerminalId) {
    let (mut source, interrupted) = interrupt_fixture();
    let blocked = add_chat(&mut source, impact::Disposition::Blocked, true);
    if service {
        source
            .preview
            .daemon
            .as_mut()
            .unwrap()
            .blockers
            .push(impact::UNRESOLVED_CHECKPOINT.into());
    }
    (source, interrupted, blocked)
}

fn interrupted_anything(events: &Mutex<Vec<String>>) -> bool {
    events
        .lock()
        .unwrap()
        .iter()
        .any(|event| event.starts_with("Interrupt acknowledged"))
}

/// Confirming a blocked review only asks to see what stops. Until the person
/// confirms that list, the update interrupts no turn, so cancelling it, or
/// a window that cannot confirm it, leaves every turn running.
#[test]
fn a_blocked_update_interrupts_no_turn_before_its_stop_list_is_confirmed() {
    for service in [false, true] {
        let directory = tempfile::tempdir().unwrap();
        let (source, _, _) = blocked_interrupt_fixture(service);
        let events = source.events.clone();
        let worker = spawn_source(source, directory.path(), true);
        let published = await_stop(directory.path());
        assert!(
            !interrupted_anything(&events),
            "{:?}",
            events.lock().unwrap()
        );
        assert!(confirmation::cancel_at(directory.path(), &published.id).unwrap());
        let (result, source) = finish(worker);
        assert!(matches!(result, Err(UpdateError::Cancelled)), "{result:?}");
        assert!(
            !interrupted_anything(&events),
            "{:?}",
            events.lock().unwrap()
        );
        assert_no_destructive_actions(&source);

        let directory = tempfile::tempdir().unwrap();
        let (source, _, _) = blocked_interrupt_fixture(service);
        let events = source.events.clone();
        let (result, source) = finish(spawn_source(source, directory.path(), false));
        let error = result.unwrap_err().to_string();
        assert!(error.contains("system terminal outside cagents"), "{error}");
        assert!(
            !interrupted_anything(&events),
            "{:?}",
            events.lock().unwrap()
        );
        assert_no_destructive_actions(&source);
    }
}

/// Once the stop list is confirmed, a blocked update that keeps the service
/// interrupts the reviewed turns before it ends anything, then checkpoints
/// what is left. A service stop ends those turns itself, so it interrupts none.
#[test]
fn a_confirmed_stop_list_interrupts_only_the_turns_the_service_keeps() {
    for service in [false, true] {
        let directory = tempfile::tempdir().unwrap();
        let (source, interrupted, blocked) = blocked_interrupt_fixture(service);
        let events = source.events.clone();
        let worker = spawn_source(source, directory.path(), true);
        let published = await_stop(directory.path());
        let list = published
            .confirmation
            .as_ref()
            .unwrap()
            .stop
            .as_ref()
            .unwrap();
        let listed: Vec<_> = list.items.iter().map(|item| item.id).collect();
        assert!(listed.contains(&blocked), "{listed:?}");
        // What the person confirms names the turn it interrupts, whether it
        // ends that conversation or interrupts its turn and keeps it.
        let rendered = list.render();
        if service {
            assert!(listed.contains(&interrupted), "{rendered}");
            assert!(
                !rendered.contains("interrupts the current turn"),
                "{rendered}"
            );
        } else {
            assert!(!listed.contains(&interrupted), "{rendered}");
            assert!(
                rendered.contains(
                    "Updating also interrupts the current turn in these chats, which stay open:\n  Offline tool rows · alpha\n"
                ),
                "{rendered}"
            );
        }
        confirm_stop(directory.path(), &published);
        let (result, _) = finish(worker);
        result.unwrap();
        let events = events.lock().unwrap();
        let position = |name: &str| events.iter().position(|event| event.starts_with(name));
        if service {
            assert!(position("Interrupt acknowledged").is_none(), "{events:?}");
            assert!(position("ShutdownV1 Confirm").is_some(), "{events:?}");
            continue;
        }
        let interrupt = position("Interrupt acknowledged").expect("the reviewed turn stops");
        let settled = position("provider interruption confirmed").unwrap();
        let census = position("capture original census").unwrap();
        let close = position("ChatClose acknowledged").unwrap();
        let prepared = position("PrepareConfirmedUpgrade accepted").unwrap();
        assert!(
            interrupt < settled && settled < census && census < close && close < prepared,
            "{events:?}"
        );
        assert!(position("ShutdownV1 Confirm").is_none(), "{events:?}");
    }
}

#[test]
fn a_changed_kept_conversation_renews_review_before_any_stop() {
    for (idle, during_capture) in [(false, false), (true, false), (false, true)] {
        changed_kept_conversation_requires_review(idle, during_capture);
    }
}

fn changed_kept_conversation_requires_review(idle: bool, during_capture: bool) {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path();
    let (mut source, interrupted, blocked) = blocked_interrupt_fixture(false);
    if idle {
        let item = source
            .preview
            .daemon
            .as_mut()
            .unwrap()
            .sessions
            .iter_mut()
            .find(|item| item.id == interrupted)
            .unwrap();
        item.disposition = impact::Disposition::Resumes;
    }
    let replace = Arc::new(AtomicBool::new(false));
    source.replace_kept_chat = Some((interrupted, replace.clone()));
    if during_capture {
        source.replace_kept_chat_on_capture = true;
        source.queue_census = Some(super::super::resume_census::Capture::new());
    }
    let blocked = source
        .inventory
        .chats
        .iter()
        .find(|chat| chat.id == blocked)
        .unwrap()
        .clone();
    let events = source.events.clone();
    let worker = spawn_source(source, path, true);
    let old_stop = await_stop(path);
    let old_nonce = &old_stop.confirmation.as_ref().unwrap().nonce;

    if !during_capture {
        replace.store(true, Ordering::Release);
    }
    confirm_stop(path, &old_stop);
    let renewed = await_prompt(path, |confirmation| {
        assert!(
            !worker.is_finished(),
            "the changed conversation ended the update"
        );
        confirmation.stop.is_none()
            && confirmation.nonce != *old_nonce
            && confirmation
                .preview
                .daemon
                .as_ref()
                .unwrap()
                .sessions
                .iter()
                .any(|item| item.id == interrupted && item.identity == "replacement-kept-chat")
    });
    let assert_waiting = || {
        if !during_capture {
            assert!(!interrupted_anything(&events));
        }
        let events = events.lock().unwrap();
        assert!(
            !events.iter().any(|event| {
                event == "ChatClose acknowledged"
                    || event == "PrepareConfirmedUpgrade accepted"
                    || event == "ShutdownV1 Confirm"
            }),
            "{events:?}"
        );
    };
    assert_waiting();
    submit(path, &renewed, UpdateChoice::Confirm);
    let new_stop = await_prompt(path, |confirmation| {
        confirmation.stop.is_some() && confirmation.nonce != *old_nonce
    });
    assert_waiting();
    confirm_stop(path, &new_stop);
    let (result, _) = finish(worker);
    result.unwrap();
    assert!(interrupted_anything(&events));
    if during_capture {
        let mut job = new_stop;
        job.phase = super::super::UpdatePhase::Complete;
        job.in_flight.push(Outcome {
            work: queued_fixture(&blocked).0,
            label: String::new(),
            fate: Fate::Ended,
            resume: Default::default(),
            resume_point: None,
            resume_unverified: false,
        });
        super::super::resume_census::enrich(path, &mut job);
        assert!(
            job.in_flight[0]
                .resume
                .matches_exited_source(&blocked.launch, [1; 32])
        );
    }
}

#[test]
fn a_kept_terminal_that_exits_during_typed_review_asks_for_the_stop_again() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path();
    let (mut source, _, _) = blocked_interrupt_fixture(false);
    let terminal = source.inventory.terminals[0].session.id;
    let retire = Arc::new(AtomicBool::new(false));
    source.retire_kept_terminal = Some(retire.clone());
    let worker = spawn_source(source, path, true);
    let old_stop = await_stop(path);
    retire.store(true, Ordering::Release);
    confirm_stop(path, &old_stop);
    let renewed = await_prompt(path, |confirmation| {
        confirmation.stop.is_some()
            && confirmation.nonce != old_stop.confirmation.as_ref().unwrap().nonce
            && confirmation
                .preview
                .daemon
                .as_ref()
                .unwrap()
                .sessions
                .iter()
                .all(|item| item.id != terminal)
    });
    submit(path, &renewed, UpdateChoice::Cancel);
    let (result, source) = finish(worker);
    assert!(result.is_err());
    assert!(!interrupted_anything(&source.events));
    assert_no_destructive_actions(&source);
}

/// A source with a chat whose turn an update interrupts and one or two it
/// would end, waiting at its stop list, and the chat of that list that closes
/// by itself once the flag is set.
fn chat_exits_during_stop_review(
    path: &Path,
    remaining: bool,
) -> (
    thread::JoinHandle<(Result<(), UpdateError>, FakeSource)>,
    UpdateJob,
    Arc<AtomicBool>,
    TerminalId,
    Option<TerminalId>,
) {
    let (mut source, _, removed) = blocked_interrupt_fixture(false);
    let remaining = remaining.then(|| add_chat(&mut source, impact::Disposition::Blocked, true));
    let retire = Arc::new(AtomicBool::new(false));
    source.retire_listed_chat_in_inventory = Some((removed, retire.clone()));
    let worker = spawn_source(source, path, true);
    let old_stop = await_stop(path);
    (worker, old_stop, retire, removed, remaining)
}

#[test]
fn a_listed_chat_exiting_between_inventory_reads_refreshes_the_stop_list() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path();
    let (worker, old_stop, retire, removed, remaining) = chat_exits_during_stop_review(path, true);
    retire.store(true, Ordering::Release);
    confirm_stop(path, &old_stop);
    let renewed = await_status(path, |job, confirmation| {
        job.phase == UpdatePhase::AwaitingConfirmation
            && confirmation.nonce != old_stop.confirmation.as_ref().unwrap().nonce
    });
    let confirmation = renewed.confirmation.unwrap();
    let listed = confirmation.stop.unwrap().items;
    assert_eq!(
        listed.iter().map(|item| item.id).collect::<Vec<_>>(),
        [remaining.unwrap()]
    );
    assert!(
        confirmation
            .preview
            .daemon
            .unwrap()
            .sessions
            .iter()
            .all(|item| item.id != removed)
    );
    confirmation::decide_at(path, &renewed.id, &confirmation.nonce, UpdateChoice::Cancel).unwrap();
    let (result, source) = finish(worker);
    assert!(
        matches!(&result, Err(UpdateError::Refused(refusal)) if !refusal.expired),
        "{result:?}"
    );
    assert!(!interrupted_anything(&source.events));
    assert_no_destructive_actions(&source);
}

/// Confirming the review only asked to see what stops. When the one chat
/// listed closes by itself, whether or not its list was answered, the other
/// chats' turns run on until the person confirms the update without it.
#[test]
fn the_only_listed_chat_exiting_goes_back_to_the_ordinary_review() {
    for answered in [false, true] {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path();
        let (worker, old_stop, retire, removed, _) = chat_exits_during_stop_review(path, false);
        retire.store(true, Ordering::Release);
        if answered {
            confirm_stop(path, &old_stop);
        }
        let renewed = await_status(path, |job, confirmation| {
            // A waiting status for the old scope can come first.
            job.phase == UpdatePhase::AwaitingConfirmation
                && confirmation.stop.is_none()
                && confirmation
                    .preview
                    .daemon
                    .as_ref()
                    .is_some_and(|daemon| daemon.sessions.iter().all(|item| item.id != removed))
        });
        let confirmation = renewed.confirmation.unwrap();
        confirmation::decide_at(path, &renewed.id, &confirmation.nonce, UpdateChoice::Cancel)
            .unwrap();
        let (result, source) = finish(worker);
        assert!(matches!(result, Err(UpdateError::Cancelled)), "{result:?}");
        assert!(!interrupted_anything(&source.events));
        assert_no_destructive_actions(&source);
    }
}

/// A conversation the update interrupted once whose provider starts a turn
/// again is interrupted anew. Until that turn stops too, the report says the
/// interruption is unconfirmed, and the subagents it stops count with the
/// first turn's.
#[test]
fn a_second_interruption_is_reported_until_it_stops_with_its_subagents() {
    let (source, first) = interrupt_fixture();
    let daemon = source.preview.daemon.clone().unwrap();
    let label = source
        .preview
        .labels
        .names
        .get(&first)
        .cloned()
        .unwrap_or_else(|| {
            daemon
                .sessions
                .iter()
                .find(|item| item.id == first)
                .unwrap()
                .title
                .clone()
        });
    let key = (impact::SessionKind::NativeChat, first);
    let mut survivors = Survivors::default();
    survivors.record_interrupt_requests(&source.preview, &daemon);
    survivors.record_settled_interruptions(&source.preview, &daemon, &[]);
    assert!(survivors.unconfirmed_interrupts.is_empty());
    let first_tasks = survivors.interrupted[&key].background_tasks.clone();

    let mut again = daemon.clone();
    for item in &mut again.sessions {
        if item.id == first {
            item.interrupted_subagents = vec!["started-after-the-first-interruption".into()];
        }
    }
    // Asked again, it is unconfirmed even before the update polls it.
    survivors.record_interrupt_requests(&source.preview, &again);
    assert!(survivors.unconfirmed_interrupts.contains_key(&key));
    survivors.record_settled_interruptions(&source.preview, &again, &[first]);
    let report = survivors.prepared_report();
    assert!(
        report.contains(&format!("Interruption was not confirmed:\n  {label}")),
        "{report}"
    );

    survivors.record_settled_interruptions(&source.preview, &again, &[]);
    assert!(survivors.unconfirmed_interrupts.is_empty());
    let tasks = &survivors.interrupted[&key].background_tasks;
    assert!(tasks.contains("started-after-the-first-interruption"));
    assert!(tasks.is_superset(&first_tasks));
    assert!(
        !survivors
            .prepared_report()
            .contains("Interruption was not confirmed"),
        "{}",
        survivors.prepared_report()
    );
}

#[test]
fn a_conversation_that_settled_without_a_stop_leaves_no_interruption_report() {
    let (source, chat) = interrupt_fixture();
    let reviewed = source.preview.daemon.as_ref().unwrap();
    let key = (impact::SessionKind::NativeChat, chat);
    let mut survivors = Survivors::default();
    survivors.record_interrupt_requests(&source.preview, reviewed);
    assert!(survivors.unconfirmed_interrupts.contains_key(&key));

    let mut observed = reviewed.clone();
    let item = observed
        .sessions
        .iter_mut()
        .find(|item| item.id == chat)
        .unwrap();
    item.disposition = impact::Disposition::Resumes;
    survivors.record_interrupt_requests(&source.preview, &observed);
    survivors.record_settled_interruptions(&source.preview, &observed, &[]);
    assert!(survivors.prepared_report().is_empty());
    survivors.record_prepared(&source.preview, &observed);
    assert!(survivors.prepared_report().is_empty());
}

#[test]
fn partial_interruption_effects_are_reported_without_claiming_daemon_preparation() {
    let (mut source, first) = interrupt_fixture();
    let second = add_chat(&mut source, impact::Disposition::Interrupted, true);
    source
        .preview
        .labels
        .names
        .insert(second, "Still working · alpha".into());
    let daemon = source.preview.daemon.as_ref().unwrap();
    let mut survivors = Survivors::default();
    survivors.record_interrupt_requests(&source.preview, daemon);
    survivors.record_settled_interruptions(&source.preview, daemon, &[second]);
    survivors.late_turns.insert(first);
    let report = survivors.prepared_report();
    assert!(
        report.contains("Current turns interrupted:\n  Offline tool rows · alpha\n"),
        "{report}"
    );
    assert!(
        report.contains("also stopped a turn that started during review"),
        "{report}"
    );
    assert!(
        report.contains("Interruption was not confirmed:\n  Still working · alpha"),
        "{report}"
    );
    assert!(!survivors.needs_daemon_recovery());
    assert!(!survivors.source_prepared);
    assert!(
        report.contains("These chats are still open; send one a message to continue it."),
        "the service they run in still serves them: {report}"
    );
    // Nor once the service was asked to end and never said it refused.
    survivors.service_asked_to_end = true;
    let report = survivors.prepared_report();
    assert!(!report.contains("still open"), "{report}");
    survivors.service_asked_to_end = false;
    survivors.record_prepared(&source.preview, daemon);
    let report = survivors.prepared_report();
    assert!(!report.contains("still open"), "{report}");
}

/// Only a source's definite refusal of the stop leaves the service that ran
/// the interrupted turns serving them; the report says they are still open
/// only then.
#[test]
fn only_a_definite_shutdown_refusal_leaves_the_service_running() {
    for (outcome, running) in [
        (
            ShutdownOutcome::Accepted {
                live_terminals_before: 1,
                termination_requested: true,
            },
            false,
        ),
        (ShutdownOutcome::EmptyRequired { current_count: 1 }, true),
        (ShutdownOutcome::InventoryChanged { current_count: 1 }, true),
        (ShutdownOutcome::Expired, true),
        (ShutdownOutcome::DaemonRestarted, false),
        (ShutdownOutcome::InvalidCapability, true),
        (ShutdownOutcome::AlreadyShuttingDown, false),
        (
            ShutdownOutcome::ConfirmationRequired { current_count: 1 },
            true,
        ),
    ] {
        assert_eq!(leaves_service_running(&outcome), running, "{outcome:?}");
    }
}

fn await_prompt(directory: &Path, predicate: impl Fn(&UpdateConfirmation) -> bool) -> UpdateJob {
    await_status(directory, |_, confirmation| predicate(confirmation))
}

fn await_status(
    directory: &Path,
    predicate: impl Fn(&UpdateJob, &UpdateConfirmation) -> bool,
) -> UpdateJob {
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        if let Ok(bytes) = fs::read(directory.join("status.json"))
            && let Ok(job) = serde_json::from_slice::<UpdateJob>(&bytes)
            && let Some(confirmation) = &job.confirmation
            && predicate(&job, confirmation)
        {
            return job;
        }
        assert!(
            Instant::now() < deadline,
            "worker did not publish the expected confirmation"
        );
        thread::sleep(Duration::from_millis(10));
    }
}
fn await_stop(directory: &Path) -> UpdateJob {
    await_prompt(directory, |confirmation| confirmation.stop.is_some())
}
fn submit(directory: &Path, job: &UpdateJob, choice: UpdateChoice) -> PathBuf {
    let nonce = &job.confirmation.as_ref().unwrap().nonce;
    let temporary = directory.join(uuid::Uuid::new_v4().to_string());
    let file = private_create(&temporary).unwrap();
    serde_json::to_writer(
        &file,
        &serde_json::json!({"job":job.id,"nonce":nonce,"choice":choice}),
    )
    .unwrap();
    file.sync_all().unwrap();
    let path = directory.join(format!("{}.{}.decision", job.id, nonce));
    fs::hard_link(&temporary, &path).unwrap();
    fs::remove_file(temporary).unwrap();
    path
}
fn confirm_stop(directory: &Path, job: &UpdateJob) {
    let digest = job
        .confirmation
        .as_ref()
        .unwrap()
        .stop
        .as_ref()
        .unwrap()
        .digest();
    submit(
        directory,
        job,
        UpdateChoice::StopListed {
            items_digest: digest,
        },
    );
}
fn spawn_source(
    mut source: FakeSource,
    directory: &Path,
    terminal: bool,
) -> thread::JoinHandle<(Result<(), UpdateError>, FakeSource)> {
    let path = directory.to_owned();
    thread::spawn(move || {
        let preview = source.preview.clone();
        let result = quiesce_source(&path, &mut job(&path), &preview, terminal, &mut source);
        (result, source)
    })
}
fn finish(
    worker: thread::JoinHandle<(Result<(), UpdateError>, FakeSource)>,
) -> (Result<(), UpdateError>, FakeSource) {
    let deadline = Instant::now() + Duration::from_secs(10);
    while !worker.is_finished() {
        assert!(
            Instant::now() < deadline,
            "worker unexpectedly needed another prompt or stalled"
        );
        thread::sleep(Duration::from_millis(10));
    }
    worker.join().unwrap()
}
fn assert_no_destructive_actions(source: &FakeSource) {
    assert_eq!(source.close_attempts, 0);
    assert_eq!(source.retain_attempts, 0);
    assert!(source.records.lock().unwrap().is_empty());
    let events = source.events.lock().unwrap();
    assert!(
        !events
            .iter()
            .any(|event| event == "ShutdownV1 Confirm" || event == "archive checkpoint")
    );
    source.assert_running_panes_are_unmarked();
}
fn proc_fixture(root: &Path, pid: i32, parent: i32, start: u64, cgroup: &str, environment: &[u8]) {
    let directory = root.join(pid.to_string());
    fs::create_dir_all(&directory).unwrap();
    let mut fields = vec!["0".to_owned(); 20];
    fields[0] = "S".into();
    fields[1] = parent.to_string();
    fields[19] = start.to_string();
    fs::write(
        directory.join("stat"),
        format!("{pid} (fixture) {}\n", fields.join(" ")),
    )
    .unwrap();
    fs::write(directory.join("cgroup"), format!("0::{cgroup}\n")).unwrap();
    fs::write(directory.join("environ"), environment).unwrap();
    fs::write(directory.join("cmdline"), format!("work-{pid}\0")).unwrap();
}

#[test]
fn survivor_report_finds_late_reparented_scope_and_origin_members_without_shared_scope_guesses() {
    let directory = tempfile::tempdir().unwrap();
    let root = directory.path();
    let id = TerminalId::new();
    let origin = TerminalId::new();
    let scope = format!(
        "/user.slice/user-1000.slice/user@1000.service/app.slice/cagents-session-{}.scope",
        uuid::Uuid::new_v4()
    );
    let shared = "/user.slice/user-1000.slice/user@1000.service/app.slice";
    proc_fixture(root, 101, 1, 10, &format!("{scope}/provider"), b"");
    proc_fixture(root, 102, 1, 20, shared, b"");
    let list = StopList {
        background_tasks: 0,
        background_identity: String::new(),
        from_version: "old".into(),
        items: vec![super::super::floor_display::StopItem {
            id,
            kind: impact::SessionKind::Terminal,
            label: "build".into(),
            identity: "reviewed".into(),
            running: "terminal session".into(),
            recovery: "Restart".into(),
        }],
        interrupted_turns: Vec::new(),
    };
    let mut survivors = Survivors::default();
    survivors.remember_origin(id, origin);
    survivors.remember_list(&list);
    survivors
        .capture_at(
            root,
            crate::daemon::current_uid(),
            BTreeMap::from([(
                101,
                (
                    Process {
                        pid: 101,
                        start: 10,
                    },
                    id,
                    "build".into(),
                ),
            )]),
        )
        .unwrap();
    assert_eq!(survivors.processes.len(), 1);
    assert_eq!(survivors.scopes.keys().collect::<Vec<_>>(), [&scope]);
    fs::remove_dir_all(root.join("101")).unwrap();
    // Both jobs appear only after the last ancestry census, and their
    // original provider/holder has already exited and been reparented.
    proc_fixture(
        root,
        201,
        1,
        31,
        &format!("{scope}/command-new/nested"),
        b"",
    );
    proc_fixture(
        root,
        202,
        1,
        32,
        shared,
        format!("CAGENTS_RECOVERY_ORIGIN={origin}\0").as_bytes(),
    );
    proc_fixture(root, 203, 1, 33, shared, b"");
    proc_fixture(
        root,
        204,
        1,
        34,
        &format!("{shared}/cagents-session-{}.scope", uuid::Uuid::new_v4()),
        b"",
    );
    proc_fixture(
        root,
        205,
        1,
        35,
        shared,
        format!("CAGENTS_RECOVERY_ORIGIN={origin}-different\0").as_bytes(),
    );
    proc_fixture(
        root,
        206,
        1,
        36,
        shared,
        format!("CAGENTS_TERMINAL_ID={id}\0").as_bytes(),
    );
    // A reused numeric PID in an unrelated shared scope is not the root
    // whose epoch was captured before shutdown.
    proc_fixture(root, 101, 1, 99, shared, b"");
    let live = survivors
        .live_at(root, crate::daemon::current_uid())
        .unwrap();
    assert_eq!(
        live.iter()
            .map(|survivor| survivor.process.pid)
            .collect::<Vec<_>>(),
        [201, 202, 206]
    );
    assert!(
        live.iter()
            .all(|survivor| survivor.id == id && survivor.description.contains("build"))
    );
    assert!(
        survivors
            .live_at(root, crate::daemon::current_uid().saturating_add(1))
            .unwrap()
            .is_empty()
    );
    assert_eq!(session_scope(&format!("0::{shared}\n")), None);
}

#[test]
fn a_restarted_terminal_with_an_old_origin_is_not_reported_as_unattached() {
    let directory = tempfile::tempdir().unwrap();
    let root = directory.path();
    let old = TerminalId::new();
    let origin = TerminalId::new();
    let restarted = TerminalId::new();
    let shared = "/user.slice/app.slice";
    proc_fixture(
        root,
        201,
        1,
        20,
        shared,
        format!("CAGENTS_TERMINAL_ID={old}\0CAGENTS_RECOVERY_ORIGIN={origin}\0").as_bytes(),
    );
    proc_fixture(
        root,
        202,
        1,
        30,
        shared,
        format!("CAGENTS_TERMINAL_ID={restarted}\0CAGENTS_RECOVERY_ORIGIN={origin}\0").as_bytes(),
    );
    let mut survivors = Survivors::default();
    survivors.markers.insert(
        format!("CAGENTS_RECOVERY_ORIGIN={origin}").into_bytes(),
        (old, "old build".into()),
    );
    let live = survivors
        .live_at(root, crate::daemon::current_uid())
        .unwrap();
    assert_eq!(live.len(), 2);
    assert!(live.iter().all(|survivor| survivor.id == old));
    let attached = BTreeSet::from([restarted, origin]);
    let unattached = Survivors::unattached_at(root, live.clone(), &attached);
    assert_eq!(
        unattached
            .iter()
            .map(|survivor| survivor.process.pid)
            .collect::<Vec<_>>(),
        [201]
    );
    // Re-read the current terminal marker when the destination inventory
    // is checked, rather than relying on the earlier origin association.
    fs::write(
        root.join("201/environ"),
        format!("CAGENTS_TERMINAL_ID={restarted}\0CAGENTS_RECOVERY_ORIGIN={origin}\0"),
    )
    .unwrap();
    assert!(Survivors::unattached_at(root, live.clone(), &attached).is_empty());
    // Reusing a PID cannot turn a captured epoch into a new survivor.
    proc_fixture(root, 201, 1, 99, shared, b"");
    assert!(Survivors::unattached_at(root, live, &attached).is_empty());
}

#[test]
fn daemon_ancestry_does_not_claim_its_inherited_session_scope() {
    let directory = tempfile::tempdir().unwrap();
    let root = directory.path();
    let ambient = format!(
        "/user.slice/app.slice/cagents-session-{}.scope",
        uuid::Uuid::new_v4()
    );
    let dedicated = format!(
        "/user.slice/app.slice/cagents-session-{}.scope",
        uuid::Uuid::new_v4()
    );
    proc_fixture(root, 101, 1, 10, &ambient, b"");
    proc_fixture(root, 102, 101, 20, &ambient, b"");
    proc_fixture(root, 103, 101, 30, &format!("{dedicated}/provider"), b"");
    let mut survivors = Survivors::default();
    survivors.exclude_ambient(root, 101);
    survivors
        .capture_at(
            root,
            crate::daemon::current_uid(),
            BTreeMap::from([(
                101,
                (
                    Process {
                        pid: 101,
                        start: 10,
                    },
                    TerminalId::from_uuid(uuid::Uuid::nil()),
                    "background service".into(),
                ),
            )]),
        )
        .unwrap();
    assert!(!survivors.scopes.contains_key(&ambient));
    assert!(survivors.scopes.contains_key(&dedicated));
    for pid in [101, 102, 103] {
        fs::remove_dir_all(root.join(pid.to_string())).unwrap();
    }
    proc_fixture(root, 201, 1, 40, &ambient, b"");
    proc_fixture(root, 202, 1, 50, &format!("{dedicated}/command-late"), b"");
    let live = survivors
        .live_at(root, crate::daemon::current_uid())
        .unwrap();
    assert_eq!(
        live.iter()
            .map(|survivor| survivor.process.pid)
            .collect::<Vec<_>>(),
        [202]
    );
    assert!(live[0].description.contains("background service"));
}

fn pending_source() -> (FakeSource, TerminalId) {
    let mut source = fixture();
    let daemon = source.preview.daemon.as_mut().unwrap();
    daemon.sessions.clear();
    daemon
        .blockers
        .push("Wait for starting sessions to finish opening.".into());
    let pending = crate::chat::Session {
        id: TerminalId::new(),
        launch: crate::chat::Launch {
            provider: crate::agent::Provider::Claude,
            recipe: source.inventory.terminals[0].session.launch.clone(),
            session_id: None,
            draft_model: None,
        },
        proof: Some(daemon.capability.proof.clone()),
        terminal: None,
        owned_codex_listener: None,
        native_continuity: Default::default(),
    };
    let id = pending.id;
    source.inventory.chats.push(pending);
    source.inventory.chat_states.insert(id, "starting".into());
    source
        .preview
        .labels
        .names
        .insert(id, "New chat in beta, start time unavailable".into());
    (source, id)
}

#[test]
fn pending_launch_consent_hashes_exact_descriptors_without_exposing_private_recipes() {
    let (mut source, pending) = pending_source();
    source.inventory.chats[0]
        .launch
        .recipe
        .environment
        .insert("PRIVATE_TOKEN".into(), "private-value-before".into());
    let before = stop_list(&source.preview, &source.inventory, true).unwrap();
    assert!(
        stop_list(&source.preview, &source.inventory, false)
            .unwrap()
            .items
            .is_empty(),
        "floor A only covers chats Blocked by impact"
    );
    let private = serde_json::to_string(&before).unwrap();
    assert!(!private.contains("PRIVATE_TOKEN") && !private.contains("private-value-before"));
    let before_chat = before.items.iter().find(|item| item.id == pending).unwrap();
    assert_eq!(before_chat.identity.len(), 64);
    source.inventory.chats[0]
        .launch
        .recipe
        .environment
        .insert("PRIVATE_TOKEN".into(), "private-value-after".into());
    let after = stop_list(&source.preview, &source.inventory, true).unwrap();
    assert_ne!(before.digest(), after.digest());
    assert_ne!(
        before_chat.identity,
        after
            .items
            .iter()
            .find(|item| item.id == pending)
            .unwrap()
            .identity
    );
    source.inventory.terminals[0]
        .session
        .launch
        .arguments
        .push("a different pending launch".into());
    assert_ne!(
        after.digest(),
        stop_list(&source.preview, &source.inventory, true)
            .unwrap()
            .digest()
    );
}

#[test]
fn paired_chat_and_console_are_listed_as_one_pane() {
    let mut source = fixture();
    let terminal = &source.inventory.terminals[0].session;
    let chat = crate::chat::Session {
        id: terminal.id,
        launch: crate::chat::Launch {
            provider: crate::agent::Provider::Codex,
            recipe: terminal.launch.clone(),
            session_id: Some("recorded".into()),
            draft_model: None,
        },
        proof: source
            .preview
            .daemon
            .as_ref()
            .map(|daemon| daemon.capability.proof.clone()),
        terminal: Some(Box::new(terminal.clone())),
        owned_codex_listener: None,
        native_continuity: Default::default(),
    };
    source.inventory.chats.push(chat);
    source.preview.daemon.as_mut().unwrap().sessions[0].kind = impact::SessionKind::NativeChat;
    let list = stop_list(&source.preview, &source.inventory, true).unwrap();
    assert_eq!(list.items.len(), 1);
    assert_eq!(list.items[0].kind, impact::SessionKind::NativeChat);
}

#[test]
fn pending_launch_is_retained_only_after_the_service_accepts_one_confirmation() {
    let directory = tempfile::tempdir().unwrap();
    let (source, pending) = pending_source();
    let records = source.records.clone();
    let worker = spawn_source(source, directory.path(), true);
    let published = await_stop(directory.path());
    let list = published
        .confirmation
        .as_ref()
        .unwrap()
        .stop
        .as_ref()
        .unwrap();
    assert_eq!(list.items.len(), 2);
    let chat = list.items.iter().find(|item| item.id == pending).unwrap();
    assert_eq!(chat.running, "Claude chat, starting (can't be resumed)");
    assert_eq!(
        chat.recovery,
        "the transcript stays visible; start a new chat"
    );
    assert!(
        records.lock().unwrap().is_empty(),
        "capture must not record intent"
    );
    confirm_stop(directory.path(), &published);
    let (result, source) = finish(worker);
    result.unwrap();
    assert_eq!(
        source.close_attempts, 0,
        "service stop already covers every listed chat"
    );
    let ledger = source.ledger();
    assert_eq!(ledger.records.len(), 1);
    assert!(ledger.records[0].service_stopped);
    assert_eq!(ledger.records[0].chats[0].id, pending);
    assert_eq!(ledger.records[0].terminals.len(), 1);
    let events = source.events.lock().unwrap();
    let at = |name| events.iter().position(|event| event == name).unwrap();
    assert!(at("ShutdownV1 Confirm") < at("archive checkpoint"));
    assert!(at("archive checkpoint") < at("retain acknowledged"));
    assert!(at("retain acknowledged") < at("handoff without checkpoint"));
}

#[test]
fn refused_prepare_is_known_before_the_only_destructive_confirmation() {
    for approve in [false, true] {
        let directory = tempfile::tempdir().unwrap();
        let source = fixture();
        let worker = spawn_source(source, directory.path(), true);
        let published = await_stop(directory.path());
        if approve {
            confirm_stop(directory.path(), &published);
        } else {
            submit(directory.path(), &published, UpdateChoice::Cancel);
        }
        let (result, source) = finish(worker);
        assert_eq!(
            source.events.lock().unwrap()[..2],
            ["capture original census", "PrepareConfirmedUpgrade refused"]
        );
        if approve {
            result.unwrap();
            assert_eq!(source.retain_attempts, 1);
            assert!(source.ledger().records[0].service_stopped);
        } else {
            assert!(matches!(result, Err(UpdateError::Cancelled)));
            assert_no_destructive_actions(&source);
        }
    }
}

#[test]
fn a_source_that_stays_busy_ends_the_update_without_offering_to_stop_sessions() {
    let directory = tempfile::tempdir().unwrap();
    let mut source = fixture();
    source.prepare_busy = true;
    // `finish` fails if the worker publishes the stop review and waits on it.
    let worker = spawn_source(source, directory.path(), true);
    let (result, source) = finish(worker);
    let error = result.unwrap_err().to_string();
    assert!(error.contains("nothing was stopped"), "{error}");
    assert_eq!(
        *source.events.lock().unwrap(),
        ["capture original census", "PrepareConfirmedUpgrade busy"]
    );
    assert_no_destructive_actions(&source);
}

#[test]
fn an_ordinary_yes_does_not_authorize_the_stop_list() {
    let directory = tempfile::tempdir().unwrap();
    let source = fixture();
    let observations = source.observations.clone();
    let worker = spawn_source(source, directory.path(), true);
    let published = await_stop(directory.path());
    let count = observations.load(Ordering::Acquire);
    let decision = submit(directory.path(), &published, UpdateChoice::Confirm);
    let deadline = Instant::now() + Duration::from_secs(10);
    while decision.exists() || observations.load(Ordering::Acquire) <= count + 1 {
        assert!(!worker.is_finished());
        assert!(Instant::now() < deadline);
        thread::sleep(Duration::from_millis(10));
    }
    submit(directory.path(), &published, UpdateChoice::Cancel);
    let (result, source) = finish(worker);
    assert!(matches!(result, Err(UpdateError::Cancelled)));
    assert_no_destructive_actions(&source);
}

#[test]
fn window_updates_publish_the_stop_preview_and_terminal_command_then_end_unchanged() {
    let directory = tempfile::tempdir().unwrap();
    let source = fixture();
    let worker = spawn_source(source, directory.path(), false);
    let (result, source) = finish(worker);
    let error = result.unwrap_err().to_string();
    assert!(error.contains("cagents daemon upgrade"), "{error}");
    assert!(error.contains("system terminal outside cagents"), "{error}");
    assert!(error.contains("Updating stops them:"), "{error}");
    assert!(error.contains("build"), "{error}");
    assert!(!error.contains("Type \"stop\""), "{error}");
    assert_no_destructive_actions(&source);
}

#[test]
fn every_shutdown_refusal_ends_without_waiting_recording_or_archiving() {
    let refusals = [
        ShutdownOutcome::InvalidCapability,
        ShutdownOutcome::AlreadyShuttingDown,
        ShutdownOutcome::DaemonRestarted,
        ShutdownOutcome::EmptyRequired { current_count: 1 },
        ShutdownOutcome::ConfirmationRequired { current_count: 1 },
    ];
    for outcome in refusals {
        let directory = tempfile::tempdir().unwrap();
        let (mut source, _) = pending_source();
        source.outcomes.push_back(outcome.clone());
        let worker = spawn_source(source, directory.path(), true);
        let published = await_stop(directory.path());
        confirm_stop(directory.path(), &published);
        let (result, source) = finish(worker);
        let error = result.unwrap_err().to_string();
        assert!(
            error.contains("did not accept the stop"),
            "{outcome:?}: {error}"
        );
        assert!(source.records.lock().unwrap().is_empty());
        assert_eq!(source.retain_attempts, 0);
        assert_eq!(source.close_attempts, 0);
        assert!(
            !source
                .events
                .lock()
                .unwrap()
                .iter()
                .any(|event| event == "archive checkpoint" || event.starts_with("handoff"))
        );
        source.assert_running_panes_are_unmarked();
    }
}

#[test]
fn changed_or_expired_shutdown_consent_is_reasked_before_any_record_or_action() {
    for outcome in [
        ShutdownOutcome::InventoryChanged { current_count: 2 },
        ShutdownOutcome::Expired,
    ] {
        let directory = tempfile::tempdir().unwrap();
        let (mut source, _) = pending_source();
        let inventory_changed = matches!(outcome, ShutdownOutcome::InventoryChanged { .. });
        source.outcomes.push_back(outcome);
        let records = source.records.clone();
        let worker = spawn_source(source, directory.path(), true);
        let first = await_stop(directory.path());
        confirm_stop(directory.path(), &first);
        let nonce = &first.confirmation.as_ref().unwrap().nonce;
        let renewed = await_prompt(directory.path(), |confirmation| {
            confirmation.stop.is_some() && &confirmation.nonce != nonce
        });
        let before_digest = first
            .confirmation
            .as_ref()
            .unwrap()
            .stop
            .as_ref()
            .unwrap()
            .digest();
        let after_digest = renewed
            .confirmation
            .as_ref()
            .unwrap()
            .stop
            .as_ref()
            .unwrap()
            .digest();
        assert_eq!(before_digest != after_digest, inventory_changed);
        assert!(
            records.lock().unwrap().is_empty(),
            "refusal cannot record the still-running owners"
        );
        submit(directory.path(), &renewed, UpdateChoice::Cancel);
        let (result, source) = finish(worker);
        assert!(
            matches!(&result, Err(UpdateError::Refused(refusal)) if !refusal.blockers.is_empty()),
            "declining the stop list records what held the update back: {result:?}"
        );
        assert_eq!(source.close_attempts, 0);
        assert_eq!(source.retain_attempts, 0);
        assert!(
            !source
                .events
                .lock()
                .unwrap()
                .iter()
                .any(|event| event == "archive checkpoint" || event.starts_with("handoff"))
        );
        source.assert_running_panes_are_unmarked();
    }
}

#[test]
fn renewed_shutdown_confirmation_can_finish_after_an_expired_capability() {
    let directory = tempfile::tempdir().unwrap();
    let (mut source, _) = pending_source();
    source.outcomes.push_back(ShutdownOutcome::Expired);
    let worker = spawn_source(source, directory.path(), true);
    let first = await_stop(directory.path());
    confirm_stop(directory.path(), &first);
    let nonce = &first.confirmation.as_ref().unwrap().nonce;
    let renewed = await_prompt(directory.path(), |confirmation| {
        confirmation.stop.is_some() && &confirmation.nonce != nonce
    });
    confirm_stop(directory.path(), &renewed);
    let (result, source) = finish(worker);
    result.unwrap();
    assert_eq!(source.retain_attempts, 1);
    assert_eq!(
        source
            .events
            .lock()
            .unwrap()
            .iter()
            .filter(|event| event.as_str() == "ShutdownV1 Confirm")
            .count(),
        2
    );
}

#[test]
fn cancel_at_ordinary_review_wait_policy_review_or_stop_ends_nothing() {
    for prompt in ["ordinary", "wait", "policy", "stop"] {
        let directory = tempfile::tempdir().unwrap();
        let mut source = fixture();
        add_chat(&mut source, impact::Disposition::Blocked, false);
        add_chat(&mut source, impact::Disposition::WaitsForIdle, true);
        let settled = source.settled.clone();
        let path = directory.path().to_owned();
        let worker = thread::spawn(move || {
            let mut current_job = job(&path);
            let result = if prompt == "ordinary" {
                confirmation::wait(&path, &mut current_job, true, |policy| {
                    source.observe_policy(policy)
                })
                .map(|_| ())
            } else {
                let preview = source.preview.clone();
                quiesce_source(&path, &mut current_job, &preview, true, &mut source)
            };
            (result, source)
        });
        let mut published =
            await_prompt(directory.path(), |confirmation| confirmation.stop.is_none());
        if prompt == "policy" {
            let previous = published.confirmation.as_ref().unwrap().nonce.clone();
            submit(
                directory.path(),
                &published,
                UpdateChoice::Policy(impact::Policy::Interrupt),
            );
            published = await_prompt(directory.path(), |confirmation| {
                confirmation.stop.is_none() && confirmation.nonce != previous
            });
        } else if prompt == "stop" {
            settled.store(true, Ordering::Release);
            published = await_stop(directory.path());
        }
        submit(directory.path(), &published, UpdateChoice::Cancel);
        let (result, source) = finish(worker);
        assert!(
            matches!(&result, Err(UpdateError::Refused(refusal)) if !refusal.sessions.is_empty()),
            "closing a blocked {prompt} review records what held the update back: {result:?}"
        );
        assert_no_destructive_actions(&source);
    }
}

#[test]
fn floor_closes_happen_only_after_work_finishes_and_the_single_stop_confirmation() {
    let directory = tempfile::tempdir().unwrap();
    let mut source = fixture();
    source.prepare_refusals = 0;
    let blocked = add_chat(&mut source, impact::Disposition::Blocked, false);
    add_chat(&mut source, impact::Disposition::WaitsForIdle, true);
    let settled = source.settled.clone();
    let events = source.events.clone();
    let worker = spawn_source(source, directory.path(), true);
    await_prompt(directory.path(), |confirmation| confirmation.stop.is_none());
    assert!(
        events.lock().unwrap().is_empty(),
        "working agents must be awaited before the stop review"
    );
    settled.store(true, Ordering::Release);
    let published = await_stop(directory.path());
    assert_eq!(
        events.lock().unwrap().as_slice(),
        ["capture original census"]
    );
    let list = published
        .confirmation
        .as_ref()
        .unwrap()
        .stop
        .as_ref()
        .unwrap();
    assert_eq!(list.items.len(), 1);
    assert_eq!(list.items[0].id, blocked);
    confirm_stop(directory.path(), &published);
    let (result, source) = finish(worker);
    result.unwrap();
    assert_eq!(source.close_attempts, 1);
    assert_eq!(source.retain_attempts, 1);
    assert!(!source.ledger().records[0].service_stopped);
    source.assert_running_panes_are_unmarked();
    let events = events.lock().unwrap();
    let close = events
        .iter()
        .position(|event| event == "ChatClose acknowledged")
        .unwrap();
    let retain = events
        .iter()
        .position(|event| event == "retain acknowledged")
        .unwrap();
    assert!(close < retain);
    assert!(!events.iter().any(|event| event == "ShutdownV1 Confirm"));
}

fn queued_fixture(
    chat: &crate::chat::Session,
) -> (super::super::in_flight::InFlight, crate::chat::Snapshot) {
    let snapshot = crate::chat::Snapshot {
        queued_messages: vec![crate::chat::QueuedMessage::new(
            format!("queued-{}", chat.id),
            "hold this draft for review".into(),
        )],
        ..Default::default()
    };
    let work = super::super::in_flight::InFlight::observe(chat.id, chat.launch.provider, &snapshot);
    (work, snapshot)
}

#[test]
fn a_renewed_chat_stop_list_recovers_only_the_newly_listed_chats_attested_queue() {
    use super::super::in_flight::{Fate, Outcome};

    for (already_in_census, final_queue_empty) in [(false, false), (false, true), (true, false)] {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path();
        let mut source = fixture();
        source.prepare_refusals = 0;
        source.add_chat_after_capture = !already_in_census;
        source.queue_census = Some(super::super::resume_census::Capture::new());
        source.final_queue_empty = final_queue_empty;
        let original = add_chat(&mut source, impact::Disposition::Blocked, true);
        let block = Arc::new(AtomicBool::new(false));
        if already_in_census {
            let chat = add_chat(&mut source, impact::Disposition::Resumes, true);
            source.inventory.chats.last_mut().unwrap().native_continuity =
                crate::chat::NativeContinuity::RetainedClaudeActor { protocol: 2 };
            source.block_chat_during_stop = Some((chat, block.clone()));
        }
        let records = source.records.clone();
        let worker = spawn_source(source, path, true);

        let first = await_stop(path);
        let first_prompt = first.confirmation.as_ref().unwrap();
        let first_list = &first_prompt.stop.as_ref().unwrap().items;
        assert_eq!(first_list.len(), 1);
        assert_eq!(first_list[0].id, original);
        block.store(true, Ordering::Release);
        confirm_stop(path, &first);
        let renewed = await_prompt(path, |confirmation| {
            confirmation.stop.is_some() && confirmation.nonce != first_prompt.nonce
        });
        let list = renewed
            .confirmation
            .as_ref()
            .unwrap()
            .stop
            .as_ref()
            .unwrap();
        assert_eq!(list.items.len(), 2);
        let added = list
            .items
            .iter()
            .find(|item| item.id != original)
            .unwrap()
            .id;
        assert!(records.lock().unwrap().is_empty());
        confirm_stop(path, &renewed);
        let (result, source) = finish(worker);
        result.unwrap();

        let ledger = source.ledger();
        let chat = ledger
            .records
            .iter()
            .flat_map(|record| &record.chats)
            .find(|chat| chat.id == added)
            .unwrap();
        let work = source
            .captured_queue_work
            .into_iter()
            .find(|work| work.id == added)
            .expect("the renewed census must include the newly listed conversation");
        let mut completed = renewed;
        completed.phase = super::super::UpdatePhase::Complete;
        completed.in_flight = vec![Outcome {
            work,
            resume: Default::default(),
            resume_point: None,
            resume_unverified: false,
            label: String::new(),
            fate: Fate::Ended,
        }];
        super::super::resume_census::enrich(path, &mut completed);
        let resume = &completed.in_flight[0].resume;
        assert!(resume.matches_exited_source(&chat.launch, [1; 32]));
        if final_queue_empty {
            assert!(resume.queued_text.is_empty());
        } else {
            let [message] = resume.queued_text.as_slice() else {
                panic!("the newly listed conversation lost its queued text");
            };
            assert_eq!(message.id, format!("queued-{added}"));
            assert_eq!(message.text, "hold this draft for review");
        }
    }
}

#[test]
fn a_lost_first_close_reply_preserves_the_recovery_census() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path();
    let mut source = fixture();
    source.prepare_refusals = 0;
    source.lose_first_close_reply = true;
    source.queue_census = Some(super::super::resume_census::Capture::new());
    let chats = [
        add_chat(&mut source, impact::Disposition::Blocked, true),
        add_chat(&mut source, impact::Disposition::Blocked, true),
    ];
    let worker = spawn_source(source, path, true);
    let approval = await_stop(path);
    confirm_stop(path, &approval);
    let (result, source) = finish(worker);
    assert!(
        result
            .unwrap_err()
            .to_string()
            .contains("fake close reply lost")
    );
    assert_eq!(source.close_attempts, 1);
    assert_eq!(source.inventory.chats.len(), 1);
    assert!(source.ledger().records.is_empty());
    for chat in chats {
        assert!(
            source
                .captured_queue_work
                .iter()
                .any(|work| work.id == chat)
        );
        assert!(source.queue_census.as_ref().unwrap().contains(chat));
    }
}

#[test]
fn a_later_close_failure_flushes_the_earlier_attested_queues_once() {
    check_partial_close_queue_census(false);
}

#[test]
fn a_later_close_failure_replaces_captured_text_with_confirmed_empty_queues() {
    check_partial_close_queue_census(true);
}

fn check_partial_close_queue_census(final_queue_empty: bool) {
    use super::super::in_flight::{Fate, Outcome};

    let directory = tempfile::tempdir().unwrap();
    let mut source = fixture();
    source.prepare_refusals = 0;
    source.fail_close_at = Some(3);
    source.queue_census = Some(super::super::resume_census::Capture::new());
    source.final_queue_empty = final_queue_empty;
    for _ in 0..3 {
        add_chat(&mut source, impact::Disposition::Blocked, true);
    }
    let original = source.inventory.chats.clone();
    let worker = spawn_source(source, directory.path(), true);
    let published = await_stop(directory.path());
    confirm_stop(directory.path(), &published);
    let (result, source) = finish(worker);
    assert!(
        result
            .unwrap_err()
            .to_string()
            .contains("fake close refused")
    );
    let mut completed = published;
    completed.phase = super::super::UpdatePhase::Failed;
    completed.in_flight = original
        .iter()
        .map(|chat| Outcome {
            work: queued_fixture(chat).0,
            resume: Default::default(),
            resume_point: None,
            resume_unverified: false,
            label: String::new(),
            fate: if source.ledger().blocks_chat(chat) {
                Fate::Ended
            } else {
                Fate::Continued
            },
        })
        .collect();
    super::super::resume_census::enrich(directory.path(), &mut completed);
    for (outcome, chat) in completed.in_flight.iter().zip(&original) {
        let ended = outcome.fate == Fate::Ended;
        if ended && !final_queue_empty {
            let [message] = outcome.resume.queued_text.as_slice() else {
                panic!("the closed conversation lost its queued text");
            };
            assert_eq!(message.id, format!("queued-{}", chat.id));
            assert_eq!(message.text, "hold this draft for review");
        } else {
            assert!(outcome.resume.queued_text.is_empty());
        }
        assert_eq!(
            outcome.resume.matches_exited_source(&chat.launch, [1; 32]),
            ended
        );
    }
    let events = source.events.lock().unwrap();
    let retained = events
        .iter()
        .filter(|event| *event == "attest the closed queue")
        .count();
    let flushes = events
        .iter()
        .filter(|event| *event == "flush the final queue census")
        .count();
    assert_eq!((retained, flushes), (2, 1));
    assert_eq!(events.last().unwrap(), "flush the final queue census");
}

#[test]
fn close_or_retain_failure_mid_loop_never_marks_the_chats_that_are_still_running() {
    for failure in [
        "first-close",
        "second-close",
        "first-retain",
        "second-retain",
    ] {
        let directory = tempfile::tempdir().unwrap();
        let mut source = fixture();
        source.prepare_refusals = 0;
        let first = add_chat(&mut source, impact::Disposition::Blocked, false);
        let second = add_chat(&mut source, impact::Disposition::Blocked, true);
        match failure {
            "first-close" => source.fail_close_at = Some(1),
            "second-close" => source.fail_close_at = Some(2),
            "first-retain" => source.fail_retain_at = Some(1),
            "second-retain" => source.fail_retain_at = Some(2),
            _ => unreachable!(),
        }
        let worker = spawn_source(source, directory.path(), true);
        let published = await_stop(directory.path());
        confirm_stop(directory.path(), &published);
        let (result, source) = finish(worker);
        let error = result.unwrap_err().to_string();
        source.assert_running_panes_are_unmarked();
        let ledger = source.ledger();
        let recorded: Vec<_> = ledger
            .records
            .iter()
            .flat_map(|record| record.chats.iter().map(|chat| chat.id))
            .collect();
        let expected = match failure {
            "first-close" | "first-retain" => vec![],
            _ => vec![first],
        };
        assert_eq!(recorded, expected, "{failure}");
        assert!(
            !recorded.contains(&second),
            "never retain the failed or unattempted close"
        );
        assert!(ledger.records.iter().all(|record| !record.service_stopped));
        if failure.ends_with("retain") {
            assert!(
                error.contains("could not confirm that the captured transcript was saved"),
                "{failure}: {error}"
            );
            if failure == "first-retain" {
                assert!(!error.contains("transcript stays visible"), "{error}");
            }
        }
        if failure != "first-close" {
            assert!(error.contains("Ended or stopped:"), "{failure}: {error}");
            assert!(error.contains("start a new chat"), "{failure}: {error}");
        }
        assert!(
            !source
                .events
                .lock()
                .unwrap()
                .iter()
                .any(|event| event.starts_with("handoff") || event == "ShutdownV1 Confirm")
        );
    }
}

#[test]
fn late_prepare_failure_reports_ended_chats_without_a_second_confirmation() {
    let directory = tempfile::tempdir().unwrap();
    let mut source = fixture();
    let ended = add_chat(&mut source, impact::Disposition::Blocked, false);
    let worker = spawn_source(source, directory.path(), true);
    let published = await_stop(directory.path());
    confirm_stop(directory.path(), &published);
    let (result, source) = finish(worker);
    let error = result.unwrap_err().to_string();
    assert!(error.contains("Ended or stopped:"), "{error}");
    assert!(error.contains("start a new chat"), "{error}");
    assert_eq!(source.ledger().records[0].chats[0].id, ended);
    assert!(
        !source
            .events
            .lock()
            .unwrap()
            .iter()
            .any(|event| event == "ShutdownV1 Confirm")
    );
    source.assert_running_panes_are_unmarked();
}

/// A preparation refused as busy after a conversation ended must not claim
/// that nothing was stopped above the list of what was.
#[test]
fn a_late_busy_prepare_names_the_conversations_already_ended() {
    let directory = tempfile::tempdir().unwrap();
    let mut source = fixture();
    source.prepare_busy = true;
    let ended = add_chat(&mut source, impact::Disposition::Blocked, false);
    let worker = spawn_source(source, directory.path(), true);
    let published = await_stop(directory.path());
    confirm_stop(directory.path(), &published);
    let (result, source) = finish(worker);
    let error = result.unwrap_err().to_string();
    assert!(error.starts_with(PREPARE_BUSY_AFTER_ENDS), "{error}");
    assert!(!error.contains("nothing was stopped"), "{error}");
    assert!(error.contains("Ended or stopped:"), "{error}");
    assert_eq!(source.ledger().records[0].chats[0].id, ended);
    assert!(
        source
            .events
            .lock()
            .unwrap()
            .ends_with(&["PrepareConfirmedUpgrade busy".to_owned()])
    );
    source.assert_running_panes_are_unmarked();
}

/// A service stop the source kept refusing as busy ends the update with the
/// source's own words: nothing was stopped, recorded or archived.
#[test]
fn a_stop_refused_as_busy_ends_the_update_without_stopping_anything() {
    let directory = tempfile::tempdir().unwrap();
    let (mut source, _) = pending_source();
    source.shutdown_busy = true;
    let worker = spawn_source(source, directory.path(), true);
    let published = await_stop(directory.path());
    confirm_stop(directory.path(), &published);
    let (result, source) = finish(worker);
    assert_eq!(result.unwrap_err().to_string(), source::STILL_BUSY_TO_STOP);
    assert!(
        source
            .events
            .lock()
            .unwrap()
            .iter()
            .any(|event| event == "ShutdownV1 Confirm busy")
    );
    assert_no_destructive_actions(&source);
}

#[test]
fn accepted_shutdown_archives_checkpoint_even_if_retaining_or_waiting_fails() {
    for failure in ["retain", "wait", "archive-and-retain"] {
        let directory = tempfile::tempdir().unwrap();
        let (mut source, _) = pending_source();
        if failure.contains("retain") {
            source.fail_retain_at = Some(1);
            source.fail_archive = failure == "archive-and-retain";
        } else {
            source.fail_stopped = true;
        }
        let worker = spawn_source(source, directory.path(), true);
        let published = await_stop(directory.path());
        confirm_stop(directory.path(), &published);
        let (result, source) = finish(worker);
        let error = result.unwrap_err().to_string();
        if failure.contains("retain") {
            assert!(
                error.contains("could not confirm that the captured transcript was saved"),
                "{error}"
            );
            assert!(
                error.contains("could not confirm that the terminal's update recovery was saved"),
                "{error}"
            );
            assert!(!error.contains("transcript stays visible"), "{error}");
            assert!(!error.contains("screen and directory kept"), "{error}");
        }
        assert!(
            error.contains("The background service accepted the stop"),
            "{error}"
        );
        if failure == "wait" {
            assert!(error.contains("press Restart"), "{error}");
        } else {
            assert!(error.contains("restart the terminal"), "{error}");
        }
        if failure == "archive-and-retain" {
            assert!(error.contains("fake archive failed"), "{error}");
            assert!(error.contains("fake retention failed"), "{error}");
            assert_eq!(
                source.retain_attempts, 1,
                "retention is attempted even when archive fails"
            );
        }
        assert!(error.contains("start a new chat"), "{error}");
        let events = source.events.lock().unwrap();
        let archive = events
            .iter()
            .position(|event| event == "archive checkpoint")
            .unwrap();
        let confirm = events
            .iter()
            .position(|event| event == "ShutdownV1 Confirm")
            .unwrap();
        assert!(confirm < archive);
        if failure == "wait" {
            assert!(source.ledger().records[0].service_stopped);
        }
    }
}

#[test]
fn changed_stop_list_after_consent_requires_a_new_list_before_any_action() {
    let directory = tempfile::tempdir().unwrap();
    let mut source = fixture();
    source.change_after_capture = true;
    let records = source.records.clone();
    let worker = spawn_source(source, directory.path(), true);
    let first = await_stop(directory.path());
    confirm_stop(directory.path(), &first);
    let before = first.confirmation.as_ref().unwrap();
    let next = await_prompt(directory.path(), |confirmation| {
        confirmation.stop.is_some() && confirmation.nonce != before.nonce
    });
    assert_ne!(
        before.stop.as_ref().unwrap().digest(),
        next.confirmation
            .as_ref()
            .unwrap()
            .stop
            .as_ref()
            .unwrap()
            .digest()
    );
    assert!(records.lock().unwrap().is_empty());
    submit(directory.path(), &next, UpdateChoice::Cancel);
    let (result, source) = finish(worker);
    assert!(matches!(result, Err(UpdateError::Cancelled)));
    assert_no_destructive_actions(&source);
}

#[test]
fn a_transient_subagent_during_shutdown_preflight_refreshes_the_capability() {
    let directory = tempfile::tempdir().unwrap();
    let (mut source, _, _) = blocked_interrupt_fixture(true);
    source.transient_task_at_shutdown_preflight = true;
    let worker = spawn_source(source, directory.path(), true);
    let review = await_stop(directory.path());
    confirm_stop(directory.path(), &review);

    let (result, source) = finish(worker);
    result.unwrap();
    let events = source.events.lock().unwrap();
    let transient = events
        .iter()
        .position(|event| event == "shutdown preflight saw a transient subagent")
        .unwrap();
    assert_eq!(events[transient + 1], "ShutdownV1 Preflight");
    assert_eq!(events[transient + 2], "ShutdownV1 Confirm");
}

#[test]
fn a_transient_subagent_during_shutdown_confirm_does_not_repeat_the_review() {
    let directory = tempfile::tempdir().unwrap();
    let (mut source, _, _) = blocked_interrupt_fixture(true);
    source.transient_task_at_shutdown_confirm = true;
    let worker = spawn_source(source, directory.path(), true);
    let review = await_stop(directory.path());
    confirm_stop(directory.path(), &review);

    let (result, source) = finish(worker);
    result.unwrap();
    let events = source.events.lock().unwrap();
    let transient = events
        .iter()
        .position(|event| event == "shutdown refused a transient subagent")
        .unwrap();
    assert_eq!(events[transient + 1], "ShutdownV1 Preflight");
    assert_eq!(events[transient + 2], "ShutdownV1 Confirm");
}

#[test]
fn stop_review_keeps_consent_when_only_chat_activity_changes() {
    let directory = tempfile::tempdir().unwrap();
    let mut source = fixture();
    let chat = add_chat(&mut source, impact::Disposition::Blocked, true);
    let changed = Arc::new(AtomicBool::new(false));
    let change = changed.clone();
    let path = directory.path().to_owned();
    let worker = thread::spawn(move || {
        let mut current_job = job(&path);
        confirmation::wait_stop(&path, &mut current_job, true, || {
            if change.load(Ordering::Acquire) {
                source
                    .preview
                    .daemon
                    .as_mut()
                    .unwrap()
                    .sessions
                    .iter_mut()
                    .find(|item| item.id == chat)
                    .unwrap()
                    .disposition = impact::Disposition::Resumes;
                source.inventory.chat_states.insert(chat, "idle".into());
            } else {
                source.inventory.chat_states.insert(chat, "working".into());
            }
            let list = stop_list(&source.preview, &source.inventory, true)?;
            Ok((source.preview.clone(), Some(list)))
        })
    });
    let first = await_stop(directory.path());
    let original = first.confirmation.as_ref().unwrap();
    changed.store(true, Ordering::Release);
    let refreshed = await_prompt(directory.path(), |confirmation| {
        confirmation
            .preview
            .daemon
            .as_ref()
            .unwrap()
            .sessions
            .iter()
            .any(|item| item.id == chat && item.disposition == impact::Disposition::Resumes)
    });
    let latest = refreshed.confirmation.as_ref().unwrap();
    assert_eq!(
        original.nonce, latest.nonce,
        "activity must not demand a second typed stop"
    );
    assert_eq!(
        original.stop.as_ref().unwrap().digest(),
        latest.stop.as_ref().unwrap().digest()
    );
    assert_ne!(
        original.stop.as_ref().unwrap().items,
        latest.stop.as_ref().unwrap().items,
        "working/idle remains visible display metadata"
    );
    confirm_stop(directory.path(), &first);
    let deadline = Instant::now() + Duration::from_secs(10);
    while !worker.is_finished() {
        assert!(Instant::now() < deadline);
        thread::sleep(Duration::from_millis(10));
    }
    worker.join().unwrap().unwrap();
}

#[test]
fn recovery_report_keeps_completed_floor_actions_for_failures_after_quiescence() {
    let (source, _) = pending_source();
    let stopped = stop_list(&source.preview, &source.inventory, true).unwrap();
    let mut survivors = Survivors::default();
    assert!(survivors.recovery_report().is_empty());
    for item in &stopped.items {
        survivors.ended.insert((item.kind, item.id), item.clone());
    }
    survivors.service_stopped = true;
    let report = survivors.recovery_report();
    assert!(
        report.contains("The background service accepted the stop"),
        "{report}"
    );
    for item in &stopped.items {
        assert!(report.contains(&item.label), "{report}");
        assert!(report.contains(&item.recovery), "{report}");
    }
    assert!(report.contains("press Restart in the pane"), "{report}");
    assert!(
        report.contains("the transcript stays visible; start a new chat"),
        "{report}"
    );
    // Later survivor census and destination work must not erase completed-action
    // evidence before the coordinator formats a failure from a later phase.
    survivors.remember_list(&StopList {
        background_tasks: 0,
        background_identity: String::new(),
        from_version: "new".into(),
        items: Vec::new(),
        interrupted_turns: Vec::new(),
    });
    assert_eq!(survivors.recovery_report(), report);
}

#[test]
fn work_accepted_during_preparation_keeps_the_reviewed_windows_open() {
    let directory = tempfile::tempdir().unwrap();
    let mut job = job(directory.path());
    let mut source = fixture();
    source.preview.daemon.as_mut().unwrap().sessions[0].kind = impact::SessionKind::NativeChat;
    source.preview.daemon.as_mut().unwrap().sessions[0].disposition = impact::Disposition::Resumes;
    source.work_arrives_during_preparation = true;
    source.window_close_refused = true;
    let preview = source.preview.clone();

    let error =
        quiesce_source(directory.path(), &mut job, &preview, false, &mut source).unwrap_err();

    assert!(
        error
            .to_string()
            .contains("Existing windows were kept open")
    );
    assert_eq!(
        source.events.lock().unwrap().as_slice(),
        ["capture original census"]
    );
    source.assert_running_panes_are_unmarked();
}

/// A carried terminal given input after the review, once the update has
/// interrupted its conversations, holds the update until its program has
/// read the input, as the review would have said, rather than refuse it.
#[test]
fn terminal_input_given_after_interrupting_is_waited_for_before_closing_windows() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path();
    let (mut source, _) = interrupt_fixture();
    source.windows_drained = true;
    let read_after = source.observations.load(Ordering::Acquire) + 4;
    source.terminal_input_read_after = Some(read_after);
    let preview = source.preview.clone();
    quiesce_source(path, &mut job(path), &preview, true, &mut source).unwrap();
    let events = source.events.lock().unwrap().clone();
    let at = |name: &str| {
        events
            .iter()
            .position(|event| event == name)
            .unwrap_or_else(|| panic!("no {name:?} in {events:?}"))
    };
    assert!(at("provider interruption confirmed; run inactive") < at("terminal given input"));
    assert!(at("terminal given input") < at("terminal input read"));
    assert!(at("terminal input read") < at("PrepareConfirmedUpgrade accepted"));
    assert!(source.observations.load(Ordering::Acquire) >= read_after);
}

#[test]
fn paired_terminal_input_is_delivered_before_interrupting_other_conversations() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path();
    let (mut source, _) = interrupt_fixture();
    let paired = add_chat(&mut source, impact::Disposition::Resumes, true);
    let confirmed = source.preview.clone();
    let session = source
        .preview
        .daemon
        .as_mut()
        .unwrap()
        .sessions
        .iter_mut()
        .find(|item| item.id == paired)
        .unwrap();
    session.paired_input_pending = true;
    source.terminal_input_read_after = Some(3);

    quiesce_source(path, &mut job(path), &confirmed, false, &mut source).unwrap();
    let events = source.events.lock().unwrap();
    let position = |prefix: &str| {
        events
            .iter()
            .position(|event| event.starts_with(prefix))
            .unwrap()
    };
    assert!(
        position("terminal input read") < position("Interrupt acknowledged"),
        "{events:?}"
    );
}

#[test]
fn input_and_the_approved_turn_on_the_same_conversation_both_settle() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path();
    let (mut source, first) = interrupt_fixture();
    let paired = add_chat(&mut source, impact::Disposition::Interrupted, true);
    source
        .preview
        .daemon
        .as_mut()
        .unwrap()
        .sessions
        .iter_mut()
        .find(|session| session.id == paired)
        .unwrap()
        .paired_input_pending = true;
    source.terminal_input_read_after = Some(3);
    let confirmed = source.preview.clone();

    quiesce_source(path, &mut job(path), &confirmed, false, &mut source).unwrap();
    assert_eq!(source.confirmed_interruptions, [first, paired]);
    let events = source.events.lock().unwrap();
    let position = |prefix: &str| {
        events
            .iter()
            .position(|event| event.starts_with(prefix))
            .unwrap()
    };
    assert!(position("terminal input read") < position("Interrupt acknowledged"));
    assert!(position("Interrupt acknowledged") < position("PrepareConfirmedUpgrade accepted"));
}

#[test]
fn paired_input_does_not_hide_an_approved_warning_after_other_turns_stop() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path();
    let (mut source, interrupted) = interrupt_fixture();
    let paired = add_chat(&mut source, impact::Disposition::Continues, true);
    let warning = impact::SessionCause::AgentRunUnconfirmed {
        queued_prompts: impact::QueuedPrompts::ContinuesWithQueue,
    };
    source
        .preview
        .daemon
        .as_mut()
        .unwrap()
        .sessions
        .iter_mut()
        .find(|session| session.id == paired)
        .unwrap()
        .reason = warning.clone();
    source.paired_input_during_interrupt = Some(paired);
    source.terminal_input_read_after = Some(3);
    let confirmed = source.preview.clone();

    quiesce_source(path, &mut job(path), &confirmed, false, &mut source).unwrap();
    assert_eq!(source.confirmed_interruptions, [interrupted]);
    let daemon = source.preview.daemon.as_ref().unwrap();
    assert!(daemon.ready());
    assert_eq!(
        daemon
            .sessions
            .iter()
            .find(|session| session.id == paired)
            .unwrap()
            .reason,
        warning
    );
    let events = source.events.lock().unwrap();
    let position = |prefix: &str| {
        events
            .iter()
            .position(|event| event.starts_with(prefix))
            .unwrap()
    };
    assert!(position("provider interruption confirmed") < position("terminal input read"));
    assert!(position("terminal input read") < position("PrepareConfirmedUpgrade accepted"));
}

#[test]
fn paired_input_arriving_during_interruption_settles_before_prepare() {
    for windows_drained in [false, true] {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path();
        let (mut source, interrupted) = interrupt_fixture();
        source.windows_drained = windows_drained;
        source.paired_input_during_interrupt = Some(interrupted);
        source.terminal_input_read_after = Some(3);
        let confirmed = source.preview.clone();

        quiesce_source(path, &mut job(path), &confirmed, false, &mut source).unwrap();
        assert!(source.preview.daemon.as_ref().unwrap().ready());
        let events = source.events.lock().unwrap();
        let position = |prefix: &str| {
            events
                .iter()
                .position(|event| event.starts_with(prefix))
                .unwrap()
        };
        assert!(position("provider interruption confirmed") < position("terminal input read"));
        assert!(position("terminal input read") < position("PrepareConfirmedUpgrade accepted"));
    }
}

#[test]
fn approved_turn_is_interrupted_after_paired_input_arrives() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path();
    let (mut source, first) = interrupt_fixture();
    let deferred = add_chat(&mut source, impact::Disposition::Interrupted, true);
    source.paired_input_during_interrupt = Some(deferred);
    source.turn_after_terminal_input = Some(deferred);
    source.terminal_input_read_after = Some(3);
    let confirmed = source.preview.clone();

    quiesce_source(path, &mut job(path), &confirmed, false, &mut source).unwrap();
    assert_eq!(source.confirmed_interruptions, [first, deferred]);
    assert!(
        source
            .events
            .lock()
            .unwrap()
            .iter()
            .any(|event| event == "PrepareConfirmedUpgrade accepted")
    );
}

#[test]
fn input_that_starts_a_covered_turn_during_window_save_is_interrupted() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path();
    let (mut source, first) = interrupt_fixture();
    let paired = add_chat(&mut source, impact::Disposition::Resumes, true);
    source.windows_drained = true;
    source.paired_input_during_window_save = Some(paired);
    source.turn_after_terminal_input = Some(paired);
    source.terminal_input_read_after = Some(4);
    let confirmed = source.preview.clone();

    quiesce_source(path, &mut job(path), &confirmed, false, &mut source).unwrap();
    assert_eq!(source.confirmed_interruptions, [first, paired]);
    assert!(
        source
            .events
            .lock()
            .unwrap()
            .iter()
            .any(|event| event == "PrepareConfirmedUpgrade accepted")
    );
}

/// A provider that starts a turn of its own after its interruption, as the
/// windows save, has it interrupted as the confirmation covers, rather than
/// the update refusing after it already stopped the others.
#[test]
fn a_turn_started_after_interrupting_is_interrupted_before_closing_windows() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path();
    let (mut source, _) = interrupt_fixture();
    source.windows_drained = true;
    source.late_turns = 1;
    let preview = source.preview.clone();
    quiesce_source(path, &mut job(path), &preview, true, &mut source).unwrap();
    let events = source.events.lock().unwrap().clone();
    let at = |name: &str| {
        events
            .iter()
            .rposition(|event| event == name)
            .unwrap_or_else(|| panic!("no {name:?} in {events:?}"))
    };
    assert_eq!(
        events
            .iter()
            .filter(|event| *event == "Interrupt acknowledged; provider still working")
            .count(),
        2,
        "{events:?}"
    );
    assert!(
        at("turn started after interrupting")
            < at("Interrupt acknowledged; provider still working")
    );
    assert!(
        at("provider interruption confirmed; run inactive")
            < at("PrepareConfirmedUpgrade accepted"),
        "{events:?}"
    );
    assert_eq!(source.late_turn, None);
}

/// A provider that keeps starting turns cannot keep the windows saving: the
/// update stops a few, then ends before it prepares anything.
#[test]
fn a_provider_that_keeps_starting_turns_ends_the_update_before_closing_windows() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path();
    let (mut source, _) = interrupt_fixture();
    source.windows_drained = true;
    source.late_turns = usize::MAX;
    let preview = source.preview.clone();
    let error = quiesce_source(path, &mut job(path), &preview, true, &mut source).unwrap_err();
    assert!(
        error.to_string().starts_with(
            "Offline tool rows · alpha kept starting new turns after the update interrupted it;"
        ),
        "{error}"
    );
    let events = source.events.lock().unwrap().clone();
    assert_eq!(
        events
            .iter()
            .filter(|event| *event == "Interrupt acknowledged; provider still working")
            .count(),
        1 + super::LATE_TURN_PASSES,
        "{events:?}"
    );
    assert!(
        !events
            .iter()
            .any(|event| event.contains("Prepare") || event.contains("shutdown")),
        "{events:?}"
    );
}

/// An update confirmed to wait for idle conversations interrupts none, so a
/// turn started as the windows save still ends it before anything is prepared.
#[test]
fn a_turn_started_before_closing_windows_is_not_interrupted_without_consent() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path();
    let mut source = fixture();
    source.preview.daemon.as_mut().unwrap().sessions[0].kind = impact::SessionKind::NativeChat;
    source.preview.daemon.as_mut().unwrap().sessions[0].disposition = impact::Disposition::Resumes;
    source.windows_drained = true;
    source.late_turns = 1;
    let preview = source.preview.clone();
    assert_eq!(
        preview.daemon.as_ref().unwrap().policy,
        impact::Policy::WhenIdle
    );
    let error = quiesce_source(path, &mut job(path), &preview, true, &mut source).unwrap_err();
    assert!(
        error
            .to_string()
            .contains("Chats, terminals or their work changed before closing windows"),
        "{error}"
    );
    assert!(
        !source
            .events
            .lock()
            .unwrap()
            .iter()
            .any(|event| event.contains("Interrupt") || event.contains("Prepare")),
    );
}

/// A conversation the person was told would resume, idle at the review,
/// that starts a turn as the windows save is interrupted too: interrupting
/// covers a turn that starts after the review.
#[test]
fn a_turn_an_idle_conversation_starts_before_closing_windows_is_interrupted() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path();
    let (mut source, interrupted) = interrupt_fixture();
    let idle = add_chat(&mut source, impact::Disposition::Resumes, true);
    // The late turn starts in the first conversation listed, the idle one.
    let sessions = &mut source.preview.daemon.as_mut().unwrap().sessions;
    let at = sessions.iter().position(|item| item.id == idle).unwrap();
    let item = sessions.remove(at);
    sessions.insert(0, item);
    source.windows_drained = true;
    source.late_turns = 1;
    let preview = source.preview.clone();
    quiesce_source(path, &mut job(path), &preview, true, &mut source).unwrap();
    assert_eq!(source.late_turn, None);
    let events = source.events.lock().unwrap().clone();
    assert!(
        events
            .iter()
            .any(|event| event == "PrepareConfirmedUpgrade accepted"),
        "{events:?}"
    );
    assert_ne!(idle, interrupted);
}

/// When interrupting a late turn would still leave the update waiting, as
/// on background tasks nothing it sends stops, it interrupts nothing more
/// and ends before it prepares anything.
#[test]
fn a_late_turn_is_not_interrupted_when_the_update_would_still_refuse() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path();
    let (mut source, _) = interrupt_fixture();
    let waiting = add_chat(&mut source, impact::Disposition::Interrupted, true);
    source.windows_drained = true;
    source.late_turns = 1;
    source.background_after_interrupt = Some(waiting);
    let preview = source.preview.clone();
    let error = quiesce_source(path, &mut job(path), &preview, true, &mut source).unwrap_err();
    assert!(
        error
            .to_string()
            .contains("Chats, terminals or their work changed before closing windows"),
        "{error}"
    );
    let events = source.events.lock().unwrap().clone();
    assert_eq!(
        events
            .iter()
            .filter(|event| *event == "Interrupt acknowledged; provider still working")
            .count(),
        1,
        "{events:?}"
    );
    assert!(
        !events.iter().any(|event| event.contains("Prepare")),
        "{events:?}"
    );
}

/// That wait can be cancelled, which prepares nothing.
#[test]
fn a_wait_for_terminal_input_before_closing_windows_can_be_cancelled() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path();
    let (mut source, _) = interrupt_fixture();
    source.windows_drained = true;
    source.cancel_while_terminal_settles = Some(path.into());
    let preview = source.preview.clone();
    let error = quiesce_source(path, &mut job(path), &preview, true, &mut source).unwrap_err();
    assert!(matches!(error, UpdateError::Cancelled), "{error}");
    assert!(
        !source
            .events
            .lock()
            .unwrap()
            .iter()
            .any(|event| event.contains("Prepare") || event.contains("shutdown")),
    );
}

/// Windows are saving by then, so a change the confirmation does not cover
/// ends the update, before it prepares anything, rather than ask again.
#[test]
fn a_change_while_waiting_for_terminal_input_ends_the_update_without_asking() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path();
    let (mut source, _) = interrupt_fixture();
    source.windows_drained = true;
    source.turn_while_terminal_settles = true;
    let preview = source.preview.clone();
    let mut job = job(path);
    let error = quiesce_source(path, &mut job, &preview, true, &mut source).unwrap_err();
    assert!(
        error
            .to_string()
            .contains("Chats, terminals or their work changed before closing windows"),
        "{error}"
    );
    assert_ne!(job.phase, UpdatePhase::AwaitingConfirmation);
    assert!(
        !source
            .events
            .lock()
            .unwrap()
            .iter()
            .any(|event| event.contains("Prepare") || event.contains("shutdown")),
    );
}

/// Its windows cannot reach the terminal, so the wait ends: input its
/// program never reads leaves the update uninstalled, saying why, before it
/// prepares anything.
#[test]
fn input_a_terminal_program_never_reads_ends_the_wait_before_closing_windows() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path();
    let (mut source, _) = interrupt_fixture();
    source.windows_drained = true;
    source.terminal_input_read_after = Some(usize::MAX);
    let preview = source.preview.clone();
    let error = quiesce_source(path, &mut job(path), &preview, true, &mut source).unwrap_err();
    let message = error.to_string();
    assert!(
        message.contains("did not reach its program within 30 seconds")
            && message.contains("Existing windows were kept open")
            && message.contains("has read its input"),
        "{message}"
    );
    assert!(
        !source
            .events
            .lock()
            .unwrap()
            .iter()
            .any(|event| event.contains("Prepare") || event.contains("shutdown")),
    );
}

#[test]
fn a_window_close_refusal_does_not_request_source_preparation() {
    let directory = tempfile::tempdir().unwrap();
    let mut job = job(directory.path());
    let mut source = fixture();
    source.window_close_refused = true;
    let preview = source.preview.clone();

    let error =
        quiesce_source(directory.path(), &mut job, &preview, false, &mut source).unwrap_err();

    assert!(error.to_string().contains("A saved window kept its lease"));
    assert_eq!(
        *source.events.lock().unwrap(),
        ["capture original census", "window close refused"]
    );
    source.assert_running_panes_are_unmarked();
}

#[test]
fn draining_windows_does_not_authorize_a_new_stop_review() {
    let directory = tempfile::tempdir().unwrap();
    let mut job = job(directory.path());
    let mut source = fixture();
    source.windows_drained = true;
    source.prepare_refusals = 1;
    let preview = source.preview.clone();

    let error =
        quiesce_source(directory.path(), &mut job, &preview, true, &mut source).unwrap_err();

    assert!(
        error
            .to_string()
            .contains("No exact resumable conversation")
    );
    assert_eq!(
        *source.events.lock().unwrap(),
        ["capture original census", "PrepareConfirmedUpgrade refused"]
    );
    source.assert_running_panes_are_unmarked();
}

#[test]
fn ordinary_prepare_reads_no_floor_inventory() {
    let directory = tempfile::tempdir().unwrap();
    let mut source = fixture();
    source.prepare_refusals = 0;
    source.fail_inventory = true;
    let preview = source.preview.clone();
    quiesce_source(
        directory.path(),
        &mut job(directory.path()),
        &preview,
        true,
        &mut source,
    )
    .unwrap();
    assert_eq!(
        *source.events.lock().unwrap(),
        [
            "capture original census",
            "PrepareConfirmedUpgrade accepted",
            "handoff with checkpoint"
        ]
    );
    assert_no_destructive_actions(&source);
}

#[test]
fn preexisting_checkpoint_refuses_before_prepare_or_destructive_fallback() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path();
    let mut source = fixture();
    source.prepare_refusals = 0;
    source.existing_checkpoint = true;
    let preview = source.preview.clone();
    let mut current = job(path);
    let error = quiesce_source(path, &mut current, &preview, true, &mut source)
        .unwrap_err()
        .to_string();
    assert!(error.contains("checkpoint already exists"), "{error}");
    assert_eq!(
        source.events.lock().unwrap().as_slice(),
        ["capture original census"]
    );
    assert_no_destructive_actions(&source);
    assert!(
        confirmation::cancel_at(path, &current.id).unwrap(),
        "a preflight refusal must not close cancellation admission"
    );
}

#[test]
fn changed_attachment_before_the_first_close_requires_fresh_typed_consent() {
    let directory = tempfile::tempdir().unwrap();
    let mut source = fixture();
    source.prepare_refusals = 0;
    source.change_on_first_close = true;
    let chat = add_chat(&mut source, impact::Disposition::Blocked, false);
    let records = source.records.clone();
    let events = source.events.clone();
    let observations = source.observations.clone();
    let worker = spawn_source(source, directory.path(), true);
    let first = await_stop(directory.path());
    let original = first.confirmation.as_ref().unwrap();
    let old_digest = original.stop.as_ref().unwrap().digest();
    confirm_stop(directory.path(), &first);
    let renewed = await_prompt(directory.path(), |confirmation| {
        confirmation.stop.is_some() && confirmation.nonce != original.nonce
    });
    let new_digest = renewed
        .confirmation
        .as_ref()
        .unwrap()
        .stop
        .as_ref()
        .unwrap()
        .digest();
    assert_ne!(old_digest, new_digest);
    assert!(records.lock().unwrap().is_empty());
    assert!(
        !events
            .lock()
            .unwrap()
            .iter()
            .any(|event| event == "ChatClose acknowledged")
    );
    // Even a decision addressed to the new prompt cannot reuse the old owners'
    // digest. Wait for its consumption before typing the current confirmation.
    let observed = observations.load(Ordering::Acquire);
    let stale = submit(
        directory.path(),
        &renewed,
        UpdateChoice::StopListed {
            items_digest: old_digest,
        },
    );
    let deadline = Instant::now() + Duration::from_secs(10);
    while stale.exists() || observations.load(Ordering::Acquire) <= observed + 1 {
        assert!(!worker.is_finished());
        assert!(Instant::now() < deadline);
        thread::sleep(Duration::from_millis(10));
    }
    assert!(records.lock().unwrap().is_empty());
    assert!(
        !events
            .lock()
            .unwrap()
            .iter()
            .any(|event| event == "ChatClose acknowledged")
    );
    confirm_stop(directory.path(), &renewed);
    let (result, source) = finish(worker);
    result.unwrap();
    assert_eq!(source.retain_attempts, 1);
    let ledger = source.ledger();
    assert_eq!(ledger.records[0].chats[0].id, chat);
    assert_eq!(
        ledger.records[0].chats[0].launch.session_id.as_deref(),
        Some("replacement-conversation")
    );
    assert_eq!(
        events
            .lock()
            .unwrap()
            .iter()
            .filter(|event| event.as_str() == "ChatClose acknowledged")
            .count(),
        1
    );
}

#[test]
fn ctrl_c_at_stop_prompt_after_refused_prepare_ends_nothing() {
    let directory = tempfile::tempdir().unwrap();
    let source = fixture();
    let worker = spawn_source(source, directory.path(), true);
    let current = await_stop(directory.path());
    assert!(confirmation::cancel_at(directory.path(), &current.id).unwrap());
    let (result, source) = finish(worker);
    assert!(matches!(result, Err(UpdateError::Cancelled)));
    assert_no_destructive_actions(&source);
    assert!(
        source
            .events
            .lock()
            .unwrap()
            .iter()
            .any(|event| event == "PrepareConfirmedUpgrade refused")
    );
}

#[test]
fn ctrl_c_during_floor_capture_stops_before_first_destructive_request() {
    let directory = tempfile::tempdir().unwrap();
    let mut source = fixture();
    add_chat(&mut source, impact::Disposition::Blocked, false);
    source.cancel_on_capture = Some(directory.path().to_owned());
    let worker = spawn_source(source, directory.path(), true);
    let current = await_stop(directory.path());
    confirm_stop(directory.path(), &current);
    let (result, source) = finish(worker);
    assert!(matches!(result, Err(UpdateError::Cancelled)), "{result:?}");
    assert_no_destructive_actions(&source);
    assert!(
        source
            .events
            .lock()
            .unwrap()
            .iter()
            .any(|event| event == "cancelled during capture")
    );
}

#[test]
fn ctrl_c_after_first_chat_end_finishes_without_another_prompt() {
    let directory = tempfile::tempdir().unwrap();
    let mut source = fixture();
    source.prepare_refusals = 0;
    add_chat(&mut source, impact::Disposition::Blocked, false);
    add_chat(&mut source, impact::Disposition::Blocked, true);
    source.cancel_after_close = Some(directory.path().to_owned());
    let worker = spawn_source(source, directory.path(), true);
    let current = await_stop(directory.path());
    confirm_stop(directory.path(), &current);
    let (result, source) = finish(worker);
    result.unwrap();
    assert_eq!(source.close_attempts, 2);
    assert_eq!(source.retain_attempts, 2);
    assert_eq!(
        source
            .events
            .lock()
            .unwrap()
            .iter()
            .filter(|event| event.as_str() == "cancellation refused after close")
            .count(),
        2
    );
}

#[test]
fn ctrl_c_after_shutdown_expiry_cancels_the_renewed_stop_prompt() {
    let directory = tempfile::tempdir().unwrap();
    let mut source = fixture();
    source.outcomes.push_back(ShutdownOutcome::Expired);
    let worker = spawn_source(source, directory.path(), true);
    let first = await_stop(directory.path());
    confirm_stop(directory.path(), &first);
    let first_nonce = &first.confirmation.as_ref().unwrap().nonce;
    let renewed = await_prompt(directory.path(), |confirmation| {
        confirmation.stop.is_some() && &confirmation.nonce != first_nonce
    });
    assert!(confirmation::cancel_at(directory.path(), &renewed.id).unwrap());
    let (result, source) = finish(worker);
    assert!(matches!(result, Err(UpdateError::Cancelled)));
    assert_eq!(source.close_attempts, 0);
    assert_eq!(source.retain_attempts, 0);
    assert!(
        !source
            .events
            .lock()
            .unwrap()
            .iter()
            .any(|event| event == "archive checkpoint")
    );
    source.assert_running_panes_are_unmarked();
}

/// Exercise the actual terminal driver against the real worker confirmation
/// files. Only source operations are fake; approvals, idle waiting, typed
/// consent, and preparation boundaries are the production implementations.
#[test]
fn terminal_update_prompts_once_through_idle_wait_and_typed_stop() {
    struct Terminal {
        state: PathBuf,
        output: Vec<u8>,
        answers: VecDeque<&'static str>,
        settled: Arc<AtomicBool>,
        deadline: Instant,
    }
    impl Write for Terminal {
        fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
            self.output.extend_from_slice(bytes);
            Ok(bytes.len())
        }
        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }
    impl TerminalReview for Terminal {
        fn status(&mut self) -> Result<Option<UpdateJob>, UpdateError> {
            Ok(Some(serde_json::from_slice(&fs::read(
                self.state.join("status.json"),
            )?)?))
        }
        fn decide(
            &mut self,
            job: &str,
            nonce: &str,
            choice: UpdateChoice,
        ) -> Result<(), UpdateError> {
            confirmation::decide_at(&self.state, job, nonce, choice)
        }
        fn cancel(&mut self, job: &str) -> Result<bool, UpdateError> {
            confirmation::cancel_at(&self.state, job)
        }
        fn read_line(&mut self, answer: &mut String) -> io::Result<usize> {
            let next = self
                .answers
                .pop_front()
                .expect("the CLI asked an extra question");
            answer.push_str(next);
            Ok(next.len())
        }
        fn is_terminal(&self) -> bool {
            true
        }
        fn interrupted(&self) -> bool {
            false
        }
        fn pause(&mut self, _deadline: Instant) {
            assert!(
                Instant::now() < self.deadline,
                "the full terminal update stalled"
            );
            if String::from_utf8_lossy(&self.output)
                .contains("Ctrl-C cancels the update; nothing has been interrupted.")
            {
                self.settled.store(true, Ordering::Release);
            }
            thread::sleep(Duration::from_millis(10));
        }
    }
    for ordinary_answer in ["\n", "i\n"] {
        let directory = tempfile::tempdir().unwrap();
        let mut source = fixture();
        source.preview.from_version = "0.1.3+local.991daa43e".into();
        source.preview.candidate.version = "0.1.3+local.updated".into();
        source.preview.windows = 2;
        source.preview.daemon.as_mut().unwrap().sessions[0].title =
            "build · Release Details: rollout · alpha".into();
        source.preview.daemon.as_mut().unwrap().sessions[0].disposition =
            impact::Disposition::Blocked;
        let working = add_chat(&mut source, impact::Disposition::WaitsForIdle, false);
        let idle = add_chat(&mut source, impact::Disposition::Resumes, true);
        for (id, title) in [
            (working, "New chat in beta, started 9 Nov 14:02"),
            (idle, "review · General · alpha"),
        ] {
            source.preview.labels.names.insert(id, title.into());
        }
        let initial = job(directory.path());
        let mut worker_job = initial.clone();
        let path = directory.path().to_owned();
        let settled = source.settled.clone();
        let worker = thread::spawn(move || {
            let result = (|| {
                let reviewed = confirmation::wait(&path, &mut worker_job, true, |policy| {
                    source.observe_policy(policy)
                })?;
                quiesce_source(&path, &mut worker_job, &reviewed, true, &mut source)
            })();
            worker_job.phase = if result.is_ok() {
                UpdatePhase::Complete
            } else {
                UpdatePhase::Failed
            };
            worker_job.confirmation = None;
            worker_job.message = match &result {
                Ok(()) => "Update installed; saved windows reopened".into(),
                Err(error) => error.to_string(),
            };
            write_job(&path, &worker_job).unwrap();
            (result, source)
        });
        let mut terminal = Terminal {
            state: directory.path().to_owned(),
            output: Vec::new(),
            answers: VecDeque::from([ordinary_answer, "stop\n"]),
            settled,
            deadline: Instant::now() + Duration::from_secs(10),
        };
        drive_terminal_review_with(initial, false, impact::Policy::WhenIdle, &mut terminal)
            .unwrap();
        let (result, source) = finish(worker);
        result.unwrap();
        let output = String::from_utf8(terminal.output).unwrap();
        println!("{output}");
        for prompt in [
            "Update cagents ",
            "Enter: review stops when they finish   i: review stops now   n: cancel",
            "Type \"stop\" to stop these and update. Anything else cancels.",
        ] {
            assert_eq!(output.matches(prompt).count(), 1, "{output}");
        }
        if ordinary_answer == "\n" {
            for message in [
                "The update installs once these chats finish their current turn:",
                "Ctrl-C cancels the update; nothing has been interrupted.",
            ] {
                assert_eq!(output.matches(message).count(), 1, "{output}");
            }
        }
        assert!(terminal.answers.is_empty());
        assert!(output.contains("Stops (2)"), "{output}");
        assert!(!output.contains("Needs attention"), "{output}");
        assert!(
            source
                .events
                .lock()
                .unwrap()
                .iter()
                .any(|event| event == "ShutdownV1 Confirm")
        );
    }
}

#[test]
fn service_stop_consent_covers_exact_background_tasks_even_when_the_count_stays_the_same() {
    let mut source = fixture();
    let daemon = source.preview.daemon.as_mut().unwrap();
    daemon.capability.background_subagents = 2;
    daemon.capability.background_identity = "first exact task set".into();
    let first = stop_list(&source.preview, &source.inventory, true).unwrap();
    assert_eq!(first.background_tasks, 2);
    assert_eq!(first.background_identity, "first exact task set");
    let rendered = first.render();
    assert!(rendered.contains("2"), "{rendered}");
    assert!(rendered.contains("background"), "{rendered}");
    assert!(rendered.contains("not resume automatically"), "{rendered}");
    source
        .preview
        .daemon
        .as_mut()
        .unwrap()
        .capability
        .background_identity = "replacement exact task set".into();
    let changed = stop_list(&source.preview, &source.inventory, true).unwrap();
    assert_eq!(first.background_tasks, changed.background_tasks);
    assert_ne!(first.digest(), changed.digest());
}

#[test]
fn a_chat_only_stop_list_covers_only_its_listed_background_tasks() {
    let mut source = fixture();
    let blocked = add_chat(&mut source, impact::Disposition::Blocked, false);
    let unchanged = add_chat(&mut source, impact::Disposition::Resumes, true);
    for session in &mut source.preview.daemon.as_mut().unwrap().sessions {
        if session.id == blocked {
            session.interrupted_subagents = vec!["stopped background task".into()];
        } else if session.id == unchanged {
            session.interrupted_subagents = vec!["unaffected background task".into()];
        }
    }
    let first = stop_list(&source.preview, &source.inventory, false).unwrap();
    assert_eq!(first.background_tasks, 1);
    source
        .preview
        .daemon
        .as_mut()
        .unwrap()
        .sessions
        .iter_mut()
        .find(|session| session.id == blocked)
        .unwrap()
        .interrupted_subagents = vec!["replacement background task".into()];
    let changed = stop_list(&source.preview, &source.inventory, false).unwrap();
    assert_eq!(first.background_tasks, changed.background_tasks);
    assert_ne!(first.digest(), changed.digest());
}

#[test]
fn completed_service_stop_reports_background_tasks_and_their_recovery() {
    let report = completed_error(invalid("later startup failed"), &[], true, 2).to_string();
    assert!(
        report.contains("2 background tasks stopped; they do not resume automatically."),
        "{report}"
    );
    let survivors = Survivors {
        service_stopped: true,
        background_tasks: 2,
        ..Default::default()
    };
    assert!(
        survivors
            .recovery_report()
            .contains("2 background tasks stopped; they do not resume automatically.")
    );
}

#[test]
fn accepted_prepare_reports_interrupted_turns_without_forecasting_recovery() {
    let mut source = fixture();
    let unchanged = add_chat(&mut source, impact::Disposition::Resumes, true);
    let resumes = add_chat(&mut source, impact::Disposition::Interrupted, true);
    let paused = add_chat(&mut source, impact::Disposition::Interrupted, true);
    for (id, label) in [
        (unchanged, "Unchanged conversation"),
        (resumes, "Reviewed automatic resume"),
        (paused, "Reviewed paused conversation"),
    ] {
        source.preview.labels.names.insert(id, label.into());
    }
    for session in &mut source.preview.daemon.as_mut().unwrap().sessions {
        if session.id == resumes {
            session.interrupted_subagents = vec!["task-a".into(), "task-b".into(), "task-b".into()];
        } else if session.id == paused {
            session.interrupted_subagents = vec!["task-c".into()];
        }
    }
    source
        .preview
        .stopped
        .push(super::super::source_inspection::StoppedPane {
            pane: paused,
            kind: super::super::source_inspection::StoppedKind::Chat,
            label: "stale saved label".into(),
            reason: "its conversation could not be confirmed".into(),
            recovery: "Open its tab; if the conversation doesn't reopen, the tab says what to do"
                .into(),
        });
    let mut survivors = Survivors::default();
    assert!(survivors.prepared_report().is_empty());
    assert!(!survivors.needs_daemon_recovery());
    let daemon = source.preview.daemon.as_ref().unwrap();
    survivors.record_prepared(&source.preview, daemon);
    let report = survivors.prepared_report();
    assert!(report.contains("  Reviewed automatic resume\n"), "{report}");
    assert!(
        report.contains("  Reviewed paused conversation\n"),
        "{report}"
    );
    assert!(!report.contains("could not be confirmed"), "{report}");
    assert!(
        report.contains("3 background tasks stopped; they do not resume automatically."),
        "{report}"
    );
    assert!(!report.contains("Unchanged conversation"), "{report}");
    assert!(!report.contains("build"), "{report}");
    assert!(!report.contains("Ended or stopped"), "{report}");
    assert!(!report.contains("background service accepted"), "{report}");
    assert!(survivors.needs_daemon_recovery());
    assert!(!survivors.service_stopped);
    assert!(survivors.recovery_report().is_empty());
    survivors.record_prepared(&source.preview, daemon);
    assert_eq!(
        survivors.prepared_report(),
        report,
        "a repeated acknowledgment must not duplicate ended turns or background tasks"
    );

    let stopped = stop_list(&source.preview, &source.inventory, true).unwrap();
    let already_ended = stopped
        .items
        .iter()
        .find(|item| item.id == resumes)
        .unwrap();
    let mut mixed = Survivors::default();
    mixed
        .ended
        .insert((already_ended.kind, resumes), already_ended.clone());
    mixed.record_prepared(&source.preview, daemon);
    let report = mixed.prepared_report();
    assert!(!report.contains("Reviewed automatic resume"), "{report}");
    assert!(report.contains("Reviewed paused conversation"), "{report}");
    assert!(
        report.contains("1 background task stopped; it does not resume automatically."),
        "{report}"
    );
}

fn running_turn() -> crate::chat::Snapshot {
    crate::chat::Snapshot {
        busy: true,
        ..Default::default()
    }
}

fn background_agent() -> crate::chat::Snapshot {
    crate::chat::Snapshot {
        subagents: vec![crate::chat::Subagent {
            id: "child-thread".into(),
            kind: "Worker".into(),
            description: "Watch CI".into(),
            status: crate::chat::ToolStatus::Running,
            model: None,
            waiting: false,
            detail: String::new(),
            background: true,
            items: Vec::new(),
        }],
        ..Default::default()
    }
}

/// Capture the census's work as the update does, from each chat's snapshot.
fn census_in_flight(
    survivors: &mut Survivors,
    source: &FakeSource,
    snapshots: &[(TerminalId, crate::chat::Snapshot)],
) {
    let census = crate::upgrade::recovery::Census {
        chats: source.inventory.chats.clone(),
        in_flight: snapshots
            .iter()
            .map(|(id, snapshot)| {
                let chat = source.inventory.chats.iter().find(|chat| chat.id == *id);
                survivors.observe_in_flight(chat.unwrap(), snapshot)
            })
            .filter(|work| !work.is_empty())
            .collect(),
        ..Default::default()
    };
    survivors.record_census(
        &source.preview,
        source.preview.daemon.as_ref().unwrap(),
        &census,
    );
}

#[test]
fn in_flight_work_survives_only_a_provider_that_was_kept_and_reattached() {
    use super::super::in_flight::{Fate, TaskKind};
    use crate::upgrade::handoff::{UnattachedDisposition, UnattachedSummary};
    let (mut source, interrupted) = interrupt_fixture();
    source.preview.daemon.as_mut().unwrap().sessions[1].interrupted_subagents =
        vec!["toolu_agent".into()];
    let retained = add_chat(&mut source, impact::Disposition::Continues, true);
    let restarted = add_chat(&mut source, impact::Disposition::Resumes, true);
    let finished = add_chat(&mut source, impact::Disposition::Resumes, true);
    let unrestartable = add_chat(&mut source, impact::Disposition::Continues, true);
    let detached = add_chat(&mut source, impact::Disposition::Continues, true);
    source
        .preview
        .labels
        .names
        .insert(restarted, "Watch CI · beta".into());
    let daemon = source.preview.daemon.clone().unwrap();
    let mut survivors = Survivors::default();
    // The interruption settles before the census reads the conversations.
    survivors.record_interrupt_requests(&source.preview, &daemon);
    survivors.record_settled_interruptions(&source.preview, &daemon, &[]);
    census_in_flight(
        &mut survivors,
        &source,
        &[
            (interrupted, crate::chat::Snapshot::default()),
            (retained, background_agent()),
            (restarted, background_agent()),
            (finished, crate::chat::Snapshot::default()),
            (unrestartable, running_turn()),
            (detached, running_turn()),
        ],
    );
    let unattached = |id, disposition| UnattachedSummary {
        id,
        provider: crate::agent::Provider::Claude,
        conversation: None,
        working_directory: "/repo".into(),
        reason: "restart failed".into(),
        disposition,
    };
    // Before the source is prepared, the interruption stands and everything
    // else kept running on the same service.
    let unprepared = survivors.in_flight_outcomes(|| unreachable!("nothing was restored"));
    assert_eq!(unprepared.len(), 5);
    assert!(unprepared.iter().all(|outcome| {
        outcome.fate
            == if outcome.work.id == interrupted {
                Fate::Interrupted
            } else {
                Fate::Continued
            }
    }));
    survivors.record_prepared(&source.preview, &daemon);
    // Without a successor, a provider the prepared source did not retain
    // exited with it, while a retained one may still be running its work.
    let unconfirmed: BTreeMap<_, _> = survivors
        .in_flight_outcomes(|| unreachable!("nothing serves"))
        .iter()
        .map(|outcome| (outcome.work.id, outcome.fate))
        .collect();
    assert_eq!(
        unconfirmed,
        BTreeMap::from([
            (interrupted, Fate::Interrupted),
            (retained, Fate::Unknown),
            (restarted, Fate::Stopped),
            (unrestartable, Fate::Unknown),
            (detached, Fate::Unknown),
        ])
    );
    survivors.successor_serving = true;
    let outcomes = survivors.in_flight_outcomes(|| {
        vec![
            unattached(unrestartable, UnattachedDisposition::Stopped),
            unattached(detached, UnattachedDisposition::Retained),
        ]
    });
    let fates: BTreeMap<_, _> = outcomes
        .iter()
        .map(|outcome| (outcome.work.id, outcome.fate))
        .collect();
    assert_eq!(
        fates,
        BTreeMap::from([
            (interrupted, Fate::Interrupted),
            (retained, Fate::Continued),
            (restarted, Fate::Restarted),
            (unrestartable, Fate::Stopped),
            (detached, Fate::Detached),
        ]),
        "a conversation whose turn simply finished had nothing in flight"
    );
    let lost: BTreeSet<_> = outcomes
        .iter()
        .filter(|outcome| outcome.lost())
        .map(|outcome| outcome.work.id)
        .collect();
    assert_eq!(
        lost,
        BTreeSet::from([interrupted, restarted, unrestartable])
    );
    let restarted = outcomes
        .iter()
        .find(|outcome| outcome.work.id == restarted)
        .unwrap();
    assert_eq!(restarted.label, "Watch CI · beta");
    assert_eq!(restarted.work.tasks[0].id, "child-thread");
    assert_eq!(restarted.work.tasks[0].kind, TaskKind::Subagent);
    assert_eq!(restarted.work.tasks[0].name, "Worker");
    let interrupted = outcomes
        .iter()
        .find(|outcome| outcome.work.id == interrupted)
        .unwrap();
    assert!(interrupted.work.turn);
    assert_eq!(interrupted.work.tasks[0].id, "toolu_agent");
}

#[test]
fn an_update_that_stopped_the_service_ended_every_conversations_work() {
    use super::super::in_flight::Fate;
    let mut source = fixture();
    let working = add_chat(&mut source, impact::Disposition::Blocked, true);
    let mut survivors = Survivors::default();
    census_in_flight(&mut survivors, &source, &[(working, running_turn())]);
    survivors.service_stopped = true;
    let outcomes = survivors.in_flight_outcomes(|| unreachable!("no restore ran"));
    assert_eq!(outcomes.len(), 1);
    assert_eq!(outcomes[0].fate, Fate::Ended);
    assert!(outcomes[0].lost());
}

#[test]
fn an_interruption_is_recorded_even_when_the_update_went_no_further() {
    use super::super::in_flight::Fate;
    let (mut source, interrupted) = interrupt_fixture();
    let retained = add_chat(&mut source, impact::Disposition::Continues, true);
    let daemon = source.preview.daemon.clone().unwrap();
    let mut survivors = Survivors::default();
    survivors.record_interrupt_requests(&source.preview, &daemon);
    survivors.record_settled_interruptions(&source.preview, &daemon, &[]);
    census_in_flight(
        &mut survivors,
        &source,
        &[
            (interrupted, crate::chat::Snapshot::default()),
            (retained, running_turn()),
        ],
    );
    // Preparation was refused and the stop review cancelled: the source kept
    // running everything but the turn the update interrupted.
    let fates: BTreeMap<_, _> = survivors
        .in_flight_outcomes(|| unreachable!("nothing was restored"))
        .into_iter()
        .map(|outcome| (outcome.work.id, outcome.fate))
        .collect();
    assert_eq!(
        fates,
        BTreeMap::from([
            (interrupted, Fate::Interrupted),
            (retained, Fate::Continued)
        ])
    );
}

#[test]
fn an_interruption_is_recorded_when_the_update_failed_before_its_census() {
    use super::super::in_flight::Fate;
    let (source, interrupted) = interrupt_fixture();
    let daemon = source.preview.daemon.clone().unwrap();
    let mut survivors = Survivors::default();
    survivors.record_interrupt_requests(&source.preview, &daemon);
    survivors.record_settled_interruptions(&source.preview, &daemon, &[]);
    let outcomes = survivors.in_flight_outcomes(|| unreachable!("nothing was restored"));
    assert_eq!(outcomes.len(), 1);
    assert_eq!(outcomes[0].work.id, interrupted);
    assert!(outcomes[0].work.turn);
    assert_eq!(outcomes[0].fate, Fate::Interrupted);
    assert!(!outcomes[0].label.is_empty());
}

#[test]
fn fates_follow_what_was_prepared_and_restored() {
    use super::super::in_flight::Fate;
    let mut source = fixture();
    let paused = add_chat(&mut source, impact::Disposition::Continues, true);
    let picker = add_chat(&mut source, impact::Disposition::ResumePicker, true);
    let later = add_chat(&mut source, impact::Disposition::Continues, true);
    let mut survivors = Survivors::default();
    census_in_flight(
        &mut survivors,
        &source,
        &[
            (paused, running_turn()),
            (picker, running_turn()),
            (later, background_agent()),
        ],
    );
    // The source prepared after a later review found the conversation's
    // provider could no longer be kept.
    let mut prepared = source.preview.daemon.clone().unwrap();
    prepared
        .sessions
        .iter_mut()
        .find(|session| session.id == later)
        .unwrap()
        .disposition = impact::Disposition::Resumes;
    survivors.prepared_source = Some(PreparationEvidence {
        daemon: prepared.clone(),
        census: Default::default(),
    });
    survivors.record_prepared(&source.preview, &prepared);
    survivors.successor_serving = true;
    survivors.recovery_outcome = Some(crate::upgrade::recovery::RecoveryOutcome {
        paused_chats: vec![paused],
        ..Default::default()
    });
    let fates: BTreeMap<_, _> = survivors
        .in_flight_outcomes(Vec::new)
        .into_iter()
        .map(|outcome| (outcome.work.id, outcome.fate))
        .collect();
    assert_eq!(
        fates,
        BTreeMap::from([
            (paused, Fate::Stopped),
            (picker, Fate::Stopped),
            (later, Fate::Restarted),
        ])
    );
}

/// Interrupting turns moves the source's inventory generation, so a census
/// listing that straddles a move is read again rather than refusing the
/// update after its turns were stopped (#5767).
#[test]
fn a_census_listing_that_straddles_an_inventory_change_is_read_again() {
    let mut generation = 0;
    let mut reads = 0;
    let listed = super::within_one_generation(|| {
        reads += 1;
        let before = generation;
        if reads < 3 {
            generation += 1;
        }
        Ok((before, reads, generation))
    })
    .unwrap();
    assert_eq!((listed, reads), (3, 3));
}

/// A source whose inventory keeps changing is read a bounded number of
/// times, then the update says so.
#[test]
fn a_census_gives_up_on_an_inventory_that_keeps_changing() {
    let mut reads = 0;
    let error = super::within_one_generation(|| {
        reads += 1;
        Ok((reads, (), reads + 1))
    })
    .unwrap_err();
    assert_eq!(reads, u64::from(super::CENSUS_ATTEMPTS));
    assert!(error.to_string().contains("kept changing"), "{error}");
}
