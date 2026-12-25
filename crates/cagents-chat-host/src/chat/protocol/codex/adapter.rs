use super::*;

impl Adapter for Codex {
    fn trust_project(&mut self, trust: crate::project_trust::CodexTrust) {
        // What the launch names stands, except where the project's limits come
        // first. A resumed thread keeps its own.
        for (setting, value) in &trust.modes {
            if self.start.get(*setting).is_none() {
                self.start[*setting] = (*value).into();
            }
        }
        for (setting, value) in &trust.limits {
            self.start[*setting] = (*value).into();
        }
        self.trust = Some(trust);
    }

    fn project_limits(&self) -> crate::chat::native_holder::ProjectLimits {
        crate::chat::native_holder::ProjectLimits::of(self.trust.as_ref())
    }

    fn always_ask(&mut self) {
        if self.start.get("approvalPolicy").is_none() {
            self.start["approvalPolicy"] = APPROVALS[0].into();
        }
    }

    fn fall_back_without_project(&mut self, fallback: crate::project_trust::CodexFallback) {
        self.without_project = Some(fallback);
    }

    fn provider_metadata(&self) -> super::super::ProviderMetadata {
        let idle_policy = self
            .idle_retirement
            .policy_confirmed()
            .then(|| IdleResumePolicy {
                approval: self.idle_retirement.launch_approval.clone(),
                sandbox: self.idle_retirement.launch_sandbox.clone(),
                service_tier: self.idle_retirement.launch_tier.clone(),
            });
        super::super::ProviderMetadata::Codex { idle_policy }
    }

    fn thread_loaded(&self) -> bool {
        !self.unloaded
    }

    fn stopped_continuity(&self) -> super::super::StoppedContinuity {
        let policy = self
            .confirmed_policy
            .stopped(self.goal_stop_unanswered())
            // The next server isn't to be asked for settings that aren't the
            // chat's.
            .filter(|_| self.unconfirmed.is_none());
        let unfinished_goal = self.goals.unfinished().map(str::to_owned);
        if policy.is_none() && unfinished_goal.is_none() {
            super::super::StoppedContinuity::None
        } else {
            super::super::StoppedContinuity::Codex {
                policy,
                unfinished_goal,
            }
        }
    }

    fn goal_stayed_behind(&mut self, goal: String) -> Step {
        Step {
            events: self.goals.stayed_behind(goal).into_iter().collect(),
            ..Step::default()
        }
    }

    fn unanswered_permission_mode(&self) -> Option<String> {
        let asked = self
            .pending
            .iter()
            .filter_map(|(id, pending)| match pending {
                Pending::PermissionMode { mode, .. } => Some((id, mode)),
                _ => None,
            })
            // The IDs count up.
            .max_by_key(|(id, _)| (id.len(), *id))
            .map(|(_, mode)| mode.as_str());
        // The newest first, which can have yet to be asked for. One reported is
        // shown only once no turn runs in the mode before.
        self.switch
            .as_ref()
            .map(mode_switch::Switch::mode)
            .or(asked)
            .or(self.mode_unreported.as_ref().map(|(mode, _)| mode.as_str()))
            .or(self.reported_mode())
            .filter(|mode| self.permission_mode.as_deref() != Some(*mode))
            .map(str::to_owned)
    }

    fn queue_pending(&self) -> bool {
        self.queue_pending_at(std::time::Instant::now())
    }

    fn may_begin_by_itself(&self) -> bool {
        // Keep reopening conservative even after `QUEUE_PENDING_WAIT` expires
        // for readiness: an unanswered queue request still leaves unknown
        // whether Codex holds a queued turn.
        let queue_unsettled = self
            .pending
            .values()
            .any(|pending| pending.queue_since().is_some());
        !self.goals.at_rest()
            || self.queue_available && (queue_unsettled || self.queue_stale || !self.queue_empty)
    }

    fn can_reopen_after_idle_retirement(&self) -> bool {
        self.idle_retirement.goal_finished
            && !self.idle_retirement.changed_settings
            && self.unconfirmed.is_none()
            && self.idle_retirement.policy_confirmed()
            && !self.selection_dirty
            && self.queue_available
            && !self.queue_stale
            && !self.awaits_answer()
            && self.requests.is_empty()
            && self.execution.is_none()
            && self.local_queue.is_empty()
            && self.staged_queue.is_none()
            && !self.queued_turn_reserved
    }

    fn recovery_queue(&self) -> Option<Vec<chat::QueuedMessage>> {
        let proved: Vec<_> = self
            .staged_queue
            .iter()
            .map(|(_, entry)| entry.recovery())
            .chain(self.local_queue.iter().map(LocalQueued::recovery))
            .collect();
        if !proved.is_empty() {
            return Some(proved);
        }
        (self.server_queue.is_empty() && (!self.queue_available || self.queue_empty))
            .then_some(proved)
    }

    fn limit_held_queue(&self) -> bool {
        !self.local_queue.is_empty()
            && self.local_queue_state == LocalQueueState::ForUsageLimit
            && self.server_queue.is_empty()
            && self.staged_queue.is_none()
            && !self.queued_turn_reserved
    }

    fn queued_turn_pending(&self) -> bool {
        self.queued_turn_reserved
    }

    fn defer_queued_turn(&mut self) {
        if std::mem::take(&mut self.queued_turn_reserved) {
            self.activity.set_reserved(false);
        }
    }

    fn login_recovered(&mut self) {
        if self.local_queue_state != LocalQueueState::ForSignIn || self.activity.is_busy() {
            return;
        }
        self.local_queue_state = LocalQueueState::NextTurn;
        self.capabilities_dirty = true;
        self.reserve_queued_turn();
    }

    fn prepare_queued_turn(&mut self) -> Result<Step, String> {
        if !std::mem::take(&mut self.queued_turn_reserved) {
            return Err("Codex has no queued turn to prepare".into());
        }
        self.activity.set_reserved(false);
        let mut step = Step::default();
        if !self.can_auto_advance_local_queue() {
            if std::mem::take(&mut self.capabilities_dirty) {
                step.events.push(Event::Capabilities(self.capabilities()));
            }
            if !self.activity.is_busy() {
                step.events.push(Event::Status {
                    busy: false,
                    detail: if self.subagent_detail.is_empty() {
                        "Ready".into()
                    } else {
                        self.subagent_detail.clone()
                    },
                });
            }
            return Ok(step);
        }
        let caps_before = self.capabilities();
        let entry = self.local_queue.pop_front().expect("checked non-empty");
        if let Err((entry, message)) = self.begin_local_queued_turn(entry, caps_before, &mut step) {
            self.local_queue.push_front(entry);
            self.local_queue_state.escalate(LocalQueueState::ForReader);
            step.events.push(Event::Error {
                message,
                fatal: false,
            });
            step.events.push(Event::Capabilities(self.capabilities()));
            self.queue_changed(&mut step);
            step.events.push(Event::Status {
                busy: false,
                detail: "Ready".into(),
            });
        }
        Ok(step)
    }

    fn queued_turn_written(&mut self, request: u64) {
        self.clear_staged_turn(request);
    }

    fn mode_pending(&self) -> bool {
        self.switch.is_some() || self.earlier_mode_pending() || self.mode_settles()
    }

    fn settle_mode_at_exit(&mut self) -> Vec<Event> {
        self.settle_at_exit()
    }

    fn await_permission_mode(&mut self, mode: &str) {
        self.awaited_mode = Some(mode.to_owned());
        self.awaited_is_most = false;
    }

    fn awaited_mode_is_recorded(&mut self) {
        self.recorded = self.awaited_mode.clone().map(mode_switch::Recorded::new);
    }

    fn awaited_mode_is_most(&mut self) {
        self.awaited_is_most = self.awaited_mode.is_some();
    }

    fn left_permission_mode(&mut self, mode: &str) {
        self.mode_left = Some(mode.to_owned());
    }

    fn take_over(&mut self, left: &str) {
        self.take_over_left(left);
    }

    fn started_by_agent(&mut self, mode: Option<&str>) {
        self.by_agent = true;
        self.launch_mode = resume_settings::narrower(self.launch_mode.as_deref(), mode);
    }

    fn inspect_idle_retirement(&mut self) -> Result<Option<Step>, String> {
        if self.idle_retirement.goal_api_unavailable
            || self.idle_retirement.changed_settings
            || !self.idle_retirement.policy_confirmed()
            || self.idle_retirement.goal_finished
            || self.selection_dirty
            || self.awaits_answer()
            || !self.direct_input
        {
            return Ok(None);
        }
        let mut step = Step::default();
        self.call(
            &mut step,
            "thread/goal/get",
            json!({"threadId":self.thread}),
            Pending::IdleGoal {
                revision: self.idle_retirement.goal_revision,
            },
        )?;
        Ok(Some(step))
    }

    fn interrupt_by_reader(&mut self) -> Result<Step, String> {
        let stopped = self.command(Command::Interrupt);
        self.stop_with_goal(stopped, "user")
    }

    fn interrupt_for_close(&mut self) -> Result<Step, String> {
        self.closing = true;
        self.command(Command::Interrupt)
    }

    fn interrupt_for_daemon(&mut self) -> Result<Step, String> {
        let stopped = self.command(Command::Interrupt);
        self.stop_with_goal(stopped, "automatic")
    }

    fn interrupt_by_owner(
        &mut self,
        run: Option<crate::model::RunId>,
        _subagents: bool,
    ) -> Result<Step, String> {
        match run {
            Some(run) => self.interrupt_run(run),
            None => self.interrupt_by_reader(),
        }
    }

    fn interrupt_interactive_turn(&mut self) -> Result<Step, String> {
        // Only interrupt a named turn. The ordinary stop can wait for a
        // provider turn ID, which could name the next queued prompt.
        if self.confirmed_turn().is_some() {
            let stopped = self.command(Command::Interrupt);
            self.stop_with_goal(stopped, "user")
        } else {
            Err("Codex is only starting its turn".into())
        }
    }

    fn interrupt_run(&mut self, run: crate::model::RunId) -> Result<Step, String> {
        if !self.ready {
            return Err("Codex native connection is not ready".into());
        }
        let inactive = crate::chat::runtime::RUN_NO_LONGER_ACTIVE;
        let execution = self
            .execution
            .as_ref()
            .filter(|execution| execution.run == run)
            .ok_or(inactive)?;
        let mut step = Step::default();
        if let Some(turn) = execution.turn.clone() {
            self.send_interrupt(turn, &mut step)?;
        } else if self.starting_turn() {
            self.held_stop = HeldStop::Waiting;
        } else {
            return Err(inactive.into());
        }
        self.stop_queue();
        self.stop_with_goal(Ok(step), "automatic")
    }

    fn needs_private_temp(&self) -> bool {
        true
    }

    fn answer_declines(&self, request_id: &str, action: &str) -> bool {
        let Some(request) = self.requests.get(request_id) else {
            return false;
        };
        let Some(choice) = request.actions.get(action) else {
            return false;
        };
        match request.kind {
            RequestKind::Decision | RequestKind::Elicitation => {
                matches!(choice.as_str(), Some("decline" | "cancel"))
            }
            RequestKind::Permissions => action == "deny",
            RequestKind::Questions => false,
        }
    }

    fn answer_lasts(&self, request_id: &str, action: &str) -> Option<bool> {
        let request = self.requests.get(request_id)?;
        let choice = request.actions.get(action)?;
        Some(match request.kind {
            // Only a plain decision for this one request; any other, such as
            // one for the session or one amending a policy, lasts.
            RequestKind::Decision => match choice.as_str() {
                // Codex's protocol leaves open which answers grant a folder.
                Some("accept") => !request.frame["params"]["grantRoot"].is_null(),
                Some("decline" | "cancel") => false,
                _ => true,
            },
            // One for the turn is the narrowest Codex offers here.
            RequestKind::Permissions => choice["scope"] != "turn",
            RequestKind::Elicitation => terms::persistence(action).is_some(),
            RequestKind::Questions => false,
        })
    }

    fn only_a_person_answers(&self, request: &crate::chat::Request) -> Option<bool> {
        let retained = self.requests.get(&request.id)?;
        for choice in &request.actions {
            self.answer_lasts(&request.id, &choice.id)?;
        }
        Some(retained.for_a_person)
    }

    /// A command approval reads as `Run: <command>`, whole when it asks
    /// nothing beyond running that command in the session's own working
    /// directory: a relative command means something else elsewhere.
    fn approval_line(&self, request: &crate::chat::Request) -> Option<crate::chat::ApprovalLine> {
        let retained = self.requests.get(&request.id)?;
        if retained.frame["method"] != "item/commandExecution/requestApproval" {
            return None;
        }
        let params = &retained.frame["params"];
        let command = params["command"]
            .as_str()
            .filter(|command| !command.trim().is_empty())?;
        let here = params["cwd"]
            .as_str()
            .is_some_and(|cwd| std::path::Path::new(cwd) == self.cwd);
        // A child agent's request keeps the name of the agent asking.
        let asker = request
            .title
            .strip_suffix("Command approval")
            .unwrap_or_default();
        Some(crate::chat::ApprovalLine {
            tool: format!("{asker}Run"),
            target: crate::chat::ApprovalTarget::Command(command.to_owned()),
            whole: here && command_approval_details(params).is_empty(),
        })
    }

    fn plain_answer(
        &self,
        request: &crate::chat::Request,
        action: &str,
    ) -> Option<crate::chat::PlainAnswer> {
        use crate::chat::PlainAnswer;
        // Codex's action IDs are positional; the retained decision says what
        // each one gives. Cancelling interrupts the turn, so it is no plain
        // refusal.
        let retained = self.requests.get(&request.id)?;
        let choice = retained.actions.get(action)?;
        let reading = match retained.kind {
            RequestKind::Decision | RequestKind::Elicitation => match choice.as_str()? {
                "accept" => PlainAnswer::Allow,
                "decline" => PlainAnswer::Refuse,
                _ => return None,
            },
            // Any grant outlasts this one request, if only for the turn,
            // so none reads as allowing it once.
            RequestKind::Permissions if action == "deny" => PlainAnswer::Refuse,
            RequestKind::Permissions => return None,
            RequestKind::Questions => return request.plain_answer_by_id(action),
        };
        request.answers_alone(action).then_some(reading)
    }

    fn compaction_pending(&self) -> bool {
        self.compaction_starting
            || self
                .pending
                .values()
                .any(|pending| matches!(pending, Pending::Compact))
    }

    fn stop_unconfirmed(&self) -> bool {
        self.pending
            .values()
            .any(|pending| matches!(pending, Pending::GoalStop { until: Some(_), .. }))
            || self.unwanted_turn_runs()
    }

    fn outcome_deadline(&self) -> Option<std::time::Instant> {
        let stop = self.goal_stop_deadline();
        self.switch_deadline()
            .into_iter()
            .chain(self.quiet_deadline())
            .chain(self.fork_deadline())
            .chain(self.left_goal_deadline())
            .chain(stop)
            .min()
    }

    fn expire_outcome(&mut self, now: std::time::Instant) -> Option<Step> {
        let had_switch = self.switch.is_some();
        let had_settling = self.mode_settles();
        let settled = self
            .give_up_goal_stop(now)
            .or_else(|| self.give_up_left_goal(now))
            .or_else(|| self.quiet_enough(now))
            .or_else(|| self.fork_overdue(now));
        let mut step = if let Some(mut step) = settled {
            self.set_goal_going(&mut step);
            self.keep_back(&mut step);
            // A mode may have waited for that stop.
            if self.switch.is_some() {
                self.go_on_switching(&mut step);
            }
            step
        } else {
            self.switch_overdue(now)?
        };
        if self.queued_turn_reserved && !self.can_prepare_reserved_turn() {
            self.defer_queued_turn();
        } else if (had_switch || had_settling) && !self.mode_pending() {
            self.reserve_queued_turn();
        }
        self.tell_next_mode(&mut step);
        Some(step)
    }

    fn compacting(&self) -> bool {
        self.compaction_item.as_ref().is_some_and(|(turn, _)| {
            self.activity.is_busy() && self.turn_boundary.current() == Some(turn)
        })
    }

    fn unread_prompts(&self) -> chat::UnreadPrompts {
        // A server that outlives its client goes on with a turn, and asks its
        // questions again, though what was steered into it is known no more.
        let unnamed = self.activity.is_busy() && self.turn().is_none() && !self.starting_turn();
        if self.adopted_parent_turn() || unnamed {
            return chat::UnreadPrompts::Lost;
        }
        chat::UnreadPrompts::Known(self.submissions.unread())
    }

    fn courier_steers(&self) -> bool {
        // A turn Codex has named, with nothing about to start or compact
        // ahead of the message. Once it answers `turn/steer`, it records what
        // it took before that turn ends by itself; one stopped first drops it
        // unread.
        let Some(turn) = self.confirmed_turn() else {
            return false;
        };
        self.ready
            && self.direct_input
            && Some(turn) != self.courier_refused_turn.as_deref()
            && !self.turn_missed_the_mode()
            && !self.courier_steer_pending()
            && self.courier_steer.is_none()
            // Such a turn may run in another mode than the chat's.
            && self.unconfirmed.is_none()
            && !self.compaction_admission_pending()
    }

    fn takes_courier_steers(&self) -> bool {
        self.direct_input
    }

    fn courier_steer(&mut self, command: Command) -> Result<Step, String> {
        let Command::Prompt {
            text,
            attachments,
            mode: PromptMode::Steer,
        } = command
        else {
            return Err("The courier steers only a prompt".into());
        };
        if !self.courier_steers() {
            return Err("This Codex turn takes no message now".into());
        }
        let turn = self
            .turn()
            .ok_or("There is no known active Codex turn to steer")?
            .to_owned();
        let input = self.input(text, attachments)?;
        let client = uuid::Uuid::new_v4().to_string();
        let mut step = Step::default();
        self.call(
            &mut step,
            "turn/steer",
            json!({"threadId":self.thread,"expectedTurnId":turn,"clientUserMessageId":client,"input":input}),
            Pending::CourierSteer { turn: turn.clone() },
        )?;
        self.submissions
            .steered(turn, client, sent_request(&step, "turn/steer")?, None);
        Ok(step)
    }

    fn courier_steer_pending(&self) -> bool {
        self.pending
            .values()
            .any(|pending| matches!(pending, Pending::CourierSteer { .. }))
            || self.submissions.courier_unread()
    }

    fn take_courier_steer(&mut self) -> Option<Result<(), crate::chat::runtime::Rejection>> {
        self.courier_steer.take()
    }

    fn compaction_admission_pending(&self) -> bool {
        self.compaction_pending()
            || self
                .tracked_compaction
                .as_ref()
                .is_some_and(|compaction| !compaction.uncertain)
            || self.queued_turn_reserved
            || self.staged_queue.is_some()
            || self.pending.values().any(|pending| {
                matches!(
                    pending,
                    Pending::Turn { .. }
                        | Pending::QueueStart(..)
                        | Pending::QueueList(_)
                        | Pending::LoginRecovery { .. }
                )
            })
    }

    fn server_identity(&self) -> Option<&ServerIdentity> {
        self.server_identity.as_ref()
    }
    fn command_for_run(
        &mut self,
        run: crate::model::RunId,
        command: Command,
    ) -> Result<Step, String> {
        self.has_mode_for(&command)?;
        let (
            None,
            Command::Prompt {
                text,
                attachments,
                mode: mode @ PromptMode::Send,
            },
        ) = (&self.execution, command)
        else {
            return Err("A correlated Codex run requires one idle direct prompt".into());
        };
        if !self.ready {
            return Err("Codex native connection is not ready".into());
        }
        // The run is the turn its prompt starts, so even one that begins with
        // `/goal` goes as text.
        let mut step = Step::default();
        self.keeps_another()?;
        self.send_prompt(text, attachments, mode, &mut step)?;
        self.relinquish_compaction(&mut step);
        let request = sent_request(&step, "turn/start")?;
        // Codex saves this with the message, so the turn can still be found
        // once this process, which numbers its requests, is gone.
        let message = uuid::Uuid::new_v4().to_string();
        if let Some(frame) = step
            .writes
            .iter_mut()
            .find(|frame| frame["method"] == "turn/start")
        {
            frame["params"]["clientUserMessageId"] = json!(message);
        }
        self.submissions.renamed(&request, &message);
        self.execution = Some(Execution {
            run,
            request: request.clone(),
            turn: None,
            early: BTreeMap::new(),
        });
        step.events.insert(
            0,
            RunActivity::Started {
                key: format!("codex:{message}"),
            }
            .event(run),
        );
        self.keep_back(&mut step);
        Ok(step)
    }
    fn initialize(&mut self) -> Result<Step, String> {
        let mut step = Step::default();
        self.initializing = true;
        self.ready = false;
        self.attached = false;
        self.call(&mut step, "initialize", json!({"clientInfo":{"name":"cagents","title":"cagents native chat","version":crate::build_version::PRODUCT},"capabilities":{"experimentalApi":true}}), Pending::Initialize)?;
        Ok(step)
    }
    fn initialization_pending(&self) -> bool {
        self.initializing
    }
    fn stop_task(&mut self, item: &str) -> Result<Step, String> {
        self.stop_terminal(item)
    }

    fn command(&mut self, command: Command) -> Result<Step, String> {
        let mut step = Step::default();
        if !self.ready
            && !matches!(&command, Command::Answer { request_id, .. } if !self.requests.contains_key(request_id))
        {
            return Err("Codex native connection is not ready".into());
        }
        self.has_mode_for(&command)?;
        // Other submitted input can start or change work before Codex names
        // the compaction turn. Preserve that input and relinquish the claim.
        let competing_input = matches!(
            command,
            Command::Prompt { .. }
                | Command::Slash { .. }
                | Command::StartQueued { .. }
                | Command::SendQueuedNow
                | Command::ResumeAfterLogin { .. }
        );
        if competing_input || matches!(command, Command::Compact | Command::Branch { .. }) {
            self.takes_work(&command)?;
        }
        match command {
            // What the composer sends while Codex works arrives as a message, and
            // one that waited out the turn as a prompt.
            Command::Prompt { text, attachments, .. }
                if goal::arguments(&text).is_some() => self.goal_command(&text, &attachments, &mut step)?,
            Command::Prompt { text, attachments, mode: PromptMode::Send }
                if attachments.is_empty() && self.goes_on_with_goal(&text) => self.go_on_with_goal(text, &mut step)?,
            Command::Prompt { text, attachments, mode } => self.send_prompt(text, attachments, mode, &mut step)?,
            // Only the exact start reply names this request's turn, so a Stop
            // asked before a turn is known waits for that reply.
            Command::Interrupt => {
                self.goals.keep_turn();
                self.interrupted = match self.turn().map(str::to_owned) {
                    Some(turn) => {
                        self.send_interrupt(turn.clone(), &mut step)?;
                        InterruptedTurn::Named(turn)
                    }
                    None if self.starting_turn() => {
                        self.held_stop = HeldStop::Waiting;
                        InterruptedTurn::None
                    }
                    // First, as it also keeps what it withholds from being sent.
                    None if self.withhold_text_for_goal() => InterruptedTurn::None,
                    // The turn has stopped, and what was written since is
                    // about to start the next.
                    None if self.stopped.as_ref().is_some_and(|stopped| !stopped.written.is_empty())
                        && !self.pending.values().any(|pending| matches!(pending, Pending::QueueStart(..))) => InterruptedTurn::Ended,
                    None => return Err("There is no known active Codex turn to interrupt".into()),
                };
                self.stop_queue();
            }
            // The client's form of the model's own `interrupt_agent`: a child
            // is a thread of its own, so interrupting its turn reaches neither
            // the parent nor its siblings. Unlike input, this is not refused
            // for a child the server keeps from direct use.
            Command::StopSubagent { id } => {
                if let Some(child) = self.listed_unloaded.get(&id).filter(|child| child.active()) {
                    let turn = child.turn.as_ref().ok_or("This Codex subagent's current turn isn't known yet; stop it again in a moment")?;
                    self.call(&mut step, "turn/interrupt", json!({"threadId":id,"turnId":turn}), Pending::StopChild(id))?;
                    return Ok(step);
                }
                let child = self.children.get(&id).ok_or("This Codex subagent is no longer followed")?;
                match child.turn().map(str::to_owned) {
                    Some(turn) => self.call(&mut step, "turn/interrupt", json!({"threadId":id,"turnId":turn}), Pending::StopChild(id))?,
                    // Working, but Codex hasn't named the turn a stop must target.
                    None if child.activity.is_busy() || child.starting_turn()
                        || child.subagent_detail == chat::UNLOADED_CHILD_RUNNING
                        || self.child_resume_pending(&id)
                        => return Err("This Codex subagent's current turn isn't known yet; stop it again in a moment".into()),
                    // Nothing runs: settle whatever still showed it working.
                    None => self.children.get_mut(&id).expect("the child is still followed").settle_idle_child(&id, &mut step),
                }
            }
            Command::RemoveQueued { id } => {
                if let Some(index) = self.local_queue.iter().position(|entry| entry.id == id) {
                    if !self.direct_input {
                        return Err("Codex queue controls are unavailable".into());
                    }
                    let caps_before = self.capabilities();
                    let removed = self.local_queue.remove(index).expect("checked index");
                    if let Some(stopped) = &mut self.stopped {
                        stopped.written.retain(|known| known != &removed.id);
                    }
                    if self.local_queue.is_empty() {
                        self.local_queue_state = LocalQueueState::NextTurn;
                        if std::mem::take(&mut self.queued_turn_reserved) {
                            self.activity.set_reserved(false);
                        }
                    } else if removed.written_after_stop
                        && self.stopped.is_some()
                        && !self
                            .local_queue
                            .iter()
                            .any(|entry| entry.written_after_stop)
                    {
                        if std::mem::take(&mut self.queued_turn_reserved) {
                            self.activity.set_reserved(false);
                        }
                        self.local_queue_state.escalate(LocalQueueState::ForReader);
                    }
                    step.events.push(Event::QueueRemoval(chat::QueueRemoval {
                        id,
                        removed: true,
                    }));
                    self.queue_changed(&mut step);
                    self.publish_queue_capabilities(caps_before, &mut step);
                } else if id.starts_with("codex-queued:") {
                    step.events.push(Event::QueueRemoval(chat::QueueRemoval {
                        id,
                        removed: false,
                    }));
                    self.queue_changed(&mut step);
                } else {
                    if !self.queue_available || !self.direct_input {
                        return Err("Codex queue controls are unavailable".into());
                    }
                    let now = std::time::Instant::now();
                    self.call(
                        &mut step,
                        "thread/queue/delete",
                        json!({"threadId":self.thread,"queuedSubmissionId":id}),
                        Pending::QueueDelete { id, since: now },
                    )?;
                }
            }
            Command::StartQueued { id } => {
                if let Some(index) = self.local_queue.iter().position(|entry| entry.id == id) {
                    self.can_start_local_queue()?;
                    let caps_before = self.capabilities();
                    let entry = self.local_queue.remove(index).expect("checked index");
                    let prev_state = self.local_queue_state;
                    self.local_queue_state = LocalQueueState::NextTurn;
                    if let Err((entry, message)) =
                        self.begin_local_queued_turn(entry, caps_before, &mut step)
                    {
                        self.local_queue.insert(index, entry);
                        self.local_queue_state = prev_state;
                        return Err(message);
                    }
                    self.settle_sent();
                    return Ok(step);
                } else if id.starts_with("codex-queued:") {
                    return Err("That queued message is no longer waiting".into());
                } else {
                    if !self.queue_available || !self.direct_input {
                        return Err("Codex queue controls are unavailable".into());
                    }
                    // It would join the turn that the stop can still interrupt.
                    if self.stop_unconfirmed() {
                        return Err(STILL_STOPPING.into());
                    }
                    let now = std::time::Instant::now();
                    self.call(
                        &mut step,
                        "thread/queue/start",
                        json!({"threadId":self.thread,"queuedSubmissionId":id}),
                        Pending::QueueStart(now, None),
                    )?;
                }
            }
            Command::SetInterruptMode { .. } => return Err("Codex uses explicit steer and queue operations".into()),
            Command::SendQueuedNow => {
                if self.activity.is_busy() {
                    return Err("Codex cannot hand its queue to the running turn".into());
                }
                if !self.local_queue.is_empty() && self.server_queue.is_empty() {
                    self.can_start_local_queue()?;
                    let caps_before = self.capabilities();
                    let entry = self.local_queue.pop_front().expect("checked non-empty");
                    let prev_state = self.local_queue_state;
                    self.local_queue_state = LocalQueueState::NextTurn;
                    if let Err((entry, message)) =
                        self.begin_local_queued_turn(entry, caps_before, &mut step)
                    {
                        self.local_queue.push_front(entry);
                        self.local_queue_state = prev_state;
                        return Err(message);
                    }
                    self.settle_sent();
                    return Ok(step);
                }
                return Err("Codex cannot hand its queue to the running turn".into());
            }
            Command::SideQuestion(question) => {
                // Nothing keeps it back while the mode changes.
                if self.unconfirmed.is_some() {
                    return Err(mode_switch::NO_MODE.into());
                }
                self.side_question(question, &mut step)?;
            }
            Command::RevisePlan { .. } => return Err(crate::chat::NO_PLAN.into()),
            Command::StopScheduled(_)
            | Command::RunMissed(_)
            | Command::ShowSchedule(_)
            | Command::RunScheduled { .. } => return Err(crate::chat::SCHEDULE_UNOWNED.into()),
            Command::ListBranches => self.history(&mut step, None)?,
            Command::Branch { id } => {
                if self.activity.is_busy() || !self.direct_input { return Err("Fork requires an idle writable Codex conversation".into()); }
                if id.as_ref().is_some_and(|id| !self.branch_points.iter().any(|point| &point.id == id)) { return Err("Choose a completed turn from this conversation".into()); }
                let mut params = self.fork_params();
                params["lastTurnId"] = json!(id);
                self.call(&mut step, "thread/fork", params, Pending::Fork)?;
            }
            Command::Answer { request_id, action, answers } => self.answer(request_id, action, answers, &mut step)?,
            Command::SetModel { model, reasoning } => {
                if !self.direct_input { return Err("This Codex thread does not accept direct input".into()); }
                let selected = self.models.iter().find(|m| m.id == model).ok_or("Choose a model from the Codex model catalog")?;
                // Fast mode as it will be once a change already asked for
                // lands: only one is pending at a time, and a model chosen
                // right after asking to turn it off is the one meant for
                // the slower tier.
                let fast = self.pending.values().find_map(|pending| match pending { Pending::FastMode { enabled, .. } => Some(*enabled), _ => None }).unwrap_or(self.service_tier.as_deref() == Some("fast"));
                if fast && !self.fast_models.contains(&model) { return Err("Turn off fast mode before selecting a Codex model that does not support it".into()); }
                if reasoning.as_ref().is_some_and(|r| !selected.reasoning.contains(r)) { return Err("The model does not advertise this reasoning effort".into()); }
                self.selected = Some(model); self.reasoning = reasoning; self.selection_dirty = true;
                self.model_events(&mut step);
                if self.goal_has_turns_to_come() { self.change_goal_model(&mut step); } else { step.events.push(self.choice_waits()); }
                self.change_running_model(&mut step);
            }
            Command::SetFastMode { enabled } => {
                if !self.capabilities().fast_mode {
                    return Err("The selected Codex model does not advertise fast mode".into());
                }
                if self.pending.values().any(|pending| matches!(pending, Pending::FastMode { .. })) {
                    return Err("Codex fast mode change is already pending".into());
                }
                let mut params = json!({"threadId":self.thread,"serviceTier":if enabled {Some("fast")} else {None}});
                // Model selection is normally staged until the next prompt.
                // Apply that same choice with its tier so the server never
                // validates fast against the previous model instead.
                if self.selection_dirty {
                    params["model"] = json!(self.selected);
                    params["effort"] = json!(self.reasoning);
                }
                self.call(&mut step, "thread/settings/update", params, Pending::FastMode {
                    enabled, revision: self.service_tier_revision,
                    model: self.selection_dirty.then(|| self.selected.clone()).flatten(),
                    reasoning: self.reasoning.clone(),
                })?;
                self.idle_retirement.changed_settings = true;
            }
            Command::SetPermissionMode { mode } => self.choose_mode(mode, &mut step)?,
            Command::Compact => {
                if self.stop_unconfirmed() { return Err(STILL_STOPPING.into()); }
                if !self.capabilities().compact || self.activity.is_busy() || self.compaction_admission_pending() { return Err("Codex compaction requires an idle, writable thread".into()); }
                self.call(&mut step, "thread/compact/start", json!({"threadId":self.thread}), Pending::Compact)?;
                self.compaction_starting = true;
                self.compaction_attribution_lost |= self.tracked_compaction.is_some();
                self.tracked_compaction = Some(TrackedCompaction::default());
            }
            Command::ResumeAfterLogin { failure, expected } => {
                if self.activity.is_busy() || self.pending.values().any(|pending| matches!(pending, Pending::Turn { .. } | Pending::LoginRecovery { .. })) {
                    return Err("Finish the active turn or login verification before resuming".into());
                }
                if !chat::requires_sign_in(crate::agent::Provider::Codex, &failure) {
                    return Err("This conversation has no recognized sign-in failure".into());
                }
                self.call(&mut step, "account/read", json!({"refreshToken":true}), Pending::LoginRecovery {failure, expected, revision: self.lifecycle_revision})?;
            }
            Command::Refresh => {
                if self.pending.len() > MAX_PENDING - 2 { return Err("Too many outstanding Codex requests".into()); }
                // Returning to the cached live end cancels the store's older
                // page pin. An already outstanding history read may populate
                // the cache without moving the reader back into that page.
                self.reread(&mut step)?;
            }
            Command::ReadTextCopy { .. } =>
                return Err("Text copies are served by the transcript cache".into()),
            Command::LoadFileChanges { .. } | Command::LoadFileChangePatches { .. } =>
                return Err("File changes are served by the transcript cache".into()),
            Command::LoadLater => return Err("Newer history is served by the transcript cache".into()),
            Command::Seek { .. } => return Err("History positions are served by the transcript cache".into()),
            Command::LoadEarlier => {
                let cursor = self.cursor.clone().ok_or("No earlier Codex history is available")?;
                self.history(&mut step, Some(cursor))?;
            }
            Command::Slash { command } if goal::arguments(&command).is_some() => self.goal_command(&command, &[], &mut step)?,
            Command::Slash { .. } => return Err("Codex app-server has no TUI slash-command dispatcher; use the native model, compact, interrupt and prompt controls".into()),
            Command::DismissPermissionDenial { tool_use_id } => step.events.push(Event::PermissionDenialDismissed { tool_use_id }),
            Command::RefreshPermissions | Command::UpdatePermissionSettings { .. } => return Err("Permission rule settings are available for Claude sessions".into()),
        }
        if competing_input {
            self.relinquish_compaction(&mut step);
        }
        self.keep_back(&mut step);
        self.tell_next_mode(&mut step);
        Ok(step)
    }
    fn tracked_compaction(&mut self) -> Result<Step, String> {
        let step = self.command(Command::Compact)?;
        if let Some(compaction) = &mut self.tracked_compaction {
            compaction.report = true;
        }
        Ok(step)
    }

    fn held_stop(&self) -> HeldStop {
        self.held_stop
    }

    fn interrupted_turn_ended(&self) -> bool {
        self.interrupted == InterruptedTurn::Ended
    }

    fn next_turn_due(&self) -> bool {
        !self.activity.is_busy() && self.goals.next_turn_due()
    }

    fn unstopped_turn_runs(&self) -> bool {
        // A held stop goes by itself once its turn is named.
        self.held_stop != HeldStop::Waiting
            && self
                .turn()
                .is_some_and(|turn| self.interrupted_turn.as_deref() != Some(turn))
    }
    fn receive(&mut self, frame: Value) -> Result<Step, String> {
        let reply = frame.get("id").is_some() && frame.get("method").is_none();
        let had_switch = self.switch.is_some();
        let had_settling = self.mode_settles();
        let mut step = self.receive_frame(frame)?;
        self.settle_mode(&mut step);
        self.put_left_profile_back();
        self.set_goal_going(&mut step);
        self.keep_back(&mut step);
        if self.switch.is_some() {
            self.go_on_switching(&mut step);
        }
        if self.queued_turn_reserved && !self.can_prepare_reserved_turn() {
            self.defer_queued_turn();
        } else if (had_switch || had_settling) && !self.mode_pending() {
            self.reserve_queued_turn();
        }
        self.tell_next_mode(&mut step);
        // The root fills report rows: a subagent's events, nested ones'
        // included, all reach it, and its reads stay within its own budget,
        // which a subagent's relayed requests would bypass.
        if !self.is_child {
            self.reports.observe(&mut step.events);
            self.send_report_reads(&mut step)?;
        }
        if !self.listed_unloaded.is_empty()
            && (reply
                || step.events.iter().any(|event| {
                    matches!(
                        event,
                        Event::Subagent {
                            status: Some(_),
                            ..
                        }
                    )
                }))
        {
            self.resume_active_unloaded(&mut step)?;
        }
        Ok(step)
    }
}

pub(super) const STILL_STOPPING: &str = "Codex is still stopping. Try again in a moment.";

impl Codex {
    pub(super) fn queue_pending_at(&self, now: std::time::Instant) -> bool {
        self.pending
            .values()
            .filter_map(Pending::queue_since)
            .any(|since| now.saturating_duration_since(since) < QUEUE_PENDING_WAIT)
    }

    /// Whether an answer from Codex is still waited for. One to a stop that was
    /// given up may never come.
    fn awaits_answer(&self) -> bool {
        self.pending.values().any(|pending| {
            !matches!(
                pending,
                Pending::GoalStop { until: None, .. } | Pending::ReportedMode
            )
        })
    }

    /// Whether a mode does more than the project's limits.
    pub(super) fn is_beyond_limits(&self, approval: &str, sandbox: &str) -> bool {
        self.trust.as_ref().is_some_and(|trust| {
            beyond_sandbox(trust, &json!(sandbox))
                || !beyond_limits(trust, &json!(approval), &json!(sandbox)).is_empty()
        })
    }

    /// Changes the permission mode for what begins from here on.
    fn choose_mode(&mut self, mode: String, step: &mut Step) -> Result<(), String> {
        if !self.direct_input || self.activity.is_busy() && !self.changes_behind_turn(&mode) {
            return Err("Codex permissions can be changed only on an idle, writable thread".into());
        }
        let (approval, sandbox) =
            permission_settings(&mode).ok_or("Unsupported Codex permission mode")?;
        // Someone chose one since.
        self.launch_counts = None;
        if self
            .recorded
            .as_ref()
            .is_some_and(|recorded| recorded.is_overtaken_by(&mode))
        {
            self.recorded = None;
        }
        if self.unloaded {
            let beyond = self.is_beyond_limits(approval, sandbox);
            let before = std::mem::replace(&mut self.chose_permissions, beyond);
            let settings = resume_settings::ResumeSettings::of_mode(approval, sandbox);
            if let Err(why) = self.load_with(settings, step) {
                self.chose_permissions = before;
                return Err(why);
            }
        }
        // The goal waits for the last one chosen.
        if let Some(awaited) = &mut self.awaited_mode {
            awaited.clone_from(&mode);
            self.awaited_is_most = false;
        }
        if self.unloaded {
            return Ok(());
        }
        // Already in it. Setting it again would only reset the
        // sandbox's network access and writable roots. While another
        // choice is on its way, this one may undo it, so it is sent.
        if self.permission_mode.as_deref() == Some(mode.as_str())
            && !self.mode_pending()
            && self.unconfirmed.is_none()
        {
            if self.switches_at_once(sandbox) {
                self.set_goal_going(step);
                return Ok(());
            }
            // It is set without the person's own profile, which this
            // tries again.
            self.confirmed_policy.tell_without_again();
        }
        // Codex has it already, and it only waits to be in force. Asked
        // for again, it would wait for longer.
        if self.reported_mode() == Some(mode.as_str())
            && self.mode_settles()
            && self.switch.is_none()
            && self.unconfirmed.is_none()
            && !self.earlier_mode_pending()
        {
            return Ok(());
        }
        // One that was left without a mode starts nothing until this
        // is there. Nor does anything before Codex has answered for one
        // that allows less, which it can refuse: a message queued while
        // a turn runs would then begin its own in the mode before.
        if self.switch.is_some()
            || self.unconfirmed.is_some()
            || self.confirmed_policy.on_the_way()
            || !self.switches_at_once(sandbox)
            // What waits for it is to wait only for so long.
            || self.recorded.is_some()
            || self.goals.waits()
            || !self.widens_to(&mode)
        {
            self.switch_mode(mode, step);
            return Ok(());
        }
        let beyond_limits = self.is_beyond_limits(approval, sandbox);
        self.call(
            step,
            "thread/settings/update",
            json!({
                "threadId": self.thread,
                "approvalPolicy": approval,
                "sandboxPolicy": {"type": sandbox},
            }),
            Pending::PermissionMode {
                mode: mode.clone(),
                beyond_limits,
            },
        )?;
        self.settle_asked(&mode);
        self.confirmed_policy.ask(approval, sandbox);
        self.confirmed_policy.sent(sandbox);
        self.idle_retirement.changed_settings = true;
        Ok(())
    }

    pub(super) fn send_prompt(
        &mut self,
        text: String,
        attachments: Vec<Attachment>,
        mode: PromptMode,
        step: &mut Step,
    ) -> Result<(), String> {
        if !self.direct_input {
            return Err("This Codex thread does not advertise direct input support".into());
        }
        let input = self.input(text.clone(), attachments.clone())?;
        let can_upgrade_queue = self.nothing_ahead()
            && self.local_queue.is_empty()
            && self.local_queue_state == LocalQueueState::NextTurn
            && !self.mode_pending()
            && self.unconfirmed.is_none()
            && !self.confirmed_policy.on_the_way()
            && !self.goals.goes_on()
            && !self.goals.waits();
        let mode = match mode {
            PromptMode::Send if self.activity.is_busy() => {
                return Err(chat::failure::delivery::TURN_BEGAN.into());
            }
            // The goal can have begun another turn, which the stop then
            // interrupts together with any message Codex added to it. In the
            // queue it waits for that.
            PromptMode::Steer | PromptMode::Queue if self.stop_unconfirmed() => PromptMode::Queue,
            _ if self.stop_unconfirmed() => return Err(STILL_STOPPING.into()),
            // Written for a turn that has just ended, it starts the next one.
            PromptMode::Steer if !self.activity.is_busy() => PromptMode::Send,
            // Codex has yet to name the turn a steered message must target, or
            // that runs in another mode than the chat is to have.
            PromptMode::Steer if self.turn().is_none() || self.unconfirmed.is_some() => {
                PromptMode::Queue
            }
            // With nothing to wait for, it starts the turn itself.
            PromptMode::Queue if can_upgrade_queue => PromptMode::Send,
            mode => mode,
        };
        if mode == PromptMode::Queue {
            return self.enqueue_local_prompt(text, attachments, input, step);
        }
        for attachment in &attachments {
            crate::chat::attachment_assets::retain(attachment)?;
        }
        let client = uuid::Uuid::new_v4().to_string();
        match mode {
            PromptMode::Send => {
                let caps_before = self.capabilities();
                self.held_stop = HeldStop::None;
                let mut params =
                    json!({"threadId":self.thread,"clientUserMessageId":client,"input":input});
                if self.selection_dirty {
                    params["model"] = json!(self.selected);
                    params["effort"] = json!(self.reasoning);
                }
                self.notification_revision = self.notification_revision.wrapping_add(1);
                self.call(
                    step,
                    "turn/start",
                    params,
                    Pending::Turn {
                        revision: self.lifecycle_revision,
                        notification_revision: self.notification_revision,
                        model: self.selected.clone(),
                        reasoning: self.reasoning.clone(),
                        tier: self.service_tier.clone(),
                        early: BTreeMap::new(),
                        terminal_ids_overflowed: false,
                        from_queue: false,
                    },
                )?;
                let request = sent_request(step, "turn/start")?;
                self.submissions.sent(client, request.clone(), input);
                self.goals.turn_prompted();
                if self.local_queue_state != LocalQueueState::NextTurn {
                    self.local_queue_state = LocalQueueState::NextTurn;
                    self.publish_queue_capabilities(caps_before, step);
                }
                step.prompt_acknowledgement = Some(PromptAcknowledgement::Pending(request));
                self.activity.set_reserved(true);
                self.turn_boundary.retire();
                step.notification_preview = Some(Default::default());
                self.suggestion_turn = None;
                self.prediction_turn = None;
                step.events.push(Event::PromptSuggestionCleared);
            }
            PromptMode::Steer => {
                let turn = self
                    .turn()
                    .ok_or("There is no known active Codex turn to steer")?
                    .to_owned();
                self.call(step, "turn/steer", json!({"threadId":self.thread,"expectedTurnId":turn,"clientUserMessageId":client,"input":input}), Pending::Steer)?;
                let request = sent_request(step, "turn/steer")?;
                self.submissions
                    .steered(turn, client, request.clone(), Some(input));
                step.prompt_acknowledgement = Some(PromptAcknowledgement::Pending(request));
            }
            PromptMode::Queue => unreachable!("handled above"),
        }
        Ok(())
    }

    fn enqueue_local_prompt(
        &mut self,
        text: String,
        attachments: Vec<Attachment>,
        input: Vec<Value>,
        step: &mut Step,
    ) -> Result<(), String> {
        let count = self.local_queue.len() + usize::from(self.staged_queue.is_some());
        if count >= chat::QueuedMessage::LIMIT {
            return Err("Codex has as many messages waiting as it can hold. Send the queued ones first, or remove one.".into());
        }
        let held_bytes: usize = self
            .local_queue
            .iter()
            .chain(self.staged_queue.iter().map(|(_, entry)| entry))
            .map(|entry| entry.bytes)
            .sum();
        let available = MAX_QUEUED_BYTES.saturating_sub(held_bytes);
        let bytes = encoded_len(&Value::Array(input), available).map_err(|_| {
            "Codex queued messages exceed the retained input limit; wait for delivery or remove a queued message".to_owned()
        })?;
        for attachment in &attachments {
            crate::chat::attachment_assets::retain(attachment)?;
        }
        let caps_before = self.capabilities();
        self.next_local_queued = self
            .next_local_queued
            .checked_add(1)
            .ok_or("Codex queued message ID overflow")?;
        let id = format!(
            "codex-queued:{}:{}",
            self.local_queue_tag, self.next_local_queued
        );
        let written_after_stop =
            self.stopped.is_some() && (self.activity.is_busy() || self.stop_unconfirmed());
        if self.local_queue.is_empty()
            && let Some((_, kind)) = &self.turn_blocking_failure
        {
            let state = match kind {
                chat::failure::FailureKind::Authentication => LocalQueueState::ForSignIn,
                chat::failure::FailureKind::AccountLimit
                | chat::failure::FailureKind::NoAllowance => LocalQueueState::ForUsageLimit,
                _ => LocalQueueState::NextTurn,
            };
            self.local_queue_state.escalate(state);
        }
        if let Some(stopped) = &mut self.stopped
            && (self.activity.is_busy() || self.stop_unconfirmed())
        {
            stopped.written.push(id.clone());
        }
        self.local_queue.push_back(LocalQueued::new(
            id,
            text,
            attachments,
            bytes,
            written_after_stop,
        ));
        step.prompt_queued = true;
        self.queue_changed(step);
        self.publish_queue_capabilities(caps_before, step);
        Ok(())
    }

    /// Other input went to Codex before it named the compaction's turn.
    fn relinquish_compaction(&mut self, step: &mut Step) {
        if !self.compaction_attribution_lost
            && let Some(compaction) = &mut self.tracked_compaction
            && compaction.outcome.is_none()
            && std::mem::take(&mut compaction.report)
        {
            step.compaction = Some(crate::agent_execution::CompactionOutcome::Unconfirmed(
                "Codex accepted other input before compaction could be confirmed".into(),
            ));
        }
    }
}
