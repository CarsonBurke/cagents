use super::*;

impl Claude {
    /// The one call, in any transcript, a task's `tool_use_id` names, unless
    /// that call starts or resumes a subagent. An Agent's task is its
    /// subagent, and a resumed agent's task names the `SendMessage` that
    /// resumed it: both report on the agent, not on work the call started.
    ///
    /// A background command the tool cache let go of while it ran is still
    /// its call.
    pub(super) fn task_call(&self, tool: &str) -> Option<ScopedId> {
        let mut calls = self
            .tools
            .iter()
            .chain(&self.evicted_launches)
            .filter(|(key, _)| key.id == tool);
        let (call, tool) = calls.next()?;
        (calls.next().is_none() && !matches!(tool.kind, ToolKind::Agent | ToolKind::SendMessage))
            .then(|| call.clone())
    }

    /// A shell command Claude Code moved to the background is acknowledged
    /// at once, with the task's ID and the file its output goes to, which are
    /// the model's to use. The command has not finished: it runs until its
    /// task's notification settles it, which a replayed history may already
    /// hold.
    ///
    /// Returns whether a prior completion already settled the command.
    pub(super) fn background_launch(
        &self,
        tool: &str,
        history: bool,
        content: &mut ItemContent,
    ) -> bool {
        let ItemContent::Command {
            output,
            status: status @ ToolStatus::Succeeded,
            action: CommandAction::Run,
            ..
        } = content
        else {
            return false;
        };
        output.clear();
        *status = ToolStatus::Running;
        let outcome = self
            .task_outcomes
            .iter()
            .find(|(call, _)| call == tool)
            .map(|(_, outcome)| TaskOutcome {
                status: outcome.status,
                exit_code: outcome.exit_code,
                summary: self.tool_bodies.load(&outcome.summary).unwrap_or_default(),
            });
        match outcome.as_ref().or_else(|| self.history_outcomes.get(tool)) {
            Some(outcome) => {
                outcome.settle(content);
                true
            }
            // A history that never recorded the outcome cannot be waited on:
            // the Claude Code process that ran the command ended, and its
            // background commands with it. How the command went is unknown,
            // so it is not shown as having succeeded.
            None if history => {
                *status = ToolStatus::Stopped;
                output.push_str(UNRECORDED_BACKGROUND_RESULT);
                false
            }
            None => false,
        }
    }

    /// Settle the call a background task's notification names, wherever it
    /// is shown, and keep the outcome for a launch acknowledgement still to
    /// come.
    pub(super) fn settle_task_call(&mut self, tool: &str, outcome: TaskOutcome, step: &mut Step) {
        self.remember_outcome(tool, &outcome);
        let Some(key) = self.task_call(tool) else {
            return;
        };
        let item = self
            .tools
            .get(&key)
            .or_else(|| self.evicted_launches.get(&key))
            .and_then(|tool| tool.load(&self.tool_bodies));
        self.launches.retain(|known| known != &key);
        self.forget_evicted_launch(&key);
        let Some(mut item) = item else {
            if let Some(tool) = self.tools.get_mut(&key) {
                tool.status = Some(outcome.status);
            }
            step.events.push(key.settlement_with(
                outcome.status,
                outcome.exit_code,
                Some(chat::ToolSettlementDetail::CommandSummary(outcome.summary)),
            ));
            return;
        };
        let before = item.content.clone();
        outcome.settle(&mut item.content);
        if item.content == before {
            return;
        }
        self.tool(key.parent.as_deref(), &item);
        step.events.push(match key.parent {
            Some(parent) => Event::SubagentItem { id: parent, item },
            None => Event::Item(item),
        });
    }

    /// Remember which call a background shell task belongs to.
    pub(super) fn command_task_call(&mut self, task: &str, tool: &str) {
        self.level_tasks_due = true;
        self.command_task_calls.retain(|(known, _)| known != task);
        self.command_task_calls
            .push_back((task.to_owned(), tool.to_owned()));
        if self.command_task_calls.len() > MAX_TOOLS {
            self.command_task_calls.pop_front();
        }
    }

    /// Stops the command its row `item` started, by the task ID Claude Code
    /// lists it under now. The call that started it is all that says which
    /// task that is: one Claude Code no longer lists has ended, and a call
    /// that names several says nothing of which was meant.
    pub(super) fn stop_background(&mut self, item: &str) -> Result<Step, String> {
        let mut tasks = self
            .command_task_calls
            .iter()
            .filter(|(task, tool)| tool == item && self.lists_task(task))
            .map(|(task, _)| task);
        let task = tasks.next().ok_or(chat::NOT_RUNNING)?.clone();
        if tasks.next().is_some() {
            return Err("Claude lists more than one command under this step".into());
        }
        self.control(json!({"subtype":"stop_task", "task_id":task, "_cagents_item":item}))
    }

    fn lists_task(&self, task: &str) -> bool {
        self.level_tasks.iter().any(|(listed, _)| listed == task)
    }

    /// Claude Code refused to stop `task`. That is the asker's to be told,
    /// unless the command has ended anyway or another request to stop it is
    /// still to be answered.
    pub(super) fn background_stop_refused(
        &self,
        item: &str,
        task: &str,
        reason: &str,
        step: &mut Step,
    ) {
        let asked_again = self
            .controls
            .values()
            .any(|request| request["subtype"] == "stop_task" && request["task_id"] == task);
        if self.lists_task(task) && !asked_again {
            step.events.push(Event::Unstopped {
                item: item.into(),
                reason: match reason {
                    "" => "Claude gave no reason".into(),
                    reason => reason.into(),
                },
            });
        }
    }

    /// Reports what runs in the background besides agents, once that
    /// changes. Only the level says so: a task whose end went unseen leaves
    /// it all the same, so nothing is said to run after it stopped.
    pub(super) fn publish_level_tasks(&mut self, step: &mut Step) {
        if !std::mem::take(&mut self.level_tasks_due) {
            return;
        }
        let tasks = self.level_tasks.iter().map(|(id, task)| Task {
            item: self
                .command_task_calls
                .iter()
                .find(|(known, _)| known == id)
                .map(|(_, tool)| tool.clone()),
            ..task.clone()
        });
        let tasks = Tasks::new(tasks);
        if tasks != self.published_tasks {
            self.published_tasks = tasks.clone();
            step.events.push(Event::LeftRunning(tasks));
        }
        let commands = self
            .level_tasks
            .iter()
            .filter(|(_, task)| task.command)
            .map(|(_, task)| task.label.clone())
            .collect::<Vec<_>>();
        if commands != self.published_commands {
            self.published_commands.clone_from(&commands);
            step.events.push(Event::BackgroundCommands(commands));
        }
    }

    /// Claude Code's level signal: every live background task, replacing the
    /// last set. The edge frames that start and end a task can go missing,
    /// so a task leaving the level is what says it stopped running.
    ///
    /// An agent that leaves it while background work it started is still in
    /// it has paused on that work, even when its notification only said it
    /// completed. One that leaves with none, still shown as running, ended
    /// without a notice reaching this conversation; how it went is unknown.
    /// So is how a command went that leaves it before its notice arrives.
    /// A notice that arrives later still says.
    pub(super) fn background_level(&mut self, frame: &Value, step: &mut Step) {
        let Some(tasks) = frame["tasks"].as_array() else {
            return;
        };
        let live = tasks
            .iter()
            .filter_map(|task| task["task_id"].as_str())
            .map(str::to_owned)
            .collect::<HashSet<_>>();
        for task in tasks {
            if let (Some(id), Some(parent)) =
                (task["task_id"].as_str(), task["parent_task_id"].as_str())
            {
                self.task_parent(id, parent);
            }
        }
        // A task that is not activity, such as a watcher, keeps nothing waiting.
        let activity = tasks
            .iter()
            .filter(|task| task["ambient"].as_bool() != Some(true));
        let launchers = activity
            .clone()
            .filter_map(|task| task["parent_task_id"].as_str())
            .collect::<HashSet<_>>();
        self.level_tasks = activity
            .clone()
            .filter(|task| task["task_type"] != "local_agent")
            .filter_map(|task| {
                let command = task["task_type"] == "local_bash";
                let label = task["description"].as_str().unwrap_or_default();
                Some((
                    task["task_id"].as_str()?.to_owned(),
                    Task::new(None, label, command),
                ))
            })
            .collect();
        self.level_tasks_due = true;
        self.level_activity = activity
            .filter_map(|task| task["task_id"].as_str())
            .map(str::to_owned)
            .collect();
        let Some(previous) = self.background_level.replace(live.clone()) else {
            return;
        };
        let mut left = previous.difference(&live).cloned().collect::<Vec<_>>();
        left.sort();
        for task in left {
            match self.task_agent(&task, None, false) {
                Ok(Some(owner)) => {
                    let ended = self.ended_agent(&owner);
                    let waiting = self.waiting_agents.contains(&owner);
                    if launchers.contains(task.as_str()) {
                        if !waiting
                            && !matches!(ended, Some(ToolStatus::Stopped | ToolStatus::Failed))
                        {
                            self.update_task_agent(
                                &task,
                                Some(&owner),
                                false,
                                Some(ToolStatus::Waiting),
                                ToolStatus::Waiting,
                                Some(WAITING_ON_BACKGROUND),
                                step,
                            );
                        }
                    } else if ended.is_none() && !waiting && self.background_agents.contains(&owner)
                    {
                        self.unreported_agents.retain(|known| known != &owner);
                        self.unreported_agents.push_back(owner.clone());
                        if self.unreported_agents.len() > MAX_TOOLS {
                            self.unreported_agents.pop_front();
                        }
                        self.update_task_agent(
                            &task,
                            Some(&owner),
                            false,
                            Some(ToolStatus::Ended),
                            ToolStatus::Ended,
                            Some(ENDED_UNREPORTED),
                            step,
                        );
                    }
                }
                Ok(None) => {
                    let call = self
                        .command_task_calls
                        .iter()
                        .find(|(known, _)| known == &task)
                        .map(|(_, call)| call.clone());
                    if let Some(call) = call
                        && self.launches.iter().any(|launch| launch.id == call)
                    {
                        self.settle_task_call(&call, TaskOutcome::new(ToolStatus::Ended, ""), step);
                    }
                    self.tasks.retain(|running| running != &task);
                    self.task_ended(&task, ToolStatus::Ended);
                    self.foreground_tasks.retain(|known| known != &task);
                    let row = ScopedId::new(None, &format!("claude-task:{task}"));
                    if self.tools.get(&row).and_then(|item| item.status)
                        == Some(ToolStatus::Running)
                    {
                        self.settle_task_row(&task, ToolStatus::Ended, step);
                    }
                }
                Err(()) => {}
            }
        }
    }

    /// Remember that `parent` started `task`, as the newest link. Past the
    /// bound, the oldest link no live work leads through goes first: a helper
    /// paused on its work reports nothing, so its link to the agent it serves
    /// is refreshed by nothing either.
    pub(super) fn task_parent(&mut self, task: &str, parent: &str) {
        if task == parent {
            return;
        }
        self.task_parents.retain(|(known, _)| known != task);
        self.task_parents.push_back((task.into(), parent.into()));
        if self.task_parents.len() <= MAX_TOOLS {
            return;
        }
        let mut in_use = HashSet::new();
        for live in &self.level_activity {
            let mut at = live.as_str();
            while in_use.insert(at.to_owned()) {
                match self.task_parents.iter().find(|(known, _)| known == at) {
                    Some((_, parent)) => at = parent,
                    None => break,
                }
            }
        }
        let stale = self
            .task_parents
            .iter()
            .position(|(known, _)| !in_use.contains(known))
            .unwrap_or(0);
        self.task_parents.remove(stale);
    }

    /// The task an agent runs as: Claude Code names an agent's task by the
    /// agent ID it gave the agent.
    pub(super) fn agent_task(&self, tool: &str) -> Option<&str> {
        self.agent_task_calls
            .iter()
            .rev()
            .find(|(known, _)| known == tool)
            .map(|(_, task)| task)
            .or_else(|| {
                self.agent_calls
                    .iter()
                    .rev()
                    .find(|(_, known)| known == tool)
                    .map(|(agent, _)| agent)
            })
            .map(String::as_str)
    }

    /// Whether `task`, or work it started at any depth, is activity in the
    /// last level.
    fn level_holds(&self, task: &str) -> bool {
        self.level_activity.iter().any(|live| {
            let mut at = live.as_str();
            // Each step goes one task further up; a cycle can't outlast them.
            for _ in 0..=self.task_parents.len() {
                if at == task {
                    return true;
                }
                match self.task_parents.iter().find(|(known, _)| known == at) {
                    Some((_, parent)) => at = parent,
                    None => return false,
                }
            }
            false
        })
    }

    /// Give each agent waiting on its own background work, none of which the
    /// level still holds, until [`STRANDED_AGENT_GRACE`] to be resumed.
    /// Claude Code resumes one when its work reports back, so between levels
    /// the agent can be briefly absent with nothing to wait on. One whose work
    /// was stopped, or that never resumes, would otherwise wait forever and
    /// keep its conversation at work.
    pub(super) fn review_stranded_agents(&mut self, now: Instant) {
        if self.background_level.is_none() {
            // Nothing says what is still running.
            self.stranded_agents.clear();
            return;
        }
        let waiting = self.waiting_agents.iter().cloned().collect::<Vec<_>>();
        self.stranded_agents
            .retain(|tool, _| waiting.contains(tool));
        for tool in waiting {
            // An agent whose task isn't known can't be followed in the level.
            let Some(task) = self.agent_task(&tool) else {
                self.stranded_agents.remove(&tool);
                continue;
            };
            if self.level_holds(task) {
                self.stranded_agents.remove(&tool);
            } else if !self.stranded_agents.contains_key(&tool)
                // Only work the level was seen to attribute to the agent says
                // it is gone: a version that names no task's parent says
                // nothing of whose work is left.
                && self.task_parents.iter().any(|(_, parent)| parent == task)
            {
                self.stranded_agents
                    .insert(tool, now + STRANDED_AGENT_GRACE);
            }
        }
    }

    pub(super) fn stranded_deadline(&self) -> Option<Instant> {
        self.stranded_agents.values().min().copied()
    }

    /// End the agent whose grace ran out first, if one has, as one that
    /// stopped without reporting: a notice that arrives later still says how
    /// it went, and a resumed run works again.
    pub(super) fn expire_stranded_agent(&mut self, now: Instant) -> Option<Step> {
        let tool = self
            .stranded_agents
            .iter()
            .filter(|(_, at)| **at <= now)
            .min_by_key(|(_, at)| **at)
            .map(|(tool, _)| tool.clone())?;
        self.stranded_agents.remove(&tool);
        let mut step = Step::default();
        let Some(task) = self
            .agent_task(&tool)
            .filter(|_| self.waiting_agents.contains(&tool))
            .map(str::to_owned)
        else {
            return Some(step);
        };
        self.unreported_agents.retain(|known| known != &tool);
        self.unreported_agents.push_back(tool.clone());
        if self.unreported_agents.len() > MAX_TOOLS {
            self.unreported_agents.pop_front();
        }
        self.update_task_agent(
            &task,
            Some(&tool),
            false,
            Some(ToolStatus::Ended),
            ToolStatus::Ended,
            Some(STRANDED),
            &mut step,
        );
        self.reconcile_waiting_agents(&mut step);
        // It has stopped waiting whether or not its row changed.
        self.waiting_agents.remove(&tool);
        Some(step)
    }

    /// Keep how a task ended for a launch acknowledgement still to come.
    pub(super) fn remember_outcome(&mut self, tool: &str, outcome: &TaskOutcome) {
        let previous = self.task_outcomes.iter().position(|(call, _)| call == tool);
        let summary = self.tool_bodies.save(
            &outcome.summary,
            outcome.summary.len(),
            previous.map(|index| &self.task_outcomes[index].1.summary),
        );
        let old = previous.and_then(|index| self.task_outcomes.remove(index));
        self.task_outcomes.push_back((
            tool.to_owned(),
            RememberedOutcome {
                status: outcome.status,
                exit_code: outcome.exit_code,
                summary,
            },
        ));
        if let Some((_, old)) = old.or_else(|| {
            (self.task_outcomes.len() > MAX_TOOLS)
                .then(|| self.task_outcomes.pop_front())
                .flatten()
        }) {
            self.tool_bodies.remove(old.summary);
        }
    }

    /// Remember what a frame from inside an agent, or a task's lifecycle,
    /// says runs nested, whatever depth that agent is at.
    pub(super) fn observe_nested(&mut self, frame: &Value) {
        for (name, call) in spawning_calls(frame) {
            if name == "SendMessage" {
                self.nested_messages.insert(call);
            } else {
                self.nested_calls.insert(call);
            }
        }
        // An agent's task says how deep it was spawned; the lead's own
        // agents are at depth one.
        if string(frame, "subtype") == "task_started"
            && frame["spawn_depth"].as_u64().is_some_and(|depth| depth > 1)
        {
            self.nested_calls.insert(string(frame, "tool_use_id"));
        }
        // A helper resumed by message forwards its conversation under the
        // call that first started it, which this conversation may never have
        // seen: the worker started it before Claude Code restarted, or long
        // enough ago that the call has left the tool cache. Each forwarded
        // frame names the helper's task, which its resumed run's task_started
        // has already shown to be nested.
        if let Some(call) = frame["parent_tool_use_id"]
            .as_str()
            .filter(|call| !call.is_empty())
            && frame["agent_id"]
                .as_str()
                .is_some_and(|task| self.nested_tasks.contains(task))
        {
            self.nested_calls.insert(call);
        }
    }

    /// Whether a call started a conversation inside one of this
    /// conversation's agents, rather than one of its own.
    pub(super) fn nested_call(&self, tool: &str) -> bool {
        !self.tools.contains_key(&ScopedId::new(None, tool))
            && !self.represented_agents.contains(tool)
            && (self.nested_calls.contains(tool) || self.nested_agent_tool(tool))
    }

    pub(super) fn nested_agent_tool(&self, tool: &str) -> bool {
        !self.tools.contains_key(&ScopedId::new(None, tool))
            && !self.represented_agents.contains(tool)
            && self.tools.iter().any(|(key, item)| {
                key.id == tool && key.parent.is_some() && item.kind == ToolKind::Agent
            })
    }

    pub(super) fn agent_tool(&self, tool: &str) -> bool {
        self.tools.contains_key(&ScopedId::new(None, tool))
            && self.unique_tool_kind(tool, ToolKind::Agent)
    }

    pub(super) fn unique_tool_kind(&self, tool: &str, expected: ToolKind) -> bool {
        let mut candidates = self.tools.iter().filter(|(key, _)| key.id == tool);
        candidates
            .next()
            .is_some_and(|(_, item)| item.kind == expected)
            && candidates.next().is_none()
    }

    /// Notifications have no transcript scope. Resolve only one existing Agent,
    /// and never let a contradictory tool hint retarget a known task owner.
    pub(super) fn task_agent(
        &self,
        task: &str,
        reported: Option<&str>,
        started: bool,
    ) -> Result<Option<String>, ()> {
        if reported.is_some_and(|tool| {
            self.nested_call(tool) && self.tools.keys().filter(|key| key.id == tool).count() <= 1
        }) {
            // An unscoped lifecycle notice for a helper of a worker cannot
            // promote that helper into a direct child of the lead. The helper
            // may have left the tool cache; a raw ID that more than one
            // transcript uses is ambiguous and resolves below.
            return Err(());
        }
        let launched = self
            .agent_calls
            .iter()
            .find(|(agent, _)| agent == task)
            .map(|(_, tool)| tool.as_str());
        let bindings = || {
            self.agent_task_calls
                .iter()
                .filter(|(_, known)| known == task)
        };
        let owner = launched
            .or_else(|| {
                bindings()
                    .find(|(tool, _)| self.represented_agent(tool))
                    .map(|(tool, _)| tool.as_str())
            })
            .or_else(|| bindings().next().map(|(tool, _)| tool.as_str()));
        if let Some(owner) = owner {
            if (self.tools.keys().any(|key| key.id == owner) && !self.agent_tool(owner))
                || bindings().any(|(tool, _)| {
                    tool != owner
                        && (self.represented_agent(tool)
                            || (launched.is_none() && !self.represented_agent(owner)))
                })
            {
                return Err(());
            }
            // SendMessage names its own call when it restarts an Agent. That
            // alias is valid on the start, on its already recorded task, or
            // when it is that SendMessage call: a resumed run's start need not
            // name it, but its receipt does.
            if reported.is_some_and(|tool| {
                tool != owner
                    && (self.represented_agent(tool)
                        || self.is_superseded(tool)
                        || (!started
                            && !self.unique_tool_kind(tool, ToolKind::SendMessage)
                            && !bindings().any(|(known, _)| known == tool)))
            }) {
                return Err(());
            }
            // A task can arrive before its Agent tool. Retain its bounded
            // lifecycle binding without inventing that Agent's presentation.
            return Ok(Some(owner.to_owned()));
        }
        let Some(tool) = reported.filter(|tool| self.represented_agent(tool)) else {
            return Ok(None);
        };
        // A launch acknowledgement's agentId need not match the task ID that
        // later reports on it. While the reported Agent is still running in the
        // background, that acknowledgement alone does not contradict its tool.
        if !started
            && (self
                .agent_task_calls
                .iter()
                .any(|(known, bound)| known == tool && bound != task)
                || (!self.background_agents.contains(tool)
                    && self
                        .agent_calls
                        .iter()
                        .any(|(bound, known)| known == tool && bound != task)))
        {
            return Err(());
        }
        Ok(Some(tool.to_owned()))
    }

    /// Shared live-text/system lifecycle reducer. A terminal receipt preserves
    /// an earlier stop; only an actual task_started can restart that owner.
    pub(super) fn update_task_agent(
        &mut self,
        task: &str,
        owner: Option<&str>,
        started: bool,
        ended: Option<ToolStatus>,
        status: ToolStatus,
        detail: Option<&str>,
        step: &mut Step,
    ) -> ToolStatus {
        let Some(tool) = owner else { return status };
        // The level ended this agent unseen; its notice now says how it went.
        let reported = (started || ended.is_some_and(|ended| ended != ToolStatus::Ended))
            && self
                .unreported_agents
                .iter()
                .position(|known| known == tool)
                .and_then(|index| self.unreported_agents.remove(index))
                .is_some();
        let background = self.background_agents.contains(tool)
            || ((self.represented_agent(tool)
                || (self.ended_agent(tool).is_none() && !self.is_superseded(tool)))
                && self
                    .agent_calls
                    .iter()
                    .any(|(agent, known)| agent == task && known == tool));
        if ended == Some(ToolStatus::Waiting) {
            if self.is_superseded(tool) {
                return ToolStatus::Ended;
            }
            if self.ended_agent(tool) == Some(ToolStatus::Stopped) {
                return ToolStatus::Stopped;
            }
            // It's alive, so it stays background work that a Stop ends and that
            // a later notice settles, whatever an earlier notice said.
            self.tasks.retain(|running| running != task);
            self.ended_agents.retain(|(known, _)| known != tool);
            self.background_agents.insert(tool.into());
            if self.represented_agent(tool) || background {
                let mut event = subagent_status(tool.into(), ToolStatus::Waiting, detail, true);
                if !self.represented_agent(tool) {
                    if let Some(profile) = self.agent_profiles.get(tool)
                        && let Event::Subagent {
                            kind,
                            description,
                            model,
                            ..
                        } = &mut event
                    {
                        *kind = profile.label.kind.clone();
                        *description = profile.label.description.clone();
                        *model = profile.model.clone();
                        if !kind.is_empty() {
                            self.labelled_agents.insert(tool.into());
                        }
                    }
                    self.represented_agents.set(tool, ToolStatus::Waiting);
                } else {
                    self.set_represented_status(tool, ToolStatus::Waiting);
                }
                step.events.push(event);
            }
            return ToolStatus::Waiting;
        }
        if self.is_superseded(tool) {
            return ToolStatus::Ended;
        }
        let status = if started {
            self.ended_agents.retain(|(known, _)| known != tool);
            if self
                .agent_row_status(tool)
                .is_some_and(|status| status != ToolStatus::Running)
                && !self.restarted_agents.iter().any(|known| known == tool)
            {
                self.restarted_agents.push_back(tool.into());
                if self.restarted_agents.len() > MAX_TOOLS {
                    self.restarted_agents.pop_front();
                }
            }
            ToolStatus::Running
        } else if ended.is_some() && self.ended_agent(tool) == Some(ToolStatus::Stopped) {
            ToolStatus::Stopped
        } else if ended.is_none()
            && let Some(prior) = self.ended_agent(tool)
        {
            // A late progress frame doesn't reopen what has ended.
            prior
        } else {
            status
        };
        if !started && ended.is_some() {
            self.tasks.retain(|running| running != task);
            self.task_ended(task, status);
            if self.ended_agent(tool) != Some(ToolStatus::Stopped) {
                self.ended_agents.retain(|(known, _)| known != tool);
                self.ended_agents.push_back((tool.into(), status));
                if self.ended_agents.len() > MAX_TOOLS {
                    self.ended_agents.pop_front();
                }
            }
        }
        // The child's own result already settled this Agent with its exact
        // diagnostic. Repeating the same terminal status would clear it.
        let settled = !started
            && !reported
            && ended.is_some()
            && !self.background_agents.contains(tool)
            && !self.restarted_agents.iter().any(|known| known == tool)
            && self.agent_row_status(tool) == Some(status);
        let visible = !self.is_superseded(tool)
            && (self.represented_agent(tool) || self.background_agents.contains(tool));
        if !settled && visible && (background || started || ended.is_some()) {
            let (kind, description, model) = if !self.represented_agent(tool) {
                let profile = self.agent_profiles.get(tool).cloned().unwrap_or_default();
                if !profile.label.kind.is_empty() {
                    self.labelled_agents.insert(tool.into());
                }
                self.represented_agents.set(tool, status);
                (profile.label.kind, profile.label.description, profile.model)
            } else {
                self.set_represented_status(tool, status);
                (String::new(), String::new(), None)
            };
            step.events.push(Event::Subagent {
                model,
                waiting: None,
                // A new run or a sign of life replaces what the last run said.
                detail: detail.map(str::to_owned).or_else(|| {
                    (started || reported || self.waiting_agents.contains(tool)).then(String::new)
                }),
                id: tool.into(),
                kind,
                description,
                status: Some(status),
                background: background.then_some(true),
            });
            if background && status == ToolStatus::Running {
                self.background_agents.insert(tool.into());
            } else if status != ToolStatus::Running {
                self.background_agents.remove(tool);
                self.restarted_agents.retain(|known| known != tool);
            }
        }
        status
    }

    /// A notice naming a call its task has since moved on from describes the
    /// earlier run, not the one now going.
    pub(super) fn notice_predates_restart(&self, reported: &str, task: &str) -> bool {
        let newest = self
            .agent_task_calls
            .iter()
            .rev()
            .find(|(_, known)| known == task)
            .map(|(tool, _)| tool.as_str());
        newest.is_some_and(|newest| newest != reported)
            && self
                .agent_task_calls
                .iter()
                .any(|(tool, known)| tool == reported && known == task)
    }

    /// Mark a task's own row, if it has one, as ended. A stop stays a stop.
    pub(super) fn settle_task_row(&mut self, task: &str, status: ToolStatus, step: &mut Step) {
        let id = format!("claude-task:{task}");
        let visible = self.visible_task_rows.contains(&id);
        let key = ScopedId::new(None, &id);
        // A Bash task's row is a command; an agent's or workflow's is a tool.
        if let Some(tool) = self.tools.get_mut(&key)
            && let Some(current) = &mut tool.status
        {
            if *current != ToolStatus::Stopped {
                *current = status;
            }
            let status = *current;
            if visible {
                step.events.push(
                    tool.load(&self.tool_bodies)
                        .map_or_else(|| key.settlement(status, None, None), Event::Item),
                );
            }
        }
    }

    /// Claude Code can report a finished task only as a user-role notification.
    /// Settle what it names, so that a session which never receives the
    /// `system` form does not show that task running forever.
    pub(super) fn settle_live_notifications(&mut self, frame: &Value, step: &mut Step) {
        let Some(content) = recorded_notification(frame) else {
            return;
        };
        for (tool, outcome) in notified_calls(&content) {
            if self.task_call(&tool).is_some() {
                self.settle_task_call(&tool, outcome, step);
            }
        }
        for (reported, task, notice) in live_notifications(&content) {
            if task.is_empty() {
                continue;
            }
            let (status, detail) = match notice {
                TaskNotice::Ended(status) => (status, None),
                TaskNotice::Elsewhere => (ToolStatus::Stopped, Some(REPORTS_ELSEWHERE)),
                TaskNotice::Waiting => (ToolStatus::Waiting, Some(WAITING_ON_BACKGROUND)),
                TaskNotice::Running => (ToolStatus::Running, None),
            };
            // Only an Agent's notice settles its Agent, and a contradictory
            // identity settles nothing. Other tasks, such as a Monitor, notify
            // while they still run, and an unmatched advisory stays a Delivery.
            let owner = match self.task_agent(
                &task,
                (!reported.is_empty()).then_some(reported.as_str()),
                false,
            ) {
                Ok(Some(owner)) => owner,
                Ok(None) => {
                    // A Bash or workflow task has no Agent to settle, only its row.
                    if status != ToolStatus::Running {
                        self.tasks.retain(|running| running != &task);
                        self.task_ended(&task, status);
                        self.settle_task_row(&task, status, step);
                    }
                    continue;
                }
                Err(()) => continue,
            };
            if self.notice_predates_restart(&reported, &task) {
                continue;
            }
            // A check-in about work already running changes nothing, unless
            // the Agent was last reported as waiting: then it has resumed.
            let running = notice == TaskNotice::Running;
            if running && !self.waiting_agents.contains(&owner) {
                continue;
            }
            let id = format!("claude-task:{task}");
            let key = ScopedId::new(None, &id);
            let failure_detail = (status == ToolStatus::Failed).then(|| {
                let element = notification_elements(&content).into_iter().find(|element| {
                    notification_tasks(element)
                        .iter()
                        .any(|known| known == &task)
                });
                element
                    .map(notification_failure_detail)
                    .unwrap_or_else(|| "The agent failed without reporting a reason".into())
            });
            let status = self.update_task_agent(
                &task,
                Some(&owner),
                false,
                (!running).then_some(status),
                status,
                failure_detail.as_deref().or(detail),
                step,
            );
            if !running {
                self.tasks.retain(|running| running != &task);
                self.task_ended(&task, status);
            }
            let represented = self.represented_agent(&owner);
            if let Some(tool) = self.tools.get_mut(&key)
                && tool.kind == ToolKind::Tool
            {
                tool.status = Some(status);
                if represented {
                    if self.visible_task_rows.remove(&id) {
                        step.events.push(Event::ItemsRemoved { ids: vec![id] });
                    }
                } else if self.visible_task_rows.contains(&id) {
                    step.events.push(
                        tool.load(&self.tool_bodies)
                            .map_or_else(|| key.settlement(status, None, None), Event::Item),
                    );
                }
            }
        }
    }

    /// Whether `tool` already has a `Subagent` row in the current conversation
    /// (either via an `Agent` call in `self.tools` or via `represented_agents`).
    pub(super) fn represented_agent(&self, tool: &str) -> bool {
        self.agent_tool(tool) || self.represented_agents.contains(tool)
    }

    /// Latest known status of a represented agent row.
    pub(super) fn agent_row_status(&self, tool: &str) -> Option<ToolStatus> {
        self.tools
            .get(&ScopedId::new(None, tool))
            .and_then(|call| call.status)
            .or_else(|| self.represented_agents.status(tool))
    }

    pub(super) fn set_represented_status(&mut self, tool: &str, status: ToolStatus) {
        if self.represented_agents.contains(tool) {
            self.represented_agents.set(tool, status);
        }
    }

    pub(super) fn known_direct_agent(&self, tool: &str) -> bool {
        self.represented_agent(tool)
            || self.ended_agent(tool).is_some()
            || self.is_superseded(tool)
            || self.agent_profiles.get(tool).is_some()
            || self.agent_calls.iter().any(|(_, known)| known == tool)
            || self.agent_task_calls.iter().any(|(known, _)| known == tool)
    }

    pub(super) fn record_agent_profile(
        &mut self,
        id: &str,
        label: AgentLabel,
        model: Option<String>,
    ) {
        let background = &self.background_agents;
        let represented = &self.represented_agents;
        self.agent_profiles.record(id, label, model, |known| {
            background.contains(known)
                || represented
                    .status(known)
                    .is_some_and(|s| matches!(s, ToolStatus::Running | ToolStatus::Waiting))
        });
    }

    pub(super) fn record_agent_profile_fallback(
        &mut self,
        id: &str,
        kind: &str,
        description: &str,
    ) {
        let background = &self.background_agents;
        let represented = &self.represented_agents;
        self.agent_profiles
            .record_fallback(id, kind, description, |known| {
                background.contains(known)
                    || represented
                        .status(known)
                        .is_some_and(|s| matches!(s, ToolStatus::Running | ToolStatus::Waiting))
            });
    }

    /// Keep the waiting set in step with what this frame reported, and treat
    /// anything a waiting agent's own conversation produced as it resuming.
    pub(super) fn reconcile_waiting_agents(&mut self, step: &mut Step) {
        let mut resumed = Vec::new();
        for event in &step.events {
            match event {
                Event::Subagent {
                    id,
                    status: Some(status),
                    ..
                } => {
                    resumed.retain(|known| known != id);
                    if *status == ToolStatus::Waiting {
                        self.waiting_agents.insert(id.clone());
                    } else {
                        self.waiting_agents.remove(id);
                    }
                }
                Event::SubagentItem { id, .. } | Event::SubagentTextDelta { id, .. }
                    if self.waiting_agents.contains(id) && !resumed.contains(id) =>
                {
                    resumed.push(id.clone());
                }
                _ => {}
            }
        }
        for id in resumed {
            self.waiting_agents.remove(&id);
            self.set_represented_status(&id, ToolStatus::Running);
            step.events
                .push(subagent_status(id, ToolStatus::Running, Some(""), true));
        }
    }

    pub(super) fn is_superseded(&self, tool: &str) -> bool {
        self.superseded_agents.iter().any(|known| known == tool)
    }

    pub(super) fn agent_call(&mut self, agent: &str, tool: &str) -> Option<String> {
        if self.is_superseded(tool) {
            return None;
        }
        let previous = self
            .agent_calls
            .iter()
            .rev()
            .find(|(known, old)| known == agent && old != tool)
            .map(|(_, old)| old.clone());
        if let Some(previous) = &previous {
            self.superseded_agents.push_back(previous.clone());
            if self.superseded_agents.len() > MAX_TOOLS {
                self.superseded_agents.pop_front();
            }
            self.background_agents.remove(previous);
            self.waiting_agents.remove(previous);
            self.set_represented_status(previous, ToolStatus::Ended);
            self.restarted_agents.retain(|known| known != previous);
            self.ended_agents.retain(|(known, _)| known != previous);
            self.ended_agents
                .push_back((previous.clone(), ToolStatus::Ended));
            let prior_tasks = self
                .agent_task_calls
                .iter()
                .filter(|(known, _)| known == previous)
                .map(|(_, task)| task.clone())
                .collect::<Vec<_>>();
            self.agent_task_calls.retain(|(known, _)| known != previous);
            for task in prior_tasks {
                if !self.agent_task_calls.iter().any(|(known, _)| known == tool) {
                    self.agent_task_calls.push_back((tool.into(), task));
                }
            }
        }
        self.agent_calls.retain(|(known, _)| known != agent);
        self.agent_calls.push_back((agent.into(), tool.into()));
        if self.agent_calls.len() > MAX_TOOLS {
            self.agent_calls.pop_front();
        }
        previous
    }
    pub(super) fn ended_agent(&self, tool: &str) -> Option<ToolStatus> {
        self.ended_agents
            .iter()
            .find(|(known, _)| known == tool)
            .map(|(_, status)| *status)
    }
    pub(super) fn track_carrier(&mut self, carrier: &str, ids: Vec<String>, parent: Option<&str>) {
        if !self.carrier_items.contains_key(carrier) {
            self.carrier_order.push_back(carrier.into());
        }
        self.carrier_items.insert(carrier.into(), ids);
        if let Some(parent) = parent {
            self.carrier_parent.insert(carrier.into(), parent.into());
        }
        while self.carrier_order.len() > 2048 {
            if let Some(old) = self.carrier_order.pop_front() {
                self.carrier_items.remove(&old);
                self.carrier_parent.remove(&old);
                self.carrier_offsets.remove(&old);
            }
        }
    }
    /// Settles the calls a stop cut short in the conversation `parent`
    /// names: those its last results refused, which the stop's record shows
    /// were stopped rather than declined, and, in the main conversation,
    /// every call still running in the foreground, which a stopped turn
    /// leaves without a result, with the calls running inside a foreground
    /// agent it stops. A call running in the background outlives the turn
    /// and reports its own end.
    pub(super) fn settle_stopped_calls(&mut self, parent: Option<&str>, step: &mut Step) {
        let scope = parent.filter(|id| !id.is_empty());
        let (mut settled, other): (Vec<ScopedId>, _) = std::mem::take(&mut self.refused_calls)
            .into_iter()
            .partition(|key| key.parent.as_deref() == scope);
        self.refused_calls = other;
        if scope.is_none() {
            let is_agent = |key: &ScopedId| {
                self.tools
                    .get(key)
                    .is_some_and(|item| item.kind == ToolKind::Agent)
            };
            let mut conversations = vec![None::<String>];
            let mut searched = HashSet::new();
            while let Some(conversation) = conversations.pop() {
                if !searched.insert(conversation.clone()) {
                    continue;
                }
                for key in self.tool_order.iter().chain(&self.agent_order) {
                    if key.parent == conversation
                        && !settled.contains(key)
                        && !self.launches.contains(key)
                        && !self.background_agents.contains(&key.id)
                        && self
                            .tools
                            .get(key)
                            .is_some_and(|item| item.status == Some(ToolStatus::Running))
                    {
                        settled.push(key.clone());
                    }
                }
                conversations.extend(
                    settled
                        .iter()
                        .filter(|key| key.parent == conversation && is_agent(key))
                        .map(|key| Some(key.id.clone())),
                );
            }
        }
        for key in settled {
            let Some(tool) = self.tools.get_mut(&key) else {
                continue;
            };
            if !matches!(tool.status, Some(ToolStatus::Denied | ToolStatus::Running)) {
                continue;
            }
            tool.status = Some(ToolStatus::Stopped);
            if tool.kind == ToolKind::Agent {
                step.events.push(subagent_status(
                    key.id.clone(),
                    ToolStatus::Stopped,
                    None,
                    false,
                ));
            }
            if let Some(item) = tool.load(&self.tool_bodies) {
                step.events.push(match key.parent {
                    Some(parent) => Event::SubagentItem { id: parent, item },
                    None => Event::Item(item),
                });
            } else {
                step.events
                    .push(key.settlement(ToolStatus::Stopped, None, None));
            }
        }
    }
    pub(super) fn update_usage(&mut self, value: &Value, step: &mut Step) {
        if !value.is_object() {
            return;
        }
        if let Some(n) = value["input_tokens"].as_u64() {
            self.usage.input_tokens = n;
            self.cache_read_tokens = value["cache_read_input_tokens"].as_u64().unwrap_or(0);
            self.cache_write_tokens = value["cache_creation_input_tokens"].as_u64().unwrap_or(0);
        }
        if let Some(n) = value["output_tokens"].as_u64() {
            self.usage.output_tokens = n;
        }
        self.usage.context_tokens = self
            .usage
            .input_tokens
            .saturating_add(self.cache_read_tokens)
            .saturating_add(self.cache_write_tokens);
        step.events.push(Event::Usage(self.usage.clone()));
    }
    /// A live `message_start` of the main conversation: its request started
    /// about now, and its usage says how much of the prompt the cache served
    /// and how long what it wrote to the cache lasts.
    pub(super) fn observe_request(&self, usage: &Value, step: &mut Step) {
        use chat::prompt_cache::Evidence;
        step.events.push(Event::PromptCache(Evidence::Request));
        if let Some(input) = usage["input_tokens"].as_u64() {
            step.events.push(Event::PromptCache(Evidence::Read {
                prompt: input
                    .saturating_add(self.cache_read_tokens)
                    .saturating_add(self.cache_write_tokens),
                cached: self.cache_read_tokens,
            }));
        }
        // Claude Code writes to a one-hour cache on a subscription and to a
        // five-minute one otherwise, such as in overage. A request that
        // writes to both keeps its newest context only as long as the shorter.
        let written = |key: &str| usage["cache_creation"][key].as_u64().unwrap_or(0) > 0;
        let ttl_ms = if written("ephemeral_5m_input_tokens") {
            Some(5 * 60 * 1000)
        } else if written("ephemeral_1h_input_tokens") {
            Some(60 * 60 * 1000)
        } else {
            None
        };
        if let Some(ttl_ms) = ttl_ms {
            step.events
                .push(Event::PromptCache(Evidence::Written { ttl_ms }));
        }
    }
    pub(super) fn retract(&mut self, value: &Value, step: &mut Step) -> Result<(), String> {
        let Some(carriers) = value.as_array() else {
            return Ok(());
        };
        let mut ids = Vec::new();
        let mut child_ids: HashMap<String, Vec<String>> = HashMap::new();
        for carrier in carriers {
            let carrier = carrier
                .as_str()
                .ok_or("Claude supersedes contains a non-string ID")?;
            if self.retracted.contains(carrier) {
                continue;
            }
            let resolved = if self.carrier_items.contains_key(carrier) {
                carrier.to_owned()
            } else if let Some(attachment) = self.delivered_peer_sources.remove(carrier) {
                self.delivered_peer_source_order
                    .retain(|source| source != carrier);
                self.remember_retracted(carrier);
                attachment
            } else {
                // A retraction is presentation fidelity, not correctness: a carrier that
                // aged out of the correlation window must never end the conversation.
                step.events.push(Event::Error {
                    message: "Claude retracted a message outside the retained correlation window; its original text stays displayed until the session is reloaded".into(),
                    fatal: false,
                });
                self.remember_retracted(carrier);
                continue;
            };
            let Some(items) = self.carrier_items.get(&resolved) else {
                // A retraction is presentation fidelity, not correctness: a carrier that
                // aged out of the correlation window must never end the conversation.
                step.events.push(Event::Error {
                    message: "Claude retracted a message outside the retained correlation window; its original text stays displayed until the session is reloaded".into(),
                    fatal: false,
                });
                self.remember_retracted(&resolved);
                continue;
            };
            if let Some(parent) = self.carrier_parent.get(&resolved) {
                child_ids
                    .entry(parent.clone())
                    .or_default()
                    .extend(items.iter().cloned());
            } else {
                ids.extend(items.iter().cloned());
            }
            self.delivered_peer_sources
                .retain(|_, attachment| attachment != &resolved);
            self.delivered_peer_source_order
                .retain(|source| self.delivered_peer_sources.contains_key(source));
            self.remember_retracted(&resolved);
        }
        // A held stop notice that Claude Code took back must not be drawn
        // later.
        if self
            .held_stop_notice
            .as_ref()
            .is_some_and(|held| ids.contains(&held.marker.id))
        {
            self.held_stop_notice = None;
        }
        for (parent, removed) in std::iter::once((None, &ids)).chain(
            child_ids
                .iter()
                .map(|(parent, ids)| (Some(parent.as_str()), ids)),
        ) {
            for id in removed {
                let key = ScopedId::new(parent, id);
                self.forget_tool(&key);
            }
            self.streams.remove_items(parent.unwrap_or(""), removed);
        }
        if !ids.is_empty() {
            step.events.push(Event::ItemsRemoved { ids });
        }
        for (id, ids) in child_ids {
            step.events.push(Event::SubagentItemsRemoved { id, ids });
        }
        Ok(())
    }
    /// Claude can stream a task's ending again when it attaches the queued
    /// notification to the turn. Keep the first delivery across the two
    /// sources, while each frame still runs its own lifecycle updates.
    pub(super) fn show_task_ending(
        &mut self,
        task: &str,
        status: ToolStatus,
        run: &str,
        tool: &str,
        source: TaskNotificationSource,
        fresh: bool,
    ) -> bool {
        let matches = |ending: &DeliveredTaskEnding| {
            ending.task == task && ending.status == status && ending.same_run(run, tool)
        };
        let pause = status == ToolStatus::Waiting;
        if pause {
            // A run can pause more than once. Pair the two sources for each
            // pause so the next one can arrive from either source.
            if let Some(index) = self
                .delivered_task_endings
                .iter()
                .position(|ending| matches(ending) && ending.source != source)
            {
                self.delivered_task_endings.remove(index);
                return false;
            }
        } else if let Some(index) = self.delivered_task_endings.iter().rposition(matches) {
            let first = &self.delivered_task_endings[index];
            if first.source == source {
                return true;
            }
            let run = if run.is_empty() { &first.run } else { run }.to_owned();
            let tool = if tool.is_empty() { &first.tool } else { tool }.to_owned();
            // Once both copies of the final report have arrived, retire
            // older unmatched pauses for its run. Leave newer receipts in
            // place in case the task has already resumed.
            let mut before_final = index;
            self.delivered_task_endings.retain(|ending| {
                let earlier = before_final > 0;
                before_final = before_final.saturating_sub(1);
                !(earlier
                    && ending.task == task
                    && ending.status == ToolStatus::Waiting
                    && ending.same_run(&run, &tool))
            });
            return false;
        }
        if fresh {
            let current = !self.notice_predates_restart(tool, task);
            self.delivered_task_endings.push_back(DeliveredTaskEnding {
                task: task.into(),
                status,
                run: run.into(),
                tool: tool.into(),
                source,
                current,
            });
            if self.delivered_task_endings.len() > MAX_TOOLS {
                // Keep the order for final-pair cleanup, but let a pause
                // evict only another pause and a final only another final.
                let mut same_kind = self
                    .delivered_task_endings
                    .iter()
                    .enumerate()
                    .filter(|(_, ending)| (ending.status == ToolStatus::Waiting) == pause);
                if let Some((oldest, _)) = same_kind.next()
                    && same_kind.count() >= MAX_TOOLS
                {
                    self.delivered_task_endings.remove(oldest);
                }
            }
        }
        true
    }

    /// Records a hand-back's sender, and reduces the notification of an agent
    /// that already handed its report back to a notice, so the report is
    /// shown once. A hand-back is the one report without a summary; a
    /// notification's always has one.
    pub(super) fn deduplicate(&mut self, delivery: &mut ItemContent) {
        if let ItemContent::Delivery {
            kind,
            from,
            sender,
            summary,
            body,
        } = delivery
            && *kind == DeliveryKind::Report
            && !sender.is_empty()
        {
            if summary.is_empty() {
                if !self.handed_back.contains(sender) {
                    self.handed_back.push_back(sender.clone());
                }
                if self.handed_back.len() > MAX_TOOLS {
                    self.handed_back.pop_front();
                }
            } else if from.is_empty()
                && let Some(index) = self.handed_back.iter().position(|known| known == sender)
            {
                // The harness may notify of an agent again, once it is sent
                // more work; the report that work ends in is a new one.
                self.handed_back.remove(index);
                *kind = DeliveryKind::Notice;
                body.clear();
            }
        }
    }

    /// Keep a replay of a retracted carrier hidden. The oldest are forgotten
    /// first; one replayed that late reappears instead of ending the session.
    pub(super) fn remember_retracted(&mut self, carrier: &str) {
        if self.retracted.insert(carrier.into()) {
            self.retracted_order.push_back(carrier.into());
        }
        while self.retracted_order.len() > 2048 {
            if let Some(old) = self.retracted_order.pop_front() {
                self.retracted.remove(&old);
            }
        }
    }

    /// Remember the queue entry UUID of a promoted peer `queued_command`
    /// attachment mapped to its attachment carrier UUID so a matching `user`
    /// carrier cannot emit a second delivery and retractions resolve cleanly.
    pub(super) fn remember_delivered_peer_source(&mut self, source: &str, carrier: &str) {
        if self
            .delivered_peer_sources
            .insert(source.into(), carrier.into())
            .is_none()
        {
            self.delivered_peer_source_order.push_back(source.into());
        }
        while self.delivered_peer_source_order.len() > 2048 {
            if let Some(old) = self.delivered_peer_source_order.pop_front() {
                self.delivered_peer_sources.remove(&old);
            }
        }
    }
}
