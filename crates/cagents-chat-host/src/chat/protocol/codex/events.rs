use super::*;

impl Codex {
    /// Sends queued report reads while few are out and the conversation's
    /// own requests have room; the rest go as replies free a place.
    pub(super) fn send_report_reads(&mut self, step: &mut Step) -> Result<(), String> {
        let mut out = self
            .pending
            .values()
            .filter(|pending| matches!(pending, Pending::Reports { .. }))
            .count();
        while out < reports::MAX_READS
            && self.pending.len() < MAX_PENDING / 2
            && let Some(read) = self.reports.next_read()
        {
            self.call(
                step,
                "thread/turns/list",
                read.params,
                Pending::Reports {
                    child: read.child,
                    pages: read.pages,
                },
            )?;
            out += 1;
        }
        Ok(())
    }

    pub(super) fn publish_compaction(&mut self, step: &mut Step) {
        if let Some(compaction) = &mut self.tracked_compaction
            && compaction.acknowledged
            && let Some(outcome) = compaction.outcome.take()
        {
            if compaction.report {
                step.compaction = Some(outcome);
            }
            self.tracked_compaction = None;
        }
    }

    pub(super) fn complete_compaction_turn(
        &mut self,
        turn_id: &str,
        turn: &Value,
        step: &mut Step,
    ) {
        use crate::agent_execution::CompactionOutcome::{Completed, Failed, Unconfirmed};
        let Some(compaction) = &mut self.tracked_compaction else {
            return;
        };
        if compaction.turn.as_deref() != Some(turn_id) || compaction.outcome.is_some() {
            return;
        }
        for item in turn["items"].as_array().into_iter().flatten() {
            compaction.compacted |= item["type"] == "contextCompaction";
            compaction.user_input |= item["type"] == "userMessage";
        }
        if compaction.user_input || !(compaction.started || compaction.compacted) {
            // This can be an earlier queued turn that Codex interrupted for
            // compaction. Keep the fence so a later request cannot claim
            // the actual compaction turn even if it chooses to retry.
            compaction.uncertain = true;
            compaction.turn = None;
            compaction.started = false;
            compaction.compacted = false;
            compaction.user_input = false;
            if std::mem::take(&mut compaction.report) {
                step.compaction = Some(Unconfirmed(
                    "Codex did not identify the observed turn as the requested compaction".into(),
                ));
            }
            return;
        }
        compaction.outcome = Some(match turn["status"].as_str() {
            Some("completed") if compaction.compacted => Completed,
            Some("failed") => Failed(
                turn["error"]["message"]
                    .as_str()
                    .unwrap_or("Codex compaction failed")
                    .into(),
            ),
            Some("interrupted") => Failed("Codex compaction was interrupted".into()),
            _ => Unconfirmed("Codex did not confirm compaction on the requested turn".into()),
        });
        self.publish_compaction(step);
    }

    /// Whether a `turn/start` this thread sent is still unanswered.
    pub(super) fn starting_turn(&self) -> bool {
        self.pending
            .values()
            .any(|pending| matches!(pending, Pending::Turn { .. }))
    }

    pub(super) fn receive_frame(&mut self, mut frame: Value) -> Result<Step, String> {
        let mut step = Step::default();
        if !frame.is_object() {
            return Err("Codex sent a non-object JSON-RPC frame".into());
        }
        if frame.get("method").is_some() && frame.get("id").is_some() {
            self.request(frame, &mut step)?;
            return Ok(step);
        }
        if frame.get("id").is_some() {
            let id = rpc_id(&frame["id"])?;
            let pending = self
                .pending
                .remove(&id)
                .ok_or("Codex response has an unknown request ID")?;
            if let Some(error) = frame.get_mut("error") {
                plain_refusal(error);
            }
            if let Pending::IdleGoal { revision } = pending {
                self.idle_retirement.goal_api_unavailable = frame["error"]["code"] == -32601;
                if revision == self.idle_retirement.goal_revision {
                    self.idle_retirement.goal_finished = frame["result"]
                        .get("goal")
                        .is_some_and(|goal| goal.is_null() || goal["status"] == "complete");
                }
                return Ok(step);
            }
            let pending = match pending {
                Pending::BeforeResume { queue, renamed } => {
                    self.looked_before_resume(queue, renamed, &frame, &mut step)?;
                    return Ok(step);
                }
                Pending::Goal(request) => {
                    self.goal_answered(request, &frame, &mut step)?;
                    return Ok(step);
                }
                Pending::GoalModel => {
                    self.goal_model_answered(&frame, &mut step);
                    return Ok(step);
                }
                Pending::GoalStop {
                    turn,
                    next_turn,
                    until,
                } => {
                    // Once given up, the turn that runs can be the reader's,
                    // and they were told that the goal may go on.
                    if until.is_some() {
                        self.goal_stop_answered(turn.as_deref(), next_turn, &frame, &mut step)?;
                    }
                    return Ok(step);
                }
                Pending::GoalOn => {
                    self.goal_on_answered(&frame, &mut step);
                    return Ok(step);
                }
                Pending::GoalRest => {
                    self.goal_rest_answered(&frame, &mut step);
                    return Ok(step);
                }
                // Its report counted already.
                Pending::ReportedMode => return Ok(step),
                pending => pending,
            };
            if matches!(pending, Pending::RetiredChild) {
                return Ok(step);
            }
            if let Pending::Reports { child, pages } = pending {
                if frame.get("error").is_some() {
                    self.reports.failed(&child);
                    return Ok(step);
                }
                step.events.extend(self.reports.read(&child, pages, &frame));
                return Ok(step);
            }
            if let Pending::ChildRpc {
                child: id,
                original_id,
            } = &pending
            {
                let mut response = frame;
                response["id"] = original_id.clone();
                if let Some(child) = self.children.get_mut(id) {
                    let content = child.receive(response)?;
                    self.child_step(id, content, &mut step)?;
                }
                if self
                    .children
                    .get(id)
                    .is_some_and(|child| !child.history_loading)
                {
                    for buffered in self.child_buffer.remove(id).unwrap_or_default().frames {
                        let content = self.children.get_mut(id).unwrap().receive(buffered)?;
                        self.child_step(id, content, &mut step)?;
                    }
                }
                return Ok(step);
            }
            if matches!(pending, Pending::History { .. }) {
                self.history_loading = false;
            }
            // The composer that wrote the message waits for this answer.
            let prompt = matches!(
                pending,
                Pending::Turn { .. } | Pending::Steer | Pending::QueueAdd(_)
            )
            .then(|| string(&frame, "id").map(str::to_owned))
            .transpose()?;
            let releases_reservation =
                matches!(pending, Pending::Turn { .. }) && self.activity.is_busy();
            if releases_reservation {
                self.activity.set_reserved(false);
            }
            if let Some(error) = frame.get("error") {
                if let Some(request) = frame["id"].as_str() {
                    self.submissions.turned_down(request);
                }
                // The courier delivers it after the turn instead; the
                // conversation has nothing to show for it.
                if let Pending::CourierSteer { turn } = pending {
                    // Codex refuses a steer for the rest of a turn it cannot
                    // be steered in (a review, a compaction, another output
                    // schema), so that turn is not asked again. An app-server
                    // overloaded for the moment asks to be retried.
                    let refused_turn =
                        (error["code"].as_i64() != Some(SERVER_OVERLOADED)).then_some(turn);
                    self.courier.reject(
                        crate::chat::runtime::Rejection::Refused(
                            error["message"]
                                .as_str()
                                .unwrap_or("Codex refused the steer")
                                .to_owned(),
                        ),
                        refused_turn,
                    );
                    return Ok(step);
                }
                if let Pending::BranchBefore(stage) = pending {
                    self.branch_refused(stage, error, &mut step);
                    return Ok(step);
                }
                if matches!(pending, Pending::Compact) {
                    self.compaction.clear_requested();
                    if matches!(self.held_stop_target, Some(HeldStopTarget::Compact { .. })) {
                        self.drop_held_stop(true, &mut step);
                    }
                    if self
                        .tracked_compaction
                        .take()
                        .is_some_and(|compaction| compaction.report)
                    {
                        step.compaction = Some(crate::agent_execution::CompactionOutcome::Failed(
                            error["message"]
                                .as_str()
                                .unwrap_or("Codex refused compaction")
                                .into(),
                        ));
                    }
                }
                if let Pending::LoginRecovery {
                    failure, revision, ..
                } = &pending
                {
                    if *revision == self.lifecycle_revision && !self.activity.is_busy() {
                        step.events.push(Event::LoginVerificationFailed {
                            failure: failure.clone(),
                            detail: format!(
                                "Sign-in verification failed: {}",
                                error["message"]
                                    .as_str()
                                    .unwrap_or("Codex account/read failed")
                            ),
                        });
                    }
                    return Ok(step);
                }
                if let Pending::Attach { renamed, .. } = &pending
                    && let Some(refusal) = error["message"].as_str()
                    && crate::project_trust::CodexFallback::applies_to(refusal)
                    && let Some(fallback) = self.without_project.take()
                {
                    // Nothing started, so what the person sent still waits
                    // for the thread.
                    let (trust, notice) = fallback.without_project(refusal);
                    self.trust_project(trust);
                    self.project_notices.push(notice);
                    self.attach(renamed.clone(), &mut step)?;
                    return Ok(step);
                }
                if let Pending::Attach { renamed, .. } = &pending
                    && on_failure::is_refused(error)
                    && self.leave_on_failure()
                {
                    self.attach(renamed.clone(), &mut step)?;
                    return Ok(step);
                }
                if matches!(pending, Pending::History { .. }) {
                    self.finish_history(&mut step)?;
                    if matches!(self.held_stop_target, Some(HeldStopTarget::History))
                        && !self.history_can_name_turn()
                    {
                        self.drop_held_stop(true, &mut step);
                    }
                }
                if let Pending::ChildResume(id) = &pending {
                    let message = error["message"]
                        .as_str()
                        .unwrap_or("Unknown provider error");
                    self.child_read_failed(id, message, &mut step)?;
                    return Ok(step);
                }
                if let Pending::ChildUnsubscribe(id) = &pending {
                    tracing::debug!(%id, error = %error, "Codex could not unsubscribe a retired child");
                    return Ok(step);
                }
                if let Pending::SideQuestion { id, turn } = &pending {
                    let reason = if error["code"].as_i64() == Some(-32601) {
                        self.samples_unsupported = true;
                        step.events.push(Event::Capabilities(self.capabilities()));
                        CODEX_SAMPLES_UNSUPPORTED.to_owned()
                    } else {
                        match error["message"].as_str().map(str::trim) {
                            Some(message) if !message.is_empty() => side_failure(message),
                            _ => chat::SideQuestion::refused(crate::agent::Provider::Codex, ""),
                        }
                    };
                    let moved = reason == SIDE_TURN_MOVED;
                    step.events.push(Event::SideAnswer(chat::SideAnswer::failed(
                        id.clone(),
                        reason,
                    )));
                    // Turns ran that this adapter never saw, so the next
                    // question needs the thread's own newest turn. Reading it
                    // is a courtesy to that question: one that can't be read
                    // now leaves this answer and the conversation as they are.
                    if moved && let Err(error) = self.reread_side_source(turn, &mut step) {
                        tracing::debug!(
                            error,
                            "Codex thread reread after a stale side question failed"
                        );
                    }
                    return Ok(step);
                }
                if matches!(pending, Pending::SideSource { .. }) {
                    return Ok(step);
                }
                if let Pending::Interrupt(turn) = &pending {
                    let cleared = self.interrupted_turn.as_deref() == Some(turn.as_str());
                    if cleared {
                        self.interrupted_turn = None;
                    }
                    if self.closing && self.turn() != Some(turn.as_str()) {
                        // The turn ended by itself first, and closing interrupts
                        // one that follows it. After a Stop, one that follows can
                        // run on, so the reader is told.
                        tracing::debug!(%error, "Codex had ended the turn to interrupt");
                        if cleared {
                            self.publish_stop_cleared(&mut step);
                        }
                        return Ok(step);
                    }
                    if cleared {
                        self.publish_stop_cleared(&mut step);
                    }
                }
                if matches!(pending, Pending::TurnModel { .. }) {
                    // The choice still waits for the next turn, as shown.
                    tracing::debug!(%error, "Codex keeps the running turn's model");
                    return Ok(step);
                }
                if matches!(pending, Pending::Terminals) {
                    self.terminals_listed(None, &mut step)?;
                    return Ok(step);
                }
                if matches!(pending, Pending::StopTerminal { .. }) {
                    let reason = if error["code"].as_i64() == Some(-32601) {
                        "This version of Codex can't stop one command"
                    } else {
                        error["message"].as_str().unwrap_or("Codex gave no reason")
                    };
                    let request = string(&frame, "id")?.to_owned();
                    self.terminal_stopped(request, Err(reason.into()), &mut step)?;
                    return Ok(step);
                }
                if matches!(pending, Pending::Prediction) {
                    if error["code"].as_i64() == Some(-32601) {
                        self.predictions_unsupported = true;
                    }
                    // Predictions are optional. Failure cannot affect chat.
                    return Ok(step);
                }
                // A server without the read compacts where its model's
                // default says, which the usage reading still gives.
                if matches!(pending, Pending::Config) {
                    self.confirmed_policy.config_unread(error);
                    self.open_with_config(&mut step)?;
                    return Ok(step);
                }
                if matches!(pending, Pending::Profile) {
                    self.profile_refused(error, &mut step);
                    return Ok(step);
                }
                // The fork opens without, which is told with it.
                if let Pending::ForkMode { id } = &pending {
                    self.fork_mode_answered(id, false, &mut step);
                    return Ok(step);
                }
                if let Pending::ForkGoal { id } = &pending {
                    self.fork_goal_answered(id, None, &mut step);
                    return Ok(step);
                }
                if let Pending::ForkFrees { id, frees } = &pending {
                    self.fork_freed(id, *frees, Some(error), &mut step);
                    return Ok(step);
                }
                if self.unarchives_for(&pending, error, &mut step)? {
                    return Ok(step);
                }
                if let Pending::PermissionMode { mode, .. } = &pending {
                    if mode_switch::gives_full_access(mode)
                        && !self.pending.values().any(|pending| {
                            matches!(pending, Pending::PermissionMode { mode, .. } if mode_switch::gives_full_access(mode))
                        })
                    {
                        self.confirmed_policy.full_access_refused();
                    }
                    self.ahead_refused(mode);
                    self.tell_refused_mode(mode, error, &mut step);
                    self.settle_refused();
                    self.mode_refused(&mut step);
                }
                if matches!(pending, Pending::ChildList { .. }) {
                    return Ok(step);
                }
                if matches!(pending, Pending::QueueList(_)) {
                    self.queue_unlisted(&mut step)?;
                }
                if matches!(pending, Pending::QueueList(_))
                    && error["code"].as_i64() == Some(-32601)
                {
                    self.queue_available = false;
                    self.queue_listing.clear();
                    step.events.push(Event::QueueChanged(Vec::new()));
                    step.events.push(Event::Capabilities(self.capabilities()));
                    return Ok(step);
                }
                // A server too old to keep a queue left nothing in it, nor is
                // there anything of a thread that has no record.
                if matches!(pending, Pending::LeftQueue)
                    && (confirmed::keeps_no_queue(error) || resume_settings::has_no_record(error))
                {
                    self.empty_left_queue(&json!({"data":[]}), &mut step)?;
                    return Ok(step);
                }
                if matches!(
                    pending,
                    Pending::LeftGoal { .. } | Pending::LeftGoalPause { .. }
                ) && (goal::leaves_none(error)
                        // An ordinary opening goes on as it would without
                        // the read.
                        || matches!(pending, Pending::LeftGoal { .. }) && self.restore.is_none())
                {
                    let unread =
                        !goal::leaves_none(error) && !resume_settings::has_no_record(error);
                    self.attach_without_goal(unread, &mut step)?;
                    return Ok(step);
                }
                if matches!(pending, Pending::Skills) {
                    // An app-server without a skills catalog answers with an
                    // error, and a composer that offers no completions is not
                    // worth putting a failure in the transcript over.
                    self.finish_setup(&mut step);
                    return Ok(step);
                }
                if matches!(pending, Pending::Models) && !self.listing.is_empty() {
                    // The pages that did arrive are all the listing there
                    // will be.
                    self.models = std::mem::take(&mut self.listing);
                    self.model_events(&mut step);
                }
                if matches!(pending, Pending::QueueStart { .. })
                    && matches!(
                        &self.held_stop_target,
                        Some(HeldStopTarget::QueueStart { request: Some(held_id) }) if *held_id == id
                    )
                {
                    self.drop_held_stop(true, &mut step);
                }
                if let Pending::QueueStart {
                    auto_id: Some(queued_id),
                    ..
                } = &pending
                    && error["code"] == -32600
                {
                    // Codex went on to its queue first, so the message has its
                    // turn already. What else was written may still wait.
                    if error["message"] == format!("queued submission not found: {queued_id}") {
                        self.read_queue(&mut step)?;
                        return Ok(step);
                    }
                    // Another turn began first, and the queue goes after it.
                    if error["message"] == "thread already has an active or pending turn" {
                        return Ok(step);
                    }
                }
                if let Pending::QueueDelete { id, .. } = &pending {
                    let unsupported = error["code"].as_i64() == Some(-32601);
                    // Whatever the queue holds now, this entry was not taken
                    // out of it by the request.
                    step.events.push(Event::QueueRemoval(chat::QueueRemoval {
                        id: id.clone(),
                        removed: false,
                    }));
                    if unsupported {
                        self.queue_delete_unsupported = true;
                        step.events.push(Event::Capabilities(self.capabilities()));
                    }
                    self.read_queue(&mut step)?;
                    // That answers the reader's take-back or removal, which
                    // says so where it was asked; the conversation did
                    // nothing wrong.
                    return Ok(step);
                }
                // The actor marks a submitted prompt busy before the server
                // acknowledges it. A rejected start has no turn/completed
                // notification to release that optimistic state. Only repair
                // the lifecycle this request observed: a newer genuine turn
                // must retain its own activity and waiting state.
                let dropped_turn_stop = matches!(pending, Pending::Turn { .. })
                    && matches!(self.held_stop_target, Some(HeldStopTarget::Turn))
                    && self.held_stop == HeldStop::Waiting;
                if dropped_turn_stop {
                    self.held_stop = HeldStop::Dropped;
                    self.held_stop_target = None;
                }
                if let Pending::Turn {
                    notification_revision,
                    ..
                } = &pending
                    && *notification_revision != self.notification_revision
                {
                    // A rejected old start cannot replace a newer turn's
                    // error. Its exact managed execution is handled below.
                    step.suppress_current_notification = true;
                }
                if let Pending::Turn { revision, .. } = &pending
                    && *revision == self.lifecycle_revision
                {
                    self.activity.end_turn();
                    self.history_turn = None;
                    step.events.push(Event::Waiting(false));
                    // The message got no turn, and its failure is still how
                    // the conversation's latest exchange ended.
                    if !step.suppress_current_notification {
                        step.events.push(Event::TurnAdopted);
                        TurnBoundary::Settled.publish(&mut step.events);
                        TurnBoundary::Finished {
                            key: frame["id"].as_str().map(|id| format!("codex-request:{id}")),
                            outcome: crate::notifications::Kind::Failed,
                        }
                        .publish(&mut step.events);
                    }
                    step.events.push(Event::Status {
                        busy: false,
                        detail: chat::TURN_FAILED.into(),
                    });
                } else if dropped_turn_stop {
                    self.publish_stop_cleared(&mut step);
                }
                if matches!(pending, Pending::Unloaded) && resume_settings::has_no_record(error) {
                    self.show_unsaved(&mut step)?;
                    return Ok(step);
                }
                let attaches = matches!(pending, Pending::Attach { .. });
                if attaches && self.unloaded && self.thread.is_none() {
                    self.start_refused(error, &mut step);
                    return Ok(step);
                }
                let lists_queue = matches!(pending, Pending::LeftQueue);
                let nothing = if lists_queue {
                    resume_settings::queue_has_no_record(error)
                } else {
                    error["code"] == -32600 && resume_settings::has_no_record(error)
                };
                if self.opening.is_some()
                    && self.thread.is_some()
                    && (lists_queue
                        || attaches && (nothing || resume_settings::refuses_settings(error)))
                {
                    self.open_after(error, nothing, &mut step)?;
                    return Ok(step);
                }
                if matches!(pending, Pending::LeftGoalPause { .. })
                    && self.goes_on_unpaused(&mut step)?
                {
                    return Ok(step);
                }
                let fatal = matches!(
                    pending,
                    Pending::Initialize
                        | Pending::LeftQueue
                        | Pending::LeftQueueDelete
                        | Pending::Unloaded
                        | Pending::LeftGoal { .. }
                        | Pending::LeftGoalPause { .. }
                        | Pending::Attach { .. }
                        | Pending::Unarchive(_)
                        | Pending::Limits
                );
                let message = format!(
                    "{}{}",
                    if matches!(pending, Pending::StopChild(_)) {
                        "Codex could not stop the subagent: "
                    } else {
                        crate::chat::CODEX_REFUSED_PREFIX
                    },
                    error["message"]
                        .as_str()
                        .map(str::to_owned)
                        .unwrap_or_else(|| error.to_string())
                );
                let message = match pending {
                    Pending::Attach { .. } if self.restore.is_some() => {
                        self.goals.with_resting(confirmed::resume_refused(&message))
                    }
                    Pending::Attach { .. } | Pending::Unarchive(_) | Pending::Limits => {
                        self.goals.with_resting(message)
                    }
                    Pending::LeftGoal { .. } | Pending::LeftGoalPause { .. } => {
                        self.goal_not_paused(&message)
                    }
                    _ => message,
                };
                if let Some(request) = prompt {
                    step.prompt_acknowledgement = Some(PromptAcknowledgement::Settled {
                        request,
                        result: Err(message.clone()),
                    });
                }
                if fatal && matches!(self.held_stop_target, Some(HeldStopTarget::Startup)) {
                    self.drop_held_stop(true, &mut step);
                }
                step.events
                    .push(if matches!(pending, Pending::History { .. }) {
                        Event::HistoryError(message)
                    } else {
                        Event::Error { message, fatal }
                    });
                if self.execution.meta().is_some_and(|execution| {
                    frame["id"].as_str() == Some(execution.request.as_str())
                }) {
                    let execution = self.execution.take().unwrap();
                    execution_end(execution.run, crate::notifications::Kind::Failed, &mut step);
                }
                if releases_reservation {
                    self.publish_released_start(&mut step);
                }
                // What was queued behind it waits for it no longer.
                if matches!(pending, Pending::Turn { .. }) {
                    self.read_stopped_queue(&mut step);
                }
                return Ok(step);
            }
            let result = frame
                .get("result")
                .ok_or("Codex RPC response is missing result/error")?;
            match pending {
                Pending::IdleGoal { .. }
                | Pending::BeforeResume { .. }
                | Pending::Goal(_)
                | Pending::GoalModel
                | Pending::GoalStop { .. }
                | Pending::GoalOn
                | Pending::GoalRest
                | Pending::ReportedMode => {
                    unreachable!("handled before provider outcomes")
                }
                Pending::LoginRecovery {
                    failure,
                    expected,
                    revision,
                } => {
                    if revision != self.lifecycle_revision || self.activity.is_busy() {
                        return Ok(step);
                    }
                    let Ok(identity) = crate::account::codex::parse_account(result) else {
                        step.events.push(Event::LoginVerificationFailed {failure, detail: "Codex sign-in is still unavailable; finish signing in before resuming".into()});
                        return Ok(step);
                    };
                    if !crate::account::codex::on_a_plan(result) {
                        step.events.push(Event::LoginVerificationFailed {failure, detail: "Codex now uses an API key or cloud login. Start a new chat to use it.".into()});
                        return Ok(step);
                    }
                    if identity.email.is_none()
                        || expected
                            .as_ref()
                            .is_some_and(|expected| !expected.same_login(&identity))
                    {
                        step.events.push(Event::LoginVerificationFailed {failure, detail: "Codex signed in to a different or unverifiable account; open Accounts to resolve the login identity".into()});
                        return Ok(step);
                    }
                    step.events.push(Event::LoginRecovered { failure });
                }
                Pending::Initialize => {
                    if let Some(retained) = &self.retained_identity {
                        if result["codexHome"].as_str() != Some(retained.reported_home.as_str()) {
                            return Err("Retained Codex server changed its account identity".into());
                        }
                    } else {
                        crate::agent::observe::socket::verify_account(result, &self.expected_home)?;
                    }
                    let user_agent = result
                        .get("userAgent")
                        .and_then(Value::as_str)
                        .filter(|value| !value.is_empty() && value.len() <= 1024);
                    let identity = user_agent.map(|user_agent| ServerIdentity {
                        user_agent: user_agent.to_owned(),
                        canonical_home: self.expected_home.clone(),
                        reported_home: result["codexHome"]
                            .as_str()
                            .expect("account identity was verified above")
                            .to_owned(),
                    });
                    self.server_identity = match &self.retained_identity {
                        // The holder goes on by the identity it confirmed, and
                        // refuses any other. It can be of an earlier version.
                        Some(retained) => {
                            if !identity.is_some_and(|identity| identity.is_same_server(retained)) {
                                return Err("Retained Codex server identity changed".into());
                            }
                            Some(retained.clone())
                        }
                        None => identity,
                    };
                    step.writes
                        .push(json!({"method":"initialized","params":{}}));
                    if self.restore.is_some() {
                        self.list_left_queue(&mut step)?;
                    } else if self.thread.is_some()
                        && (self.retained_identity.is_none() || self.goals.was_paused_here())
                    {
                        self.read_left_goal(&mut step)?;
                    } else {
                        self.attach_thread(&mut step)?;
                    }
                }
                Pending::LeftQueue => self.empty_left_queue(result, &mut step)?,
                Pending::LeftGoal { .. } => self.left_goal_read(result, &mut step)?,
                Pending::LeftGoalPause { .. } => self.left_goal_paused(result, &mut step)?,
                Pending::LeftQueueDelete => {
                    if !self
                        .pending
                        .values()
                        .any(|pending| matches!(pending, Pending::LeftQueueDelete))
                    {
                        self.list_left_queue(&mut step)?;
                    }
                }
                Pending::Attach {
                    renamed,
                    source_order,
                } => {
                    let thread = &result["thread"];
                    let id = string(thread, "id")?;
                    if self.thread.as_ref().is_some_and(|expected| expected != id) {
                        return Err(
                            "Codex resumed a different thread; refusing conversation takeover"
                                .into(),
                        );
                    }
                    let asked = match self.restore.take() {
                        Some(restore) => {
                            restore
                                .check(result)
                                .map_err(|message| self.goals.with_resting(message))?;
                            Some(restore.settings)
                        }
                        None => self.opening.take(),
                    };
                    self.confirmed_policy.attached(result);
                    let fresh = self.thread.is_none();
                    if fresh {
                        self.cursor = None;
                        self.history_initialized = false;
                        self.received_live_plan = false;
                        self.goals.fresh();
                    }
                    self.thread = Some(id.into());
                    self.renumbers_items = renumbers_items(thread);
                    self.attached = true;
                    // From here on only the person archives it.
                    self.unarchives = false;
                    self.direct_input = thread["canAcceptDirectInput"].as_bool() == Some(true);
                    self.idle_retirement.launch_approval = result["approvalPolicy"].clone();
                    self.idle_retirement.launch_sandbox = result["sandbox"].clone();
                    self.idle_retirement.launch_tier = result["serviceTier"].clone();
                    self.selected = result["model"].as_str().map(str::to_owned);
                    self.effective_model = self.selected.clone();
                    self.service_tier = service_tier(&result["serviceTier"]);
                    self.service_tier_revision = self.service_tier_revision.saturating_add(1);
                    self.reasoning = result["reasoningEffort"].as_str().map(str::to_owned);
                    self.effective_reasoning = self.reasoning.clone();
                    self.model_turn = None;
                    self.running_model = self.effective_model.clone();
                    self.running_reasoning = self.effective_reasoning.clone();
                    self.observe_scalar_busy(thread["status"]["type"] == "active");
                    // Its turn began before this connection joined it.
                    if thread["status"]["type"] == "active" {
                        self.opening_warnings = false;
                    }
                    let mode = asked
                        .as_ref()
                        .and_then(|asked| self.check_settings(asked, result, &mut step));
                    let shown = self.mode_opened_in(asked.as_ref(), result, mode.is_some());
                    self.mode_attached(shown, &mut step);
                    self.go_on_with(mode.as_deref(), &mut step);
                    step.events
                        .push(Event::Waiting(waiting_on_user(&thread["status"])));
                    let cleared = matches!(renamed, Some(None));
                    let title = match renamed {
                        Some(title) => {
                            self.name_revision = self.name_revision.wrapping_add(1);
                            title
                        }
                        None => thread_name(&thread["name"]),
                    };
                    step.events.push(Event::Session {
                        id: id.into(),
                        title,
                    });
                    if fresh {
                        step.events.push(Event::OpeningHistoryComplete);
                    }
                    if cleared {
                        step.events
                            .push(Event::ProviderTitleCleared { id: id.into() });
                    }
                    let commands = self.direct_input.then(chat::draft_commands::codex_goal);
                    step.events
                        .push(Event::Commands(commands.into_iter().collect()));
                    self.model_events(&mut step);
                    self.listing_generation += 1;
                    self.await_given_children();
                    self.list_children(&mut step, None, 0, Vec::new())?;
                    let mut resumed_interrupted = false;
                    if result["initialTurnsPage"].is_object() {
                        let turn = self.page(&result["initialTurnsPage"], &mut step, false)?;
                        self.observe_latest_turn_page(&result["initialTurnsPage"], source_order);
                        // As a stop seen here, it left the queue where it was.
                        if result["initialTurnsPage"]["data"][0]["status"] == "interrupted" {
                            self.stop_queue();
                            resumed_interrupted = !self.activity.is_busy();
                        }
                        if self.activity.is_busy() && self.turn().is_none() {
                            self.history_turn = turn;
                        }
                        // Only the initial coherent attach response may bind
                        // an active history turn. Later pages are display data.
                        if self.lifecycle_revision == 0
                            && self.notification_revision == 0
                            && self.turn_boundary.current().is_none()
                            && let Some(id) = self.history_turn.take()
                        {
                            self.adopt_turn(id, &mut step);
                        }
                    } else if self.history_loading {
                        // Asked for while the thread was only shown.
                        self.history_refresh = true;
                    } else {
                        self.history(&mut step, None)?;
                    }
                    if matches!(self.held_stop_target, Some(HeldStopTarget::Startup)) {
                        if let Some(turn) = self.turn().map(str::to_owned) {
                            self.send_held_stop(turn, &mut step)?;
                        } else if self.history_can_name_turn() {
                            self.held_stop_target = Some(HeldStopTarget::History);
                        } else {
                            self.held_stop = HeldStop::Dropped;
                            self.held_stop_target = None;
                            self.interrupted = InterruptedTurn::Ended;
                        }
                    }
                    let detail = if resumed_interrupted {
                        chat::TURN_INTERRUPTED
                    } else {
                        "Connected to Codex"
                    };
                    step.events
                        .push(self.status_event(self.activity.is_busy(), detail.into()));
                    self.tell_unconfirmed(&mut step);
                    if !fresh && self.terminals.joined_server {
                        self.list_terminals(&mut step)?;
                    }
                    let notices = self.project_notices.drain(..).map(Event::Item);
                    step.events.extend(notices);
                    let looser = self.looser_than_limits(result, !fresh);
                    // A server that was kept had its chat say so before.
                    let kept = self
                        .trust
                        .as_ref()
                        .filter(|_| !fresh && self.retained_identity.is_none())
                        .and_then(|trust| kept_from_project(trust, result, &looser));
                    step.events.extend(kept.map(Event::Item));
                    // The person can have chosen more, and a mode on its way is
                    // within them.
                    let looser = if self.chose_permissions || mode.is_some() {
                        serde_json::Map::new()
                    } else {
                        looser
                    };
                    // The policy may be one the configuration asks for.
                    let policy = &result["approvalPolicy"];
                    let asks_less = asked.is_none()
                        && self.start["approvalPolicy"] == APPROVALS[0]
                        && policy.is_string()
                        && policy != APPROVALS[0];
                    if fresh && (asks_less || !looser.is_empty()) {
                        // It was asked for them, so asking again won't help.
                        step.events
                            .push(Event::Item(crate::project_trust::limits_not_taken()));
                    } else if !looser.is_empty() {
                        self.hold_to_limits(id, looser, &mut step)?;
                    }
                    self.finish_setup(&mut step);
                }
                Pending::Config => {
                    let config = &result["config"];
                    let trusts_project = self.trusts_project();
                    self.confirmed_policy.config_read(result, trusts_project);
                    self.find_profile(config);
                    self.open_with_config(&mut step)?;
                    let token_budget = &config["features"]["token_budget"];
                    self.context_config = ContextConfig {
                        // A limit scoped to what grows after the carried
                        // prefix doesn't bound the whole context the reading
                        // reports, so only the window's own point applies.
                        auto_compact: config["model_auto_compact_token_limit"]
                            .as_u64()
                            .filter(|limit| *limit > 0)
                            .filter(|_| {
                                config["model_auto_compact_token_limit_scope"]
                                    .as_str()
                                    .is_none_or(|scope| scope == "total")
                            }),
                        window: config["model_context_window"]
                            .as_u64()
                            .filter(|window| *window > 0),
                        post_turn_percent: config["model_post_turn_compact_threshold_percent"]
                            .as_u64()
                            .filter(|percent| (1..=100).contains(percent))
                            // Token-budget mode uses its own rollover policy.
                            // Model and account activation are resolved
                            // internally by Codex.
                            .filter(|_| token_budget != true && token_budget["enabled"] != true)
                            .and_then(|percent| u8::try_from(percent).ok()),
                    };
                    if let Some(usage) = &mut self.usage {
                        let compact_limit = self.context_config.compact_limit(usage.context_limit);
                        if usage.compact_limit != compact_limit {
                            usage.compact_limit = compact_limit;
                            step.events.push(Event::Usage(usage.clone()));
                        }
                    }
                }
                Pending::Models => {
                    for value in array(result, "data")? {
                        let model = Model::from_codex(value).ok_or_else(|| {
                            "Unsupported Codex frame: missing string model".to_owned()
                        })?;
                        let id = model.id.clone();
                        if let Some(effort) = value["defaultReasoningEffort"].as_str() {
                            self.default_reasoning.insert(id.clone(), effort.to_owned());
                        } else {
                            self.default_reasoning.remove(&id);
                        }
                        let tiers = value["serviceTiers"].as_array();
                        let fast = if let Some(tiers) = tiers {
                            tiers
                                .iter()
                                .any(|tier| service_tier(&tier["id"]).as_deref() == Some("fast"))
                        } else {
                            value["additionalSpeedTiers"]
                                .as_array()
                                .is_some_and(|tiers| {
                                    tiers.iter().any(|tier| tier.as_str() == Some("fast"))
                                })
                        };
                        if fast {
                            self.fast_models.insert(id.clone());
                        } else {
                            self.fast_models.remove(&id);
                        }
                        if let Some(existing) = self.listing.iter_mut().find(|m| m.id == id) {
                            *existing = model;
                        } else {
                            self.listing.push(model);
                        }
                        if self.listing.len() > MAX_MODELS {
                            return Err("Codex model catalog exceeds native client bound".into());
                        }
                        self.modalities.insert(
                            id,
                            value["inputModalities"]
                                .as_array()
                                .map(|m| {
                                    m.iter()
                                        .filter_map(Value::as_str)
                                        .map(str::to_owned)
                                        .collect()
                                })
                                .unwrap_or_else(|| vec!["text".into(), "image".into()]),
                        );
                    }
                    if let Some(cursor) = result["nextCursor"].as_str() {
                        self.call(
                            &mut step,
                            "model/list",
                            json!({"limit":100,"cursor":cursor}),
                            Pending::Models,
                        )?;
                    } else {
                        self.models = std::mem::take(&mut self.listing);
                        self.fast_models
                            .retain(|id| self.models.iter().any(|model| &model.id == id));
                        self.model_events(&mut step);
                    }
                }
                Pending::Skills => {
                    struct ListedSkill<'a> {
                        skill: Skill,
                        path: Option<String>,
                        identity: Option<PathBuf>,
                        scope: &'a str,
                    }
                    // Each skill with the path it is at and the scope that
                    // owns it, which tell apart two skills sharing a name.
                    let mut catalog: Vec<ListedSkill<'_>> = Vec::new();
                    // The cap has to stop the outer walk as well: a catalog
                    // split across many directories would otherwise add one
                    // more skill per directory after the cap was reached.
                    'catalog: for entry in result["data"].as_array().into_iter().flatten() {
                        for value in entry["skills"].as_array().into_iter().flatten() {
                            if catalog.len() >= MAX_SKILLS {
                                break 'catalog;
                            }
                            let Some(name) = value["name"].as_str().filter(|n| !n.is_empty())
                            else {
                                continue;
                            };
                            // A name is a file name in the working tree, so it
                            // is as much provider-controlled text as the
                            // description and is bounded the same way.
                            let name = name.chars().take(MAX_SKILL_NAME).collect::<String>();
                            let path = value["path"].as_str().map(str::to_owned);
                            // Codex can list one skill through both a
                            // symlinked skill directory and its target. Keep
                            // the original path for the typed input, but use
                            // the resolved path to identify the same file.
                            let identity = path.as_ref().map(|path| {
                                std::fs::canonicalize(path).unwrap_or_else(|_| PathBuf::from(path))
                            });
                            // List a physical skill once even if several
                            // searched directories reach it.
                            if value["enabled"].as_bool() == Some(false)
                                || catalog.iter().any(|known| {
                                    known.skill.name == name
                                        && (known.identity.as_ref() == identity.as_ref()
                                            || path.is_none())
                                })
                            {
                                continue;
                            }
                            // The short description is the one written for a
                            // picker; the long one is written for the model
                            // and runs to paragraphs.
                            let description = value["interface"]["shortDescription"]
                                .as_str()
                                .or_else(|| value["shortDescription"].as_str())
                                .or_else(|| value["description"].as_str())
                                .unwrap_or_default();
                            catalog.push(ListedSkill {
                                skill: Skill {
                                    description: description
                                        .lines()
                                        .next()
                                        .unwrap_or_default()
                                        .chars()
                                        .take(160)
                                        .collect(),
                                    // Codex acts on a skill the message names
                                    // with a leading dollar sign. It has no
                                    // command for one, so there is nothing to
                                    // dispatch.
                                    invocation: format!("${name}"),
                                    name,
                                },
                                path,
                                identity,
                                scope: value["scope"].as_str().unwrap_or_default(),
                            });
                        }
                    }
                    // A name two skills share loads neither, so each is named
                    // by a link to its own file instead, which Codex reads
                    // too, and its scope says which one it is.
                    let shared = |name: &str| {
                        catalog
                            .iter()
                            .filter(|listed| listed.skill.name == name)
                            .nth(1)
                            .is_some()
                    };
                    let skills = catalog
                        .iter()
                        .map(|listed| {
                            let skill = &listed.skill;
                            let scope = listed.scope;
                            match &listed.path {
                                Some(path) if shared(&skill.name) && !path.contains(')') => Skill {
                                    invocation: format!("[${}]({path})", skill.name),
                                    description: {
                                        let same_scope = catalog
                                            .iter()
                                            .filter(|other| {
                                                other.skill.name == skill.name
                                                    && other.scope == scope
                                            })
                                            .nth(1)
                                            .is_some();
                                        let source = (scope.is_empty() || same_scope).then(|| {
                                            skill_source(
                                                path,
                                                catalog
                                                    .iter()
                                                    .filter(|other| other.skill.name == skill.name)
                                                    .filter_map(|other| other.path.as_deref())
                                                    .filter(|other_path| {
                                                        *other_path != path.as_str()
                                                    }),
                                            )
                                        });
                                        [
                                            (!scope.is_empty()).then_some(scope),
                                            source.as_deref(),
                                            Some(skill.description.as_str()),
                                        ]
                                        .into_iter()
                                        .flatten()
                                        .filter(|part| !part.is_empty())
                                        .collect::<Vec<_>>()
                                        .join(" · ")
                                    },
                                    name: skill.name.clone(),
                                },
                                _ => skill.clone(),
                            }
                        })
                        .collect();
                    self.skill_paths = catalog
                        .into_iter()
                        .filter_map(|listed| Some((listed.skill.name, listed.path?)))
                        .collect();
                    step.events.push(Event::Skills(skills));
                    self.finish_setup(&mut step);
                    if std::mem::take(&mut self.skills_stale) {
                        self.skills(&mut step)?;
                    }
                }
                Pending::History {
                    earlier,
                    source_order,
                    initial_notification_binding,
                    adoption_binding,
                } => {
                    let turn = self.page(result, &mut step, earlier)?;
                    let compact_in_progress = (!earlier
                        && matches!(self.held_stop_target, Some(HeldStopTarget::Compact { .. })))
                    .then(|| turn.clone())
                    .flatten();
                    if !earlier {
                        self.observe_latest_turn_page(result, source_order);
                    }
                    if !earlier
                        && !self.starting_turn()
                        && adoption_binding
                            == Some((self.lifecycle_revision, self.notification_revision))
                        && self.activity.is_busy()
                        && self.turn().is_none()
                    {
                        self.history_turn = turn;
                    }
                    if initial_notification_binding
                        == Some((self.lifecycle_revision, self.notification_revision))
                        && self.turn_boundary.current().is_none()
                        && self.activity.is_busy()
                        && let Some(id) = self.history_turn.take()
                    {
                        self.adopt_turn(id, &mut step);
                    }
                    if !earlier
                        && !self.is_child
                        && !self.activity.is_busy()
                        && !self.starting_turn()
                        && initial_notification_binding
                            == Some((self.lifecycle_revision, self.notification_revision))
                        && result["data"][0]["status"] == "interrupted"
                    {
                        self.stop_queue();
                        step.events
                            .push(self.status_event(false, chat::TURN_INTERRUPTED.into()));
                    }
                    self.finish_history(&mut step)?;
                    if matches!(self.held_stop_target, Some(HeldStopTarget::History)) {
                        if let Some(turn_id) = self.turn().map(str::to_owned) {
                            self.send_held_stop(turn_id, &mut step)?;
                        } else if !self.history_can_name_turn() {
                            self.drop_held_stop(true, &mut step);
                        }
                    } else if !earlier
                        && let Some(HeldStopTarget::Compact { previous_turn }) =
                            self.held_stop_target.clone()
                        && self
                            .compaction
                            .requested()
                            .is_some_and(|requested| source_order > *requested)
                    {
                        if let Some(turn_id) = compact_in_progress
                            .or_else(|| self.turn().map(str::to_owned))
                            .filter(|turn_id| previous_turn.as_deref() != Some(turn_id.as_str()))
                        {
                            self.compaction.clear_requested();
                            self.send_held_stop(turn_id, &mut step)?;
                        } else if let Some(newest) = result["data"].get(0)
                            && let Some(newest_id) = newest["id"].as_str()
                            && previous_turn.as_deref() != Some(newest_id)
                            && newest["status"].as_str() != Some("inProgress")
                        {
                            self.compaction.clear_requested();
                            self.drop_held_stop(true, &mut step);
                        }
                    }
                }
                Pending::FastMode {
                    enabled,
                    revision,
                    model,
                    reasoning,
                } => {
                    // A settings notification can confirm or supersede this
                    // request before its acknowledgement arrives.
                    if revision == self.service_tier_revision {
                        self.service_tier = enabled.then(|| "fast".into());
                        if model.is_some() {
                            self.effective_model = model;
                            self.effective_reasoning = reasoning;
                            if !self.activity.is_busy() {
                                self.model_turn = None;
                                self.running_model = self.effective_model.clone();
                                self.running_reasoning = self.effective_reasoning.clone();
                                self.active_model_event(&mut step);
                            }
                        }
                        self.service_tier_revision = self.service_tier_revision.saturating_add(1);
                        self.fast_mode_event(&mut step);
                        step.events.push(Event::Capabilities(self.capabilities()));
                    }
                }
                Pending::Turn {
                    revision,
                    notification_revision,
                    model,
                    reasoning,
                    tier,
                    mut early,
                    terminal_ids_overflowed,
                } => {
                    self.materialized = true;
                    let id = string(&result["turn"], "id")?;
                    self.message_taken(string(&frame, "id")?, Some(id), &mut step)?;
                    self.turn_taken_up(&frame["id"]);
                    let owns_current = notification_revision == self.notification_revision
                        || self.turn_boundary.current() == Some(id);
                    let early_completion = early.remove(id);
                    let seen = self.turn_boundary.last_started() == Some(id)
                        || early_completion
                            .as_ref()
                            .is_some_and(|early| early.terminal_observed);
                    self.named_turn = (!seen).then(|| (id.to_owned(), std::time::Instant::now()));
                    if !seen {
                        self.submissions.await_start(id);
                    }
                    // Only this answer binds the held Stop to our submitted
                    // request. A shared connection can announce another
                    // client's start before the answer names our turn. The
                    // ACK reports InProgress even if completion arrived first.
                    let mut dropped_held_stop = false;
                    if self.held_stop == HeldStop::Waiting
                        && matches!(self.held_stop_target, Some(HeldStopTarget::Turn))
                    {
                        if terminal_ids_overflowed
                            || early_completion
                                .as_ref()
                                .is_some_and(|early| early.terminal_observed)
                        {
                            self.held_stop = HeldStop::Dropped;
                            self.held_stop_target = None;
                            self.interrupted = InterruptedTurn::Ended;
                            dropped_held_stop = true;
                        } else {
                            self.send_held_stop(id.to_owned(), &mut step)?;
                        }
                    }
                    // An active-status update may announce newer work before
                    // its turn ID arrives. The old request's correlation alone
                    // cannot assign that lifecycle to its acknowledged turn.
                    let owns_lifecycle = owns_current
                        && (revision == self.lifecycle_revision
                            || self.turn_boundary.current() == Some(id)
                            // Scalar idle can follow this early completion.
                            // It announces no newer work to protect from replay.
                            || (!self.activity.is_busy()
                                && !early_completion.as_ref().is_some_and(|entry| entry.superseded)));
                    // Not replayed below, it still says what became of what
                    // the person sent.
                    if !owns_lifecycle
                        && let Some(early) = &early_completion
                        && early.terminal_observed
                    {
                        let stopped = early
                            .completed
                            .as_ref()
                            .is_some_and(|completed| completed.turn["status"] == "interrupted");
                        self.messages_turn_ended(id, stopped, false, &mut step)?;
                    }
                    let early_completion = early_completion.filter(|_| owns_lifecycle);
                    // A completion can beat its ACK too. Confirming that
                    // exact last turn fills its model without reviving work.
                    let owns_model = owns_lifecycle
                        || (self.ready && self.attached && self.model_turn.as_deref() == Some(id));
                    if owns_model {
                        self.running_model = model.clone().or_else(|| self.effective_model.clone());
                        self.running_reasoning = reasoning;
                        self.bind_model_turn(id);
                        self.active_model_event(&mut step);
                    }
                    // Even a late reply identifies its turn. Remember it so
                    // a delayed start cannot replace a newer turn's status.
                    self.remember_model_turn(id);
                    // A page can overtake the start; the items follow it.
                    self.live_turns.insert(id.to_owned());
                    self.remember_turn_pricing(id, model, tier);
                    // Notifications can finish this turn or start another before
                    // its RPC reply. An acknowledgement only fills missing state.
                    let announced_start = owns_lifecycle && self.observe_turn_start(id, &mut step);
                    if announced_start {
                        self.latest_turn = Some(id.into());
                        self.latest_turn_evidence = self.next_id;
                    }
                    if owns_lifecycle && (announced_start || revision == self.lifecycle_revision) {
                        self.subagent_status = Some(ToolStatus::Running);
                        step.events.push(Event::Waiting(false));
                        step.events.push(self.status_event(true, String::new()));
                    }
                    let execution_completion = if let Some(execution) = self.execution.meta_mut()
                        && frame["id"].as_str() == Some(execution.request.as_str())
                    {
                        let turn = string(&result["turn"], "id")?.to_owned();
                        execution.turn = Some(turn.clone());
                        let completed = execution
                            .early
                            .remove(&turn)
                            .map(|completed| completed.turn);
                        execution.early.clear();
                        completed
                    } else {
                        None
                    };
                    if let Some(early) = early_completion {
                        if !early.preview_transferred {
                            // The start this reply announces belongs to the
                            // context streamed before it; it must not reset it.
                            step.notification_preview = Some(if announced_start {
                                early.preview.at_observed_start()
                            } else {
                                early.preview
                            });
                        }
                        if let Some(completed) = early.completed {
                            // Preserve the original final frame's context, rather
                            // than sampling whatever the actor currently shows.
                            let mut replay = json!({
                                "method":"turn/completed",
                                "params":{"threadId":self.thread},
                            });
                            replay["params"]["turn"] = completed.turn;
                            let completion = self.receive(replay)?;
                            step.events.extend(completion.events);
                            step.writes.extend(completion.writes);
                        }
                    } else if !owns_lifecycle {
                        step.suppress_current_notification = true;
                    }
                    if let Some(completed) = execution_completion
                        && self.execution.is_active()
                    {
                        // The replay above normally settles the exact managed
                        // execution too. Otherwise retain its outcome without
                        // changing a newer conversation lifecycle.
                        self.finish_execution(&completed, &mut step, true)?;
                        if !self.activity.is_busy() {
                            step.events.push(Event::Status {
                                busy: false,
                                detail: turn_detail(&completed["status"]),
                            });
                        }
                    }
                    if dropped_held_stop
                        && !step
                            .events
                            .iter()
                            .any(|event| matches!(event, Event::Status { .. }))
                    {
                        self.publish_stop_cleared(&mut step);
                    }
                }
                // The one visible effect of compaction is the context figure,
                // and no notification announces that it has moved, so the
                // acknowledgement re-reads the thread the way a refresh does.
                // Without this the reader pressed a control and the gauge it
                // exists to move kept its old reading until some later frame
                // happened to carry a new one.
                Pending::Compact => {
                    if let Some(compaction) = &mut self.tracked_compaction {
                        compaction.acknowledged = true;
                        if self.compaction_attribution_lost {
                            compaction.outcome = Some(crate::agent_execution::CompactionOutcome::Unconfirmed(
                                "Codex cannot identify this compaction after an earlier unconfirmed attempt".into(),
                            ));
                        }
                        self.publish_compaction(&mut step);
                    }
                    self.reread(&mut step)?;
                }
                Pending::QueueAdd(_) => self.read_queue(&mut step)?,
                Pending::QueueStart {
                    early_completed,
                    terminal_ids_overflowed,
                    saw_start,
                    saw_completion,
                    ..
                } => {
                    self.turn_taken_up(&frame["id"]);
                    let named_turn = result["turn"]["id"]
                        .as_str()
                        .filter(|turn| !turn.is_empty())
                        .map(str::to_owned);
                    if named_turn.is_none() && !saw_start && !saw_completion {
                        self.queue_starting = true;
                    }
                    if matches!(
                        &self.held_stop_target,
                        Some(HeldStopTarget::QueueStart { request: Some(held_id) }) if *held_id == id
                    ) {
                        if let Some(turn_id) = named_turn {
                            if terminal_ids_overflowed || early_completed.contains(&turn_id) {
                                self.drop_held_stop(true, &mut step);
                            } else {
                                self.send_held_stop(turn_id, &mut step)?;
                            }
                        } else if saw_completion || terminal_ids_overflowed {
                            self.drop_held_stop(true, &mut step);
                        } else if let Some(turn_id) = self.turn().map(str::to_owned) {
                            self.send_held_stop(turn_id, &mut step)?;
                        } else {
                            self.held_stop_target =
                                Some(HeldStopTarget::QueueStart { request: None });
                            self.publish_stopping(&mut step);
                        }
                    }
                    self.read_queue(&mut step)?;
                }
                Pending::QueueDelete { id, .. } => {
                    self.submissions.removed(&id);
                    step.events.push(Event::QueueRemoval(chat::QueueRemoval {
                        id,
                        removed: true,
                    }));
                    self.read_queue(&mut step)?;
                }
                Pending::Fork => self.fork_made(result, &mut step)?,
                Pending::ForkMode { id } => self.fork_mode_answered(&id, true, &mut step),
                Pending::ForkGoal { id } => {
                    self.fork_goal_answered(&id, Some(&result["goal"]), &mut step);
                }
                Pending::ForkFrees { id, frees } => {
                    self.fork_freed(&id, frees, None, &mut step);
                }
                Pending::Unarchive(asked) => self.open_unarchived(*asked, &mut step)?,
                Pending::BranchBefore(stage) => self.branch_answered(stage, result, &mut step),
                Pending::ChildList { generation, .. } if generation != self.listing_generation => {}
                Pending::ChildList {
                    listed, deferred, ..
                } => {
                    let page = result["data"]
                        .as_array()
                        .into_iter()
                        .flatten()
                        .take(32)
                        .cloned()
                        .collect::<Vec<_>>();
                    let listed = listed + page.len();
                    let mut remaining = page.iter().chain(&deferred).collect::<Vec<_>>();
                    while !remaining.is_empty() {
                        let before = remaining.len();
                        let mut deferred = Vec::new();
                        for thread in remaining {
                            // An exact ID can confirm that a turn with extra
                            // access may still run, even if this row does not
                            // establish enough lineage to subscribe to it.
                            let running =
                                agent_status(&thread["status"]) == Some(ToolStatus::Running);
                            if running && let Some(id) = thread["id"].as_str() {
                                self.child_reported_running(id);
                            }
                            // Older servers can ignore an unknown list filter.
                            // Require explicit lineage before subscribing or routing
                            // approvals from an account-wide result.
                            let Some(parent) = thread["parentThreadId"].as_str() else {
                                continue;
                            };
                            let unloaded = self.listed_unloaded.contains_key(parent)
                                || self.retired_children.iter().any(|child| child == parent);
                            let parent_deleted = self.is_deleted_child(parent);
                            if self.thread.as_deref() != Some(parent)
                                && !self.children.contains_key(parent)
                                && !unloaded
                                && !parent_deleted
                            {
                                deferred.push(thread);
                                continue;
                            }
                            if let Some(id) = thread["id"].as_str()
                                && valid_child_id(id)
                                && self.thread.as_deref() != Some(id)
                                && !self.is_deleted_child(id)
                            {
                                if parent_deleted
                                    || self
                                        .unconfirmed_child_deletions
                                        .iter()
                                        .any(|deleted| deleted == id)
                                {
                                    self.discover_child_as(
                                        id,
                                        thread,
                                        ChildName::Listed,
                                        false,
                                        false,
                                        &mut step,
                                    )?;
                                    continue;
                                }
                                // Newest first, so the live children are the
                                // newest: one past them is published unread,
                                // rather than evicting a newer one, unless it
                                // is still running and a settled one can make
                                // room. A child of an unread one is unread
                                // too: Codex reads it only through its loaded
                                // parent.
                                // The listing may have been taken before a
                                // live notification that renamed the child.
                                let load = self.children.contains_key(id)
                                    || !unloaded
                                        && !self
                                            .listed_unloaded
                                            .get(id)
                                            .is_some_and(UnloadedChild::active)
                                        && (self.children.len() < MAX_LIVE_CHILDREN || running);
                                self.discover_child_as(
                                    id,
                                    thread,
                                    ChildName::Listed,
                                    false,
                                    load,
                                    &mut step,
                                )?;
                            }
                        }
                        if deferred.len() == before {
                            remaining = deferred;
                            break;
                        }
                        remaining = deferred;
                    }
                    let full_page = result["data"]
                        .as_array()
                        .is_some_and(|data| page.len() == data.len());
                    if !full_page || result["nextCursor"].is_null() {
                        self.finish_child_listing(full_page);
                    }
                    // Newest first: a nested child can come a page before
                    // the child that started it.
                    if let Some(cursor) = result["nextCursor"].as_str()
                        && !page.is_empty()
                        && listed < MAX_LISTED_CHILDREN
                    {
                        let deferred = remaining.into_iter().cloned().collect();
                        self.list_children(&mut step, Some(cursor.into()), listed, deferred)?;
                    } else if !remaining.is_empty() {
                        tracing::debug!(
                            threads = remaining.len(),
                            "Codex listed subagent threads whose parent the listing never named"
                        );
                    }
                }
                Pending::ChildResume(id) => {
                    let exact = result["thread"]["id"].as_str() == Some(id.as_str());
                    if exact {
                        if !self.remember_child_parent(
                            &id,
                            parent_thread(&result["thread"]),
                            &mut step,
                        ) {
                            return Ok(step);
                        }
                        self.read_child_name(&id, &result["thread"], &mut step);
                        self.check_child(&id, result, &mut step);
                        if let Some(child) = self.children.get_mut(&id) {
                            child.joined_turn_under_way(result);
                        }
                        let looser = self.looser_than_limits(result, true);
                        if !self.chose_permissions && !looser.is_empty() {
                            self.hold_to_limits(&id, looser, &mut step)?;
                        }
                    }
                    self.resume_waiting_children(&id, &mut step)?;
                    // Overflow abandons only hydration, retaining live content.
                    if !self.child_buffer.contains_key(&id) {
                        return Ok(step);
                    }
                    if !exact {
                        return Err("Codex returned a different child thread".into());
                    }
                    if let Some(child) = self.children.get_mut(&id) {
                        let mut content = Step::default();
                        child.selected = result["model"]
                            .as_str()
                            .filter(|model| !model.is_empty())
                            .map(str::to_owned)
                            .or_else(|| child.selected.clone());
                        child.thread_state(&result["thread"], true, true, &mut content)?;
                        child.ready = true;
                        child.materialized = true;
                        child.renumbers_items = renumbers_items(&result["thread"]);
                        if result["initialTurnsPage"].is_object() {
                            let turn =
                                child.page(&result["initialTurnsPage"], &mut content, false)?;
                            if child.activity.is_busy() && child.turn().is_none() {
                                child.history_turn = turn;
                            }
                            // This is the child's coherent initial attachment;
                            // buffered live frames have not been replayed yet.
                            // Later history pages remain presentation only.
                            if child.notification_revision == 0
                                && child.turn_boundary.current().is_none()
                                && child.activity.is_busy()
                                && let Some(id) = child.history_turn.take()
                            {
                                child.adopt_turn(id, &mut step);
                            }
                        } else {
                            let mut history = Vec::new();
                            for turn in result["thread"]["turns"].as_array().into_iter().flatten() {
                                // A turn still under way leaves its work running.
                                let done = turn["status"] != "inProgress";
                                let first = history.len();
                                for value in turn["items"].as_array().into_iter().flatten() {
                                    if child.repeats_spawn(string(turn, "id")?, value) {
                                        continue;
                                    }
                                    history.extend(parse_item(value, done, string(turn, "id")?)?);
                                }
                                if done {
                                    date_turn(&mut history[first..], turn);
                                }
                            }
                            content.events.push(Event::History {
                                items: history,
                                has_earlier: false,
                                unfetched: None,
                            });
                            child.child_history_outcome(
                                result["thread"]["turns"]
                                    .as_array()
                                    .and_then(|turns| turns.last()),
                                &mut content,
                            );
                            if result["thread"]["turns"]
                                .as_array()
                                .is_none_or(Vec::is_empty)
                            {
                                child.history(&mut content, None)?;
                            }
                        }
                        self.child_step(&id, content, &mut step)?;
                    }
                    let buffered = if self
                        .children
                        .get(&id)
                        .is_some_and(|child| child.history_loading)
                    {
                        Vec::new()
                    } else {
                        self.child_buffer.remove(&id).unwrap_or_default().frames
                    };
                    for frame in buffered {
                        if let Some(child) = self.children.get_mut(&id) {
                            let content = child.receive(frame)?;
                            self.child_step(&id, content, &mut step)?;
                        }
                    }
                    self.child_access_read(&id, &result["thread"]["status"]);
                }
                Pending::QueueList(_) => {
                    if let Err(message) = self.queue_page(result, &mut step) {
                        self.queue_listing.clear();
                        self.queue_unlisted(&mut step)?;
                        step.events.push(Event::Error {
                            message,
                            fatal: false,
                        });
                    }
                }
                Pending::ChildRpc { .. } | Pending::RetiredChild | Pending::Reports { .. } => {
                    unreachable!("handled above")
                }
                // The child's own turn completion reports how it ended.
                Pending::ChildUnsubscribe(_) | Pending::StopChild(_) | Pending::Prediction => {}
                Pending::Terminals => self.terminals_listed(Some(result), &mut step)?,
                Pending::StopTerminal { item, .. } => {
                    let ended = if result["terminated"] == true {
                        self.keep_stopped(item);
                        Ok(())
                    } else {
                        Err(chat::TASK_NOT_RUNNING.into())
                    };
                    let request = string(&frame, "id")?.to_owned();
                    self.terminal_stopped(request, ended, &mut step)?;
                }
                Pending::SideQuestion { id, .. } => {
                    let answer = match result["text"].as_str().map(str::trim) {
                        Some(text) if !text.is_empty() => chat::SideAnswer::answered(id, text),
                        // Codex gives no text when the model reached for a
                        // tool, which a side question cannot use.
                        _ => chat::SideAnswer::failed(
                            id,
                            "Codex tried to use a tool instead of answering. Side questions can't use tools, so try asking another way.",
                        ),
                    };
                    step.events.push(Event::SideAnswer(answer));
                }
                Pending::SideSource { source_order, .. } => {
                    self.observe_latest_turn_page(result, source_order)
                }
                Pending::ReadThread {
                    name_revision,
                    activity_revision,
                } => {
                    if result["thread"].is_object() {
                        let read_activity = activity_revision
                            == (self.lifecycle_revision, self.notification_revision);
                        self.thread_state(
                            &result["thread"],
                            name_revision == self.name_revision,
                            read_activity,
                            &mut step,
                        )?;
                        if read_activity {
                            self.advance_history_binding(activity_revision);
                        }
                    }
                }
                Pending::Unloaded => self.show_unloaded(result, &mut step)?,
                Pending::Limits => self.finish_setup(&mut step),
                Pending::PermissionMode {
                    mode,
                    beyond_limits,
                } => {
                    self.chose_permissions = beyond_limits;
                    // An earlier change's reply says nothing of a later one.
                    if !self
                        .pending
                        .values()
                        .any(|pending| matches!(pending, Pending::PermissionMode { .. }))
                    {
                        self.confirmed_policy.accepted();
                        self.settle_answered();
                    }
                    // The report may have come first. With another choice
                    // still unreported, the mode shown may not be the last.
                    if self.mode_unreported.is_some() || self.reported_mode() != Some(mode.as_str())
                    {
                        self.mode_unreported = Some((mode, std::time::Instant::now()));
                    }
                }
                Pending::Other => {
                    if result["thread"].is_object() {
                        // This reply was not a fenced read of thread activity.
                        self.thread_state(&result["thread"], true, false, &mut step)?;
                    }
                }
                Pending::CourierSteer { .. } | Pending::Steer => {
                    self.message_taken(string(&frame, "id")?, None, &mut step)?;
                }
                // Codex reports whether it took the profile.
                Pending::Interrupt(_) | Pending::Profile => {}
                Pending::TurnModel {
                    turn,
                    model,
                    reasoning,
                } => {
                    // Otherwise the turn ended before the choice reached it.
                    if result["status"] == "applied" {
                        self.running_model_changed(&turn, model, reasoning, &mut step);
                    }
                }
            }
            if let Some(request) = prompt {
                step.prompt_acknowledgement = Some(PromptAcknowledgement::Settled {
                    request,
                    result: Ok(()),
                });
            }
            if releases_reservation {
                self.publish_released_start(&mut step);
            }
            return Ok(step);
        }
        let method = string(&frame, "method")?;
        let params = &frame["params"];
        let thread = params["threadId"]
            .as_str()
            .or_else(|| params["thread"]["id"].as_str());
        let child = thread.filter(|id| Some(*id) != self.thread.as_deref());
        if let Some(id) = child {
            self.observe_given_child(id, method, params);
        }
        if method == "thread/started" {
            let metadata = &params["thread"];
            let parent = parent_thread(metadata);
            if let (Some(parent), Some(id)) = (parent, thread) {
                let load =
                    self.thread.as_deref() == Some(parent) || self.children.contains_key(parent);
                if load
                    || self.listed_unloaded.contains_key(parent)
                    || self.is_deleted_child(parent)
                {
                    self.discover_child_as(
                        id,
                        metadata,
                        ChildName::Current,
                        false,
                        load,
                        &mut step,
                    )?;
                    // Discovery already consumed this metadata. Replaying its
                    // initial active state after hydration could revive a
                    // child that finished while the read was pending.
                    return Ok(step);
                }
            }
        }
        if let Some(id) = child {
            if method == "thread/deleted" {
                // The app-server is shared. A deletion alone does not
                // establish that a thread belongs to this conversation.
                if valid_child_id(id) && !self.is_deleted_child(id) {
                    if self.children.contains_key(id)
                        || self.listed_unloaded.contains_key(id)
                        || self.child_names.contains_key(id)
                        || self.child_lineage.contains_key(id)
                        || self
                            .children
                            .values()
                            .any(|child| child.parent_child.as_deref() == Some(id))
                        || self
                            .child_lineage
                            .values()
                            .any(|known| known.parent.as_deref() == Some(id))
                    {
                        self.retire_child_tree(id, method, &mut step);
                    } else {
                        Self::remember_deletion(&mut self.unconfirmed_child_deletions, id);
                    }
                }
                return Ok(step);
            }
            if method == "thread/closed" {
                self.clear_child_requests(|thread| thread == id, &mut step);
            }
            if self.children.contains_key(id) {
                if method == "serverRequest/resolved" {
                    let request_id = rpc_id(&params["requestId"])?;
                    if self.requests.get(&request_id).is_some_and(|request| {
                        request.frame["params"]["threadId"].as_str() == Some(id)
                    }) {
                        self.requests.remove(&request_id);
                        step.events.push(Event::RequestResolved { id: request_id });
                    }
                    return Ok(step);
                }
                if params["item"]["type"] == "collabAgentToolCall" {
                    self.discover_collab_children(&params["item"], id, &mut step)?;
                }
                if params["item"]["type"] == "subAgentActivity"
                    && matches!(method, "item/started" | "item/completed")
                {
                    self.discover_activity_child(
                        &params["item"],
                        id,
                        ChildName::Current,
                        false,
                        &mut step,
                    )?;
                }
                if let Some(buffer) = self.child_buffer.get_mut(id) {
                    // The page being read can hold this turn too. These
                    // frames follow the page and show all of it.
                    if method == "turn/started"
                        && let Some(turn) = params["turn"]["id"].as_str()
                        && let Some(child) = self.children.get_mut(id)
                    {
                        child.live_turns.insert(turn.to_owned());
                    }
                    if let Some(encoded_bytes) = buffer.encoded_bytes_after(&frame) {
                        buffer.frames.push(frame);
                        buffer.encoded_bytes = encoded_bytes;
                        return Ok(step);
                    }
                    for buffered in self.child_buffer.remove(id).unwrap_or_default().frames {
                        let content = self.children.get_mut(id).unwrap().receive(buffered)?;
                        self.child_step(id, content, &mut step)?;
                    }
                }
                if let Some(child) = self.children.get_mut(id) {
                    let id = id.to_owned();
                    let content = child.receive(frame)?;
                    self.child_step(&id, content, &mut step)?;
                }
            } else {
                self.observe_unloaded_activity(id, method, params, &mut step);
            }
            return Ok(step);
        }
        let notification_frame_turn = params["turnId"]
            .as_str()
            .or_else(|| params["turn"]["id"].as_str());
        // The error that ended this turn came before the completion that says so.
        let completes_errored = method == "turn/completed"
            && notification_frame_turn.is_some()
            && self.turn_boundary.errored() == notification_frame_turn;
        if method != "turn/started"
            && !completes_errored
            && notification_frame_turn
                .is_some_and(|turn| self.turn_boundary.current() != Some(turn))
        {
            step.suppress_current_notification = true;
        }
        match method {
            "thread/started" => {
                if self.ready {
                    self.thread_state(&params["thread"], self.name_revision == 0, true, &mut step)?;
                }
            }
            "thread/status/changed" if thread.is_some() => {
                let was_busy = self.activity.is_busy();
                let previous_binding = (self.lifecycle_revision, self.notification_revision);
                if self.observe_thread_status(&params["status"], &mut step) {
                    if was_busy {
                        self.advance_history_binding(previous_binding);
                    }
                    step.events.push(Event::Waiting(self.subagent_waiting));
                    step.events.push(
                        self.status_event(self.activity.is_busy(), self.subagent_detail.clone()),
                    );
                }
            }
            "thread/prediction/updated" => {
                if !self.activity.is_busy()
                    && params["sourceTurnId"].as_str() == self.suggestion_turn.as_deref()
                    && self.suggestion_turn.is_some()
                {
                    self.suggestion_turn = None;
                    if params["result"]["type"] == "completed"
                        && let Some(text) = params["result"]["text"].as_str()
                        && chat::PromptSuggestion::valid_text(text)
                    {
                        step.events.push(Event::PromptSuggestion {
                            session_id: self.thread.clone().unwrap(),
                            source: string(params, "sourceTurnId")?.into(),
                            text: text.into(),
                        });
                    }
                }
            }
            "thread/name/updated" => {
                if let Some(id) = params["threadId"].as_str()
                    && self.thread.as_deref() == Some(id)
                {
                    let title = thread_name(&params["threadName"]);
                    let cleared = params.get("threadName").is_some_and(Value::is_null);
                    let changed = title.is_some() || cleared;
                    if self.attached || self.is_child {
                        if changed {
                            self.name_revision = self.name_revision.wrapping_add(1);
                        }
                        step.events.push(if cleared {
                            Event::ProviderTitleCleared { id: id.into() }
                        } else {
                            Event::Session {
                                id: id.into(),
                                title,
                            }
                        });
                    } else if changed
                        && let Some(renamed) =
                            self.pending.values_mut().find_map(|pending| match pending {
                                Pending::Attach { renamed, .. }
                                | Pending::BeforeResume { renamed, .. } => Some(renamed),
                                _ => None,
                            })
                    {
                        *renamed = Some(title);
                    }
                }
            }
            "thread/goal/updated" | "thread/goal/cleared"
                if self.thread.is_some() && thread == self.thread.as_deref() =>
            {
                self.idle_retirement.goal_revision =
                    self.idle_retirement.goal_revision.wrapping_add(1);
                self.idle_retirement.goal_finished =
                    method == "thread/goal/cleared" || params["goal"]["status"] == "complete";
                self.goal_reported(&params["goal"], &mut step);
                self.stop_goal_once_known(true, &mut step);
            }
            "thread/settings/updated" => {
                let settings = &params["threadSettings"];
                self.confirmed_policy.updated(settings);
                if self.idle_retirement.policy_confirmed() {
                    self.idle_retirement.observe_settings(settings);
                }
                if settings.get("model").is_some() {
                    self.effective_model = settings["model"].as_str().map(str::to_owned);
                }
                if settings.get("effort").is_some() {
                    self.effective_reasoning = settings["effort"].as_str().map(str::to_owned);
                }
                if !self.activity.is_busy() {
                    self.model_turn = None;
                    self.running_model = self.effective_model.clone();
                    self.running_reasoning = self.effective_reasoning.clone();
                }
                if settings.get("serviceTier").is_some() {
                    self.service_tier = service_tier(&settings["serviceTier"]);
                    self.service_tier_revision = self.service_tier_revision.saturating_add(1);
                    self.fast_mode_event(&mut step);
                    step.events.push(Event::Capabilities(self.capabilities()));
                }
                // An update of other settings leaves the mode as it was.
                let tells = self.switch_reported(settings, &mut step);
                if tells
                    && (settings.get("approvalPolicy").is_some()
                        || settings.get("sandboxPolicy").is_some())
                {
                    let mode = (!self.confirmed_policy.on_the_way())
                        .then(|| {
                            permission_mode(&settings["approvalPolicy"], &settings["sandboxPolicy"])
                        })
                        .flatten();
                    if self.unconfirmed.is_none() || self.switches_to(mode.as_deref()) {
                        self.mode_reported(mode, &mut step);
                    }
                }
                if !self.selection_dirty {
                    self.selected = params["threadSettings"]["model"]
                        .as_str()
                        .map(str::to_owned);
                    self.reasoning = params["threadSettings"]["effort"]
                        .as_str()
                        .map(str::to_owned);
                }
                self.model_events(&mut step);
            }
            "turn/started" | "turn/completed" => {
                let Some(thread_id) = thread else {
                    step.suppress_current_notification = true;
                    return Ok(step);
                };
                let turn = &params["turn"];
                let turn_id = string(turn, "id")?;
                let named = self
                    .named_turn
                    .take_if(|(named, _)| named.as_str() == turn_id)
                    .is_some();
                let awaited = self.submissions.take_awaited_start(turn_id);
                // While another turn is current it can't take over.
                let no_current = self.turn_boundary.current().is_none();
                if method == "turn/started" {
                    self.opening_warnings = false;
                    self.live_turns.insert(turn_id.to_owned());
                    self.idle_retirement.refresh_goal();
                    let same_model_turn = self.model_turn.as_deref() == Some(turn_id);
                    // One that Codex named for a message can start only after
                    // another it began by itself; even if `named_turn` timed
                    // out or was superseded by another prompt, `submissions`
                    // still remembers that this turn's start is awaited once.
                    let answered_before = (named || awaited) && no_current;
                    if !answered_before
                        && ((self.recent_model_turns.iter().any(|id| id == turn_id)
                            && !same_model_turn)
                            || (same_model_turn
                                && (self.model_turn_settled
                                    || (!self.activity.is_busy()
                                        && self.turn_boundary.current() != Some(turn_id)))))
                    {
                        step.suppress_current_notification = true;
                        return Ok(step);
                    }
                    self.compaction.clear_requested();
                    self.queue_starting = false;
                    for pending in self.pending.values_mut() {
                        if let Pending::QueueStart { saw_start, .. } = pending {
                            *saw_start = true;
                        }
                    }
                    match &self.held_stop_target {
                        Some(
                            HeldStopTarget::Compact { .. }
                            | HeldStopTarget::QueueStart { request: None },
                        ) => {
                            self.send_held_stop(turn_id.to_owned(), &mut step)?;
                        }
                        Some(HeldStopTarget::History) => {
                            self.held_stop = HeldStop::Dropped;
                            self.held_stop_target = None;
                            self.interrupted = InterruptedTurn::Ended;
                        }
                        Some(HeldStopTarget::Startup) if self.attached => {
                            self.held_stop = HeldStop::Dropped;
                            self.held_stop_target = None;
                            self.interrupted = InterruptedTurn::Ended;
                        }
                        _ => {}
                    }
                    if thread.is_some()
                        && !self.compaction_attribution_lost
                        && let Some(compaction) = &mut self.tracked_compaction
                    {
                        compaction.turn.get_or_insert_with(|| turn_id.to_owned());
                    }
                    if !same_model_turn {
                        // A start has no request ID. An outstanding override
                        // cannot be attributed until its exact ACK arrives.
                        let awaiting_ack = self
                            .pending
                            .values()
                            .any(|pending| matches!(pending, Pending::Turn { .. }));
                        self.running_model = (!awaiting_ack)
                            .then(|| self.effective_model.clone())
                            .flatten();
                        self.running_reasoning = (!awaiting_ack)
                            .then(|| self.effective_reasoning.clone())
                            .flatten();
                        self.bind_model_turn(turn_id);
                        if awaiting_ack || answered_before {
                            self.goals.turn_prompted();
                        } else {
                            self.turn_began_by_itself(turn_id);
                        }
                        self.settle_turn_began(&mut step);
                        // Without it, a refusal asks again.
                        if self.submissions.turn_started(turn_id)
                            && let Err(error) = self.read_queue(&mut step)
                        {
                            tracing::debug!(%error, "Could not read the queue a turn may have used");
                        }
                    } else if answered_before {
                        self.goals.turn_prompted();
                        self.settle_turn_began(&mut step);
                    }
                }
                // A completed ID is current only when a start, active attach,
                // or exact accepted request reply has established ownership,
                // and nothing has begun since an error ended it.
                let current = method == "turn/started"
                    || completes_errored
                    || self.turn_boundary.current() == Some(turn_id);
                if method == "turn/completed"
                    && let Some(Pending::Turn {
                        notification_revision,
                        early,
                        terminal_ids_overflowed,
                        ..
                    }) = self
                        .pending
                        .values_mut()
                        .find(|pending| matches!(pending, Pending::Turn { .. }))
                {
                    let replay = !current && *notification_revision == self.notification_revision;
                    let limit_error = "Codex notification completion exceeded pending request correlation capacity";
                    if !early.contains_key(turn_id) && early.len() >= MAX_EARLY_TURNS {
                        if replay {
                            return Err(limit_error.into());
                        }
                        // A Stop can arrive later. Keep the loss of evidence
                        // with this request until its exact reply.
                        *terminal_ids_overflowed = true;
                    } else {
                        // Charge the ID only once its payload fits. A rejected
                        // candidate must leave room for subsequent receipts.
                        let completion = if replay {
                            let retained_bytes: usize = early
                                .iter()
                                .filter(|(id, _)| id.as_str() != turn_id)
                                .filter_map(|(_, entry)| entry.completed.as_ref())
                                .map(|completed| completed.encoded_bytes)
                                .sum();
                            let available =
                                crate::agent_execution::MAX_RESULT_BYTES - retained_bytes;
                            let encoded_bytes =
                                encoded_len(turn, available).map_err(|_| limit_error.to_owned())?;
                            Some(EarlyCompletion {
                                turn: turn.clone(),
                                encoded_bytes,
                            })
                        } else {
                            None
                        };
                        let entry = early.entry(turn_id.to_owned()).or_default();
                        entry.terminal_observed = true;
                        if let Some(completion) = completion {
                            entry.completed = Some(completion);
                        }
                    }
                }
                if !current {
                    step.suppress_current_notification = true;
                }
                if method == "turn/started" {
                    // The observed start now proves the early stream's exact
                    // owner. Transfer it once, before later live deltas, and
                    // consume the saved preview so the RPC ACK cannot rewind
                    // it. Retain any known terminal proof for that exact ACK.
                    if let Some(Pending::Turn { early, .. }) = self.pending.values_mut().find(|pending|
                        matches!(pending, Pending::Turn { notification_revision, .. } if *notification_revision == self.notification_revision))
                        && let Some(context) = early.get_mut(turn_id) {
                            step.notification_preview = Some(std::mem::take(&mut context.preview).at_observed_start());
                            context.preview_transferred = true;
                        }
                    self.notification_revision = self.notification_revision.wrapping_add(1);
                    self.suggestion_turn = None;
                    self.observe_turn_start(turn_id, &mut step);
                    step.events
                        .push(Event::PromptCache(chat::prompt_cache::Evidence::Request));
                }
                self.materialized = true;
                // A compaction the reader asked for answers no message.
                let compacts = self.tracked_compaction.as_ref().is_some_and(|compaction| {
                    compaction.turn.as_deref() == Some(turn_id) && !compaction.user_input
                });
                if method == "turn/completed" {
                    // Codex can go idle before it completes a turn, so work
                    // asked for in between is not what this one ends.
                    let earlier = self.knew_turn(turn_id);
                    for pending in self.pending.values_mut() {
                        if let Pending::QueueStart {
                            early_completed,
                            terminal_ids_overflowed,
                            saw_start,
                            saw_completion,
                            ..
                        } = pending
                        {
                            *saw_completion |= if *saw_start { current } else { !earlier };
                            if !early_completed.contains(turn_id) {
                                if early_completed.len() >= MAX_EARLY_TURNS {
                                    *terminal_ids_overflowed = true;
                                } else {
                                    early_completed.insert(turn_id.to_owned());
                                }
                            }
                        }
                    }
                    if !earlier {
                        self.compaction.clear_requested();
                        self.queue_starting = false;
                    }
                    let interrupted = self.interrupted_turn.as_deref() == Some(turn_id);
                    if interrupted {
                        self.interrupted_turn = None;
                    }
                    if matches!(&self.interrupted, InterruptedTurn::Named(turn) if turn == turn_id)
                    {
                        self.interrupted = InterruptedTurn::Ended;
                    }
                    if interrupted && !current {
                        // Its ID came from history or a queued start's reply,
                        // so nothing below ends it or what it showed.
                        self.history_turn.take_if(|turn| turn == turn_id);
                        if self.turn_boundary.current().is_none() && !self.starting_turn() {
                            self.observe_scalar_busy(false);
                        }
                        self.publish_stop_cleared(&mut step);
                    }
                    let ends_held = match &self.held_stop_target {
                        Some(
                            HeldStopTarget::History
                            | HeldStopTarget::Compact { .. }
                            | HeldStopTarget::QueueStart { request: None },
                        ) => !earlier,
                        Some(HeldStopTarget::Startup) => self.attached && !earlier,
                        _ => false,
                    };
                    if ends_held {
                        if !current && !self.starting_turn() {
                            self.observe_scalar_busy(false);
                        }
                        self.drop_held_stop(true, &mut step);
                    }
                    self.complete_compaction_turn(turn_id, turn, &mut step);
                }
                for item in turn["items"].as_array().into_iter().flatten() {
                    self.message_recorded(item);
                }
                if method == "turn/completed" {
                    let stopped = turn["status"] == "interrupted";
                    self.messages_turn_ended(turn_id, stopped, current, &mut step)?;
                }
                if method == "turn/completed" && current {
                    use crate::notifications::Kind;
                    let outcome = match turn["status"].as_str() {
                        Some("completed") => Some(Kind::Succeeded),
                        Some("failed") => Some(Kind::Failed),
                        Some("interrupted") => Some(Kind::Cancelled),
                        _ => None,
                    };
                    if let Some(outcome) = outcome {
                        TurnBoundary::Finished {
                            key: Some(format!("codex:{thread_id}:{turn_id}")),
                            outcome,
                        }
                        .publish(&mut step.events);
                    }
                }
                if method == "turn/started" {
                    let (model, _reasoning, tier) = self
                        .pending
                        .values()
                        .find_map(|pending| match pending {
                            Pending::Turn {
                                model,
                                reasoning,
                                tier,
                                ..
                            } => Some((model.clone(), reasoning.clone(), tier.clone())),
                            _ => None,
                        })
                        .unwrap_or_else(|| {
                            (
                                self.effective_model.clone(),
                                self.effective_reasoning.clone(),
                                self.service_tier.clone(),
                            )
                        });
                    self.remember_turn_pricing(turn_id, model, tier);
                    self.prediction_turn = Some(turn_id.into());
                    self.latest_turn = Some(turn_id.into());
                    self.latest_turn_evidence = self.next_id;
                }
                let prediction_turn =
                    method == "turn/completed" && self.prediction_turn.as_deref() == Some(turn_id);
                if prediction_turn {
                    self.prediction_turn = None;
                }
                if current {
                    if method == "turn/completed" {
                        self.goals.expect_turn();
                        if self.model_turn.as_deref() == Some(turn_id) {
                            self.model_turn_settled = true;
                        }
                        // The error that ended the turn settled it already.
                        if !completes_errored
                            && (!self.adopted_parent_turn() || self.activity.turn_is_busy())
                        {
                            TurnBoundary::Settled.publish(&mut step.events);
                        }
                    }
                    self.lifecycle_revision = self.lifecycle_revision.saturating_add(1);
                    if method == "turn/completed" {
                        self.activity.end_turn();
                        if let Some((_, since)) = &mut self.named_turn {
                            *since = std::time::Instant::now();
                        }
                        self.settle_mode(&mut step);
                    }
                    self.subagent_waiting = false;
                    self.subagent_detail = turn_detail(&turn["status"]);
                    self.subagent_status = if method == "turn/started" {
                        Some(ToolStatus::Running)
                    } else {
                        agent_status(&turn["status"])
                    };
                    step.events.push(Event::Waiting(false));
                    self.model_events(&mut step);
                }
                for value in array(turn, "items")? {
                    self.note_file_change(turn_id, value, &mut step);
                    let mut windows = BTreeMap::new();
                    let parsed = if self.repeats_spawn(turn_id, value) {
                        Vec::new()
                    } else {
                        parse_item_with_windows(
                            value,
                            method == "turn/completed",
                            turn_id,
                            |id, window| {
                                windows.insert(id.to_owned(), window);
                            },
                        )?
                    };
                    for item in parsed {
                        if method == "turn/started" {
                            self.track_snapshot_item(value, &item, windows.remove(&item.id), true);
                        }
                        step.events.push(Event::Item(item));
                    }
                }
                // Where the person stopped the turn, after the work it shows,
                // as its history shows it.
                if method == "turn/completed" && current && turn["status"] == "interrupted" {
                    step.events.push(Event::Item(stopped_marker(turn_id)));
                }
                // Whether the conversation gets an item for what failed it.
                let fails_in_view = turn["error"].is_object()
                    && (self.is_child || current && turn["status"] == "failed" && !compacts);
                // Its diff can no longer change, and its row says all of it. Nor
                // is a lost connection being mended for it.
                if method == "turn/completed" {
                    self.turn_diffs.remove(turn_id);
                    if fails_in_view {
                        self.outage_failed(turn_id, &mut step);
                    } else {
                        self.outage_unanswered(Some(turn_id), &mut step);
                    }
                }
                // Non-blocking questions can outlive their originating turn.
                // Only serverRequest/resolved or thread closure invalidates them.
                if current {
                    if method == "turn/completed" {
                        // A call the turn ended without finishing, as a stop
                        // leaves one, ran no further than the turn did, save
                        // for the commands it left in the background.
                        self.end_turn_items(turn["status"] != "completed", &mut step);
                    }
                    let detail = if method == "turn/completed" && self.activity.is_busy() {
                        "Waiting for Codex to acknowledge the prompt".into()
                    } else {
                        self.subagent_detail.clone()
                    };
                    step.events
                        .push(self.status_event(self.activity.is_busy(), detail));
                }
                if turn["error"].is_object() {
                    let message = errors::error_report(&turn["error"]);
                    // Codex repeats a child's final error notification in the
                    // turn's failed completion; one failure keeps one item.
                    let reported = self
                        .child_failure
                        .as_ref()
                        .is_some_and(|(turn, text)| turn == turn_id && *text == message);
                    if self.is_child && !reported {
                        let failure = self.child_failed(turn_id, message);
                        step.events.push(failure);
                    } else if !self.is_child {
                        // Any later error replaces the conversation's own, so
                        // the conversation keeps which one ended the turn.
                        if fails_in_view {
                            step.events.push(turn_failure(turn_id, message.clone()));
                        }
                        step.events.push(Event::Error {
                            message,
                            fatal: false,
                        });
                    }
                }
                if method == "turn/completed" {
                    self.finish_execution(turn, &mut step, false)?;
                    if current {
                        self.notification_revision = self.notification_revision.wrapping_add(1);
                        self.turn_boundary.retire();
                        self.queue_after_turn(turn["status"] == "interrupted", &mut step);
                    }
                    if current
                        && prediction_turn
                        && turn["status"] == "completed"
                        && !self.is_child
                        && !self.predictions_unsupported
                        && self.pending.len() < MAX_PENDING
                        && !self
                            .pending
                            .values()
                            .any(|pending| matches!(pending, Pending::Prediction))
                    {
                        self.suggestion_turn = Some(turn_id.into());
                        self.call(
                            &mut step,
                            "thread/prediction/request",
                            json!({"threadId":self.thread,"sourceTurnId":turn_id}),
                            Pending::Prediction,
                        )?;
                    }
                }
            }
            "item/started" | "item/completed" => {
                let done = method == "item/completed";
                if let Some(turn) = params["turnId"].as_str()
                    && self.turn_boundary.current() == Some(turn)
                {
                    self.goals.turn_item(&params["item"]);
                    self.end_unwanted_turn(&mut step)?;
                }
                if params["item"]["type"] == "userMessage" {
                    self.message_recorded(&params["item"]);
                } else if !done && outage::from_model(&params["item"]) {
                    self.model_answered(params, &mut step);
                }
                if thread.is_some()
                    && !step.suppress_current_notification
                    && params["item"]["type"] == "contextCompaction"
                    && let (Some(turn), Some(item)) =
                        (params["turnId"].as_str(), params["item"]["id"].as_str())
                {
                    if !done {
                        if self.activity.is_busy() && self.turn_boundary.current() == Some(turn) {
                            self.compaction.start_running((turn.into(), item.into()));
                        }
                    } else {
                        self.compaction
                            .finish_running_if(|(owner, started)| owner == turn && started == item);
                    }
                }
                if thread.is_some()
                    && let Some(compaction) = &mut self.tracked_compaction
                    && compaction
                        .turn
                        .as_deref()
                        .is_some_and(|turn| params["turnId"] == turn)
                {
                    let context_compaction = params["item"]["type"] == "contextCompaction";
                    compaction.started |= context_compaction;
                    compaction.compacted |= done && context_compaction;
                    compaction.user_input |= params["item"]["type"] == "userMessage";
                }
                if params["item"]["type"] == "collabAgentToolCall"
                    && let Some(parent) = self.thread.clone()
                {
                    self.discover_collab_children(&params["item"], &parent, &mut step)?;
                }
                if params["item"]["type"] == "subAgentActivity"
                    && let Some(parent) = self.thread.clone()
                {
                    self.discover_activity_child(
                        &params["item"],
                        &parent,
                        ChildName::Current,
                        false,
                        &mut step,
                    )?;
                }
                let mut windows = BTreeMap::new();
                let parsed = if self.repeats_spawn(string(params, "turnId")?, &params["item"]) {
                    Vec::new()
                } else {
                    parse_item_with_windows(
                        &params["item"],
                        done,
                        string(params, "turnId")?,
                        |id, window| {
                            windows.insert(id.to_owned(), window);
                        },
                    )?
                };
                if done {
                    self.note_file_change(string(params, "turnId")?, &params["item"], &mut step);
                    if params["item"]["type"] == "commandExecution" {
                        self.terminal_ended(string(&params["item"], "id")?, &mut step);
                    }
                }
                for mut item in parsed {
                    if done {
                        self.show_stopped(&mut item);
                        self.active_items.remove(&item.id);
                        self.output_streams.remove(&item.id);
                        self.output_windows.remove(&item.id);
                    } else {
                        self.track_snapshot_item(
                            &params["item"],
                            &item,
                            windows.remove(&item.id),
                            true,
                        );
                    }
                    step.events.push(Event::Item(item));
                }
                // Codex sends a tool's result back in a new request. Hosted
                // tools run inside the request that called them. Codex reports
                // a request's usage only after its tools finish, so the reading
                // that follows may belong to an earlier request.
                if done
                    && matches!(
                        params["item"]["type"].as_str(),
                        Some(
                            "commandExecution"
                                | "fileChange"
                                | "mcpToolCall"
                                | "dynamicToolCall"
                                | "collabAgentToolCall"
                                | "imageView"
                        )
                    )
                {
                    step.events
                        .push(Event::PromptCache(chat::prompt_cache::Evidence::Continued));
                }
            }
            "item/agentMessage/delta"
            | "item/plan/delta"
            | "item/reasoning/summaryTextDelta"
            | "item/reasoning/textDelta" => {
                self.model_answered(params, &mut step);
                let base = item_key(string(params, "turnId")?, string(params, "itemId")?);
                let thinking = method.contains("reasoning");
                let id = if thinking {
                    let (kind, index) = if method.ends_with("summaryTextDelta") {
                        (
                            "summary",
                            params["summaryIndex"]
                                .as_u64()
                                .ok_or("Missing reasoning summary index")?,
                        )
                    } else {
                        (
                            "content",
                            params["contentIndex"]
                                .as_u64()
                                .ok_or("Missing reasoning content index")?,
                        )
                    };
                    format!("{base}/{kind}/{index}")
                } else {
                    base
                };
                step.events.push(Event::TextDelta {
                    id,
                    role: Role::Assistant,
                    thinking,
                    delta: string(params, "delta")?.into(),
                });
            }
            "item/commandExecution/outputDelta"
            | "item/fileChange/outputDelta"
            | "item/mcpToolCall/progress" => {
                let id = item_key(string(params, "turnId")?, string(params, "itemId")?);
                // A delta for an item this adapter is not tracking belongs to
                // an item that already completed, or to one that never
                // streamed, and losing the tail of its output is better than
                // ending the session over a delta nothing can render.
                if let Some(item) = self.active_items.get_mut(&id) {
                    let bytes = item.content.byte_len();
                    // A fileChange's content is its patch rather than a stream, so the
                    // deprecated textual delta that used to accompany one has nowhere to land.
                    if let ItemContent::Tool { output, .. } | ItemContent::Command { output, .. } =
                        &mut item.content
                    {
                        // An MCP progress notification only carries a message
                        // when the server wrote one.
                        let delta = if method.ends_with("progress") {
                            params["message"].as_str().unwrap_or_default().into()
                        } else if method.starts_with("item/commandExecution") {
                            // A command writes for a terminal, and a delta
                            // may end anywhere in what it wrote.
                            std::borrow::Cow::Owned(
                                self.output_streams
                                    .entry(id.clone())
                                    .or_default()
                                    .push(string(params, "delta")?),
                            )
                        } else {
                            std::borrow::Cow::Borrowed(string(params, "delta")?)
                        };
                        let delta = delta.as_ref();
                        let limit =
                            MAX_ITEM_BYTES.saturating_sub(bytes.saturating_sub(output.len()));
                        let offset = output.len();
                        let window = self.output_windows.entry(id.clone()).or_default();
                        match append_display_output(output, delta, limit, window) {
                            OutputChange::Unchanged => {}
                            OutputChange::Appended => step.events.push(Event::OutputDelta {
                                id,
                                offset,
                                delta: output[offset..].to_owned(),
                            }),
                            OutputChange::Rewritten => {
                                step.events.push(Event::Item(item.clone()));
                            }
                        }
                    }
                }
            }
            "item/fileChange/patchUpdated" => {
                let id = item_key(string(params, "turnId")?, string(params, "itemId")?);
                // The patch is parsed only once there is an item to hold it, so
                // a notification for an item this adapter never tracked cannot
                // fail the session over a patch nothing would render.
                if let Some(item) = self.active_items.get_mut(&id)
                    && let ItemContent::Changes { changes, .. } = &mut item.content
                {
                    *changes = file_changes(params)?;
                    self.unknown_kinds.insert(id, unknown_kinds(params));
                    step.events.push(Event::Item(item.clone()));
                }
            }
            "serverRequest/resolved" => {
                let id = rpc_id(&params["requestId"])?;
                self.requests.remove(&id);
                step.events.push(Event::RequestResolved { id });
            }
            "thread/tokenUsage/updated" => {
                let usage = &params["tokenUsage"];
                let tokens = |value: &Value| chat::pricing::Tokens {
                    input: value["inputTokens"].as_u64().unwrap_or(0),
                    cached_input: value["cachedInputTokens"].as_u64().unwrap_or(0),
                    cache_write_input: value["cacheWriteInputTokens"].as_u64().unwrap_or(0),
                    output: value["outputTokens"].as_u64().unwrap_or(0),
                };
                let observed = self
                    .turn_pricing
                    .iter()
                    .rev()
                    .find(|(turn, _, _)| Some(turn.as_str()) == params["turnId"].as_str());
                let cost_estimate = self.pricing.update(
                    observed.and_then(|(_, model, _)| model.as_deref()),
                    observed.and_then(|(_, _, tier)| tier.as_deref()),
                    tokens(&usage["total"]),
                    tokens(&usage["last"]),
                );
                // Codex repeats its latest reading when a request fails, such
                // as on a usage limit; only a grown total is a new request's.
                // `inputTokens` includes what the cache served.
                let total = usage["total"]["inputTokens"].as_u64().unwrap_or(0);
                if total > std::mem::replace(&mut self.cache_reading_total, total) {
                    step.events
                        .push(Event::PromptCache(chat::prompt_cache::Evidence::Read {
                            prompt: usage["last"]["inputTokens"].as_u64().unwrap_or(0),
                            cached: usage["last"]["cachedInputTokens"].as_u64().unwrap_or(0),
                        }));
                }
                let context_limit = usage["modelContextWindow"].as_u64().unwrap_or(0);
                let reading = Usage {
                    cost_estimate,
                    input_tokens: usage["total"]["inputTokens"].as_u64().unwrap_or(0),
                    output_tokens: usage["total"]["outputTokens"].as_u64().unwrap_or(0),
                    context_tokens: usage["last"]["totalTokens"].as_u64().unwrap_or(0),
                    context_limit,
                    compact_limit: self.context_config.compact_limit(context_limit),
                    cost_microusd: None,
                };
                self.usage = Some(reading.clone());
                step.events.push(Event::Usage(reading));
            }
            "thread/closed" | "thread/deleted" => {
                self.disconnect_thread(method, thread.is_some(), &mut step);
            }
            "error" => {
                let error = &params["error"];
                if params["willRetry"] == true {
                    let notice = self.retry_notice(&errors::error_message(error), params);
                    step.events.push(notice);
                } else if self.is_child {
                    let message = errors::error_report(error);
                    // Child errors stay in the child timeline. Remember an
                    // explicit error so its later completion can restate it.
                    step.events.push(match params["turnId"].as_str() {
                        Some(turn) => self.child_failed(turn, message),
                        None => provider_error_notice(message),
                    });
                } else {
                    step.events.push(Event::Error {
                        message: errors::error_report(error),
                        fatal: false,
                    });
                }
            }
            "item/autoApprovalReview/completed" => step.events.extend(self.auto_reviewed(params)),
            "model/rerouted" => self.rerouted(params, &mut step),
            "hook/started" => self.hook_started(params),
            "hook/completed" => self.hook_completed(params, &mut step)?,
            // Each call its reviewer let through, which its row shows running.
            "guardianWarning"
                if params["message"].as_str().is_some_and(|message| {
                    message.starts_with("Automatic approval review approved (")
                }) => {}
            "warning" | "configWarning" | "guardianWarning" | "deprecationNotice" => {
                let summary = params["message"]
                    .as_str()
                    .or_else(|| params["summary"].as_str())
                    .filter(|text| !text.trim().is_empty());
                let mut message = summary
                    .map(str::to_owned)
                    .unwrap_or_else(|| params.to_string());
                if summary.is_some() {
                    for key in ["details", "path"] {
                        if let Some(text) = params[key].as_str().filter(|text| !text.is_empty()) {
                            message.push_str("\n\n");
                            message.push_str(text);
                        }
                    }
                }
                match method {
                    // A setting Codex now ignores changes what the
                    // conversation does, so it shows, once, as a settings
                    // notice does.
                    "deprecationNotice" if ignores_setting(&message) => {
                        step.events.push(settings_notice(message));
                    }
                    // A setting Codex still honours under its old name, or an
                    // API cagents itself is to move off. The conversation
                    // goes on the same, and Codex says it again at every
                    // thread it starts or resumes, so it is the daemon's log
                    // that keeps it.
                    "deprecationNotice" => {
                        if self.noted_deprecations.insert(message.clone()) {
                            tracing::warn!(notice = %message, "Codex settings use a deprecated option");
                        }
                    }
                    // A setting Codex ignored or could not read, which can
                    // change what the conversation does. Codex repeats it at
                    // every thread start and resume; the conversation shows
                    // it once.
                    "configWarning" => step.events.push(settings_notice(message)),
                    "warning" if self.opening_warnings => {
                        step.events.push(settings_notice(message));
                    }
                    _ => step.events.push(
                        self.explain_reroute(&message)
                            .unwrap_or_else(|| session_notice(message)),
                    ),
                }
            }
            // The turn's cumulative diff restates the file changes its own
            // items show; only the files none of them edited are its own.
            "turn/diff/updated" => {
                let turn = string(params, "turnId")?;
                self.turn_diff(turn).diff = string(params, "diff")?.into();
                self.show_turn_diff(turn, &mut step);
            }
            "turn/plan/updated" => {
                self.received_live_plan = true;
                step.events.push(Event::Plan {
                    steps: plan_steps(&params["plan"]),
                });
            }
            "thread/queue/changed" => self.read_queue(&mut step)?,
            // The catalog is a cache the server watches for itself, so a
            // change notification is an invalidation and nothing more.
            "skills/changed" => self.skills(&mut step)?,
            // The account this server runs on, which the surface keeps apart
            // from the transcript. A rate-limit update is sparse and is
            // forwarded as what it names, for the surface to merge.
            "account/rateLimits/updated" => {
                if let Some(update) = account::codex::parse_update(params) {
                    step.events
                        .push(Event::AccountUsage(LiveReport::CodexLimits(update)));
                }
            }
            "account/updated" => step.events.push(Event::AccountUsage(LiveReport::CodexLogin(
                account::codex::parse_login_update(params),
            ))),
            "thread/compacted" => {
                if thread.is_some()
                    && let Some(compaction) = &mut self.tracked_compaction
                    && compaction
                        .turn
                        .as_deref()
                        .is_some_and(|turn| params["turnId"] == turn)
                {
                    compaction.compacted = true;
                }
            }
            "item/reasoning/summaryPartAdded" => {}
            // Auxiliary app-server notifications are not transcript data.
            // Unknown item types are shown as tool disclosures and unknown
            // requests are visibly rejected above.
            _ => {}
        }
        if step.suppress_current_notification
            && let Some(turn) = notification_frame_turn
                && let Some(Pending::Turn { early, .. }) = self.pending.values_mut().find(|pending|
                    matches!(pending, Pending::Turn { notification_revision, .. } if *notification_revision == self.notification_revision))
                {
                    if !early.contains_key(turn) {
                        if early.len() >= MAX_EARLY_TURNS {
                            return Err("Codex notification context exceeded pending request correlation capacity".into());
                        }
                        early.insert(turn.to_owned(), EarlyNotification::default());
                    }
                    let context = early.get_mut(turn).expect("notification context was inserted");
                    for event in &step.events { context.preview.observe(event); }
                }
        Ok(step)
    }

    /// Starts this conversation's thread, or resumes the one it has.
    pub(super) fn attach(
        &mut self,
        renamed: Option<Option<String>>,
        step: &mut Step,
    ) -> Result<(), String> {
        // Codex starts a turn of its own right after its answer, before
        // anything can hold the thread to the limits of a project that is off.
        // Only reading needs no look: it goes with the resume. Nor does a mode
        // that the person just chose for a chat that isn't loaded, or a server
        // that was kept, where the thread is as it was.
        let held_after = self.thread.is_some()
            && !self.unloaded
            && self.retained_identity.is_none()
            && self.trust.as_ref().is_some_and(|trust| {
                trust.saved.is_some() && !trust.resumed.contains_key("sandbox")
            });
        if held_after {
            if self.goals.unread {
                return self.open_thread(renamed, true, step);
            }
            let pending = Pending::BeforeResume {
                queue: false,
                renamed,
            };
            let params = json!({"threadId":self.thread});
            return self.call(step, "thread/goal/get", params, pending);
        }
        self.open_thread(renamed, false, step)
    }

    /// Takes the answer whether something sets the thread going by itself. Such
    /// a one is resumed only reading, since that is the one sandbox sure not to
    /// allow more than it may have.
    fn looked_before_resume(
        &mut self,
        queue: bool,
        renamed: Option<Option<String>>,
        frame: &Value,
        step: &mut Step,
    ) -> Result<(), String> {
        let result = &frame["result"];
        let waits = match frame.get("error") {
            // This Codex, or this thread, has none.
            Some(error) => !matches!(error["code"].as_i64(), Some(-32600 | -32601)),
            None if queue => result["data"]
                .as_array()
                .is_none_or(|waiting| !waiting.is_empty()),
            None => result["goal"]["status"] == "active",
        };
        if waits || queue {
            return self.open_thread(renamed, waits, step);
        }
        let pending = Pending::BeforeResume {
            queue: true,
            renamed,
        };
        let params = json!({"threadId":self.thread,"limit":1});
        self.call(step, "thread/queue/list", params, pending)
    }

    /// Starts or resumes it, where it can go on by itself with nothing but
    /// reading.
    fn open_thread(
        &mut self,
        renamed: Option<Option<String>>,
        only_reads: bool,
        step: &mut Step,
    ) -> Result<(), String> {
        let (method, mut params) = if self.thread.is_some() {
            (
                "thread/resume",
                json!({"threadId":self.thread,"excludeTurns":true,"initialTurnsPage":{"limit":20,"sortDirection":"desc","itemsView":"full"}}),
            )
        } else {
            ("thread/start", self.start.clone())
        };
        if let Some(instructions) = self.start.get(super::INSTRUCTIONS) {
            params[super::INSTRUCTIONS] = instructions.clone();
        }
        if let (Some(restore), Some(trust)) = (&mut self.restore, &self.trust) {
            restore.keep_within(trust);
        }
        // The project may have been settled anew since they were found.
        let opening = self.opening.take();
        self.opening = opening.map(|settings| self.within_limits(settings));
        // What a permission profile denies would be lost with it, and its mode
        // is within the limits, or nothing goes on before that is set.
        let asked = self.restore.as_ref().map(|restore| &restore.settings);
        let under_profile = asked
            .or(self.opening.as_ref())
            .is_some_and(resume_settings::ResumeSettings::names_profile);
        let only_reads = only_reads && !under_profile;
        if only_reads {
            self.project_notices
                .push(crate::project_trust::reads_until_chosen());
            if let Some(restore) = &mut self.restore {
                restore.only_read();
            }
            self.opening = self
                .opening
                .take()
                .map(resume_settings::ResumeSettings::only_reading);
        }
        let named = match (&self.restore, &self.opening) {
            (Some(restore), _) => {
                restore.request(&mut params);
                true
            }
            (None, Some(settings)) => {
                settings.name_in(&mut params);
                true
            }
            (None, None) => false,
        };
        // What is named is within the project's limits already.
        self.settle_project(&mut params, self.thread.is_some() && !named);
        if only_reads {
            params["sandbox"] = SANDBOXES[0].0.into();
        }
        self.opening_warnings = true;
        let pending = Pending::Attach {
            renamed,
            source_order: self.next_id.saturating_add(1),
        };
        self.call(step, method, params, pending)
    }

    /// Tells the thread `params` starts, resumes or branches off what is settled
    /// about its project, and `limited` one the strictest modes with it.
    pub(super) fn settle_project(&self, params: &mut Value, limited: bool) {
        let Some(trust) = &self.trust else {
            return;
        };
        for (setting, value) in trust.configuration() {
            if setting == super::WORKSPACE_WRITE {
                // Folders and network access are named beside those limits.
                let named = params["config"].get_mut(super::WORKSPACE_WRITE);
                if let (Some(Value::Object(named)), Value::Object(limits)) = (named, &value) {
                    named.extend(limits.clone());
                    continue;
                }
                // With any of these, Codex doesn't restore the thread's sandbox.
                if params.get("threadId").is_some() {
                    continue;
                }
            }
            params["config"][setting] = value;
        }
        if limited {
            for (setting, mode) in &trust.resumed {
                params[*setting] = json!(mode);
            }
        }
    }

    /// The limits of a project that is off that the thread does more than, by
    /// `reply`, as Codex's settings. One that is `resumed` can have more of its
    /// sandbox from the project than the kind.
    pub(super) fn looser_than_limits(
        &self,
        reply: &Value,
        resumed: bool,
    ) -> serde_json::Map<String, Value> {
        let Some(trust) = &self.trust else {
            return Default::default();
        };
        let sandbox = &reply["sandbox"];
        let mut limits = beyond_limits(trust, &reply["approvalPolicy"], &sandbox["type"]);
        if resumed && let Some(held) = held_sandbox(trust, reply) {
            limits.insert("sandboxPolicy".into(), held);
        }
        limits
    }

    /// Holds the resumed `thread` to `limits`, the conversation's own before
    /// anything is sent to it.
    fn hold_to_limits(
        &mut self,
        thread: &str,
        limits: serde_json::Map<String, Value>,
        step: &mut Step,
    ) -> Result<(), String> {
        let own = self.thread.as_deref() == Some(thread);
        if own {
            // What it goes on with is what a parked chat is compared by.
            let held = &mut self.idle_retirement;
            for (setting, kept) in [
                ("approvalPolicy", &mut held.launch_approval),
                ("sandboxPolicy", &mut held.launch_sandbox),
            ] {
                if let Some(limit) = limits.get(setting) {
                    kept.clone_from(limit);
                }
            }
        }
        let mut params = Value::Object(limits);
        params["threadId"] = thread.into();
        // A subagent that can't be held to them says so, and leaves the
        // conversation as it is.
        let pending = if own { Pending::Limits } else { Pending::Other };
        self.call(step, "thread/settings/update", params, pending)?;
        self.idle_retirement.changed_settings |= own;
        Ok(())
    }
}
