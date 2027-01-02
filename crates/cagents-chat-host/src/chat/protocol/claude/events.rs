use super::*;

impl Claude {
    /// How many background tasks are live: Claude Code's level once it has
    /// reported one, which is exact. Until then, at least one while any
    /// background command, agent or other task this conversation saw start
    /// has not been seen to end, so a release that never reports the level
    /// still counts what it started. A task whose end went unseen keeps
    /// counting until a level says otherwise: an overcount only keeps a chat
    /// running.
    /// Forgets `task` for [`Self::background_tasks`] once it ended as
    /// `status`. A task waiting on its own background work is still alive,
    /// so it keeps counting.
    pub(super) fn task_ended(&mut self, task: &str, status: ToolStatus) {
        if status != ToolStatus::Waiting {
            self.started_tasks.retain(|known| known != task);
            self.moved_commands.retain(|known| known != task);
        }
    }

    pub(super) fn background_tasks(&self) -> usize {
        if let Some(live) = &self.background_level {
            return live.len();
        }
        let tasks = self
            .started_tasks
            .iter()
            .chain(&self.tasks)
            .filter(|task| !self.in_foreground(task))
            .collect::<HashSet<_>>();
        self.launches.len() + tasks.len()
    }

    /// Claude Code discarded the conversation and starts a new one in the
    /// same process. Every field is named below, so one added later has to
    /// say whether it belongs to the conversation; what the old one still
    /// owes is settled before it goes.
    pub(super) fn reset_conversation(&mut self, step: &mut Step) {
        // The current Stop cannot follow the reset into the next
        // conversation. Older turns with deferred results can still
        // receive their own acknowledgements.
        let generation = self.attention_generation;
        self.clear_between_turn_interrupts();
        self.stop_requests
            .retain(|stop| stop.generation != generation);
        // A local /clear can change the conversation before its own
        // result arrives. Keep that command's exact result authority.
        let prompt = self.turn_prompt.take();
        self.advance_attention_generation();
        self.turn_prompt = prompt;
        self.activity.end_turn();
        self.refresh_mode_asked();
        self.activity.set_compacting(false);
        if let Some(titles) = &mut self.titles {
            titles.reset();
        }
        self.naming.reset();
        // Where the conversation compacts is the session's setting, not the
        // cleared conversation's.
        self.usage = Usage {
            compact_limit: self.usage.compact_limit,
            ..Usage::default()
        };
        self.mark_context_usage_stale();

        // Reconcile process-scoped background work before clearing conversation
        // state: dead, superseded, and foreground entries leave with the cleared
        // conversation, while surviving live background agents continue as
        // visible background work in the new conversation (#7832).
        let ended_or_superseded: HashSet<String> = self
            .ended_agents
            .iter()
            .map(|(id, _)| id.clone())
            .chain(self.superseded_agents.iter().cloned())
            .collect();
        let live_background: HashSet<String> = self
            .background_agents
            .iter()
            .filter(|id| {
                !ended_or_superseded.contains(id.as_str())
                    && !self.agent_row_status(id).is_some_and(|status| {
                        matches!(
                            status,
                            ToolStatus::Failed
                                | ToolStatus::Denied
                                | ToolStatus::Stopped
                                | ToolStatus::Ended
                        )
                    })
            })
            .cloned()
            .collect();
        self.background_agents = live_background;
        self.waiting_agents
            .retain(|id| self.background_agents.contains(id));
        self.stranded_agents
            .retain(|id, _| self.background_agents.contains(id));
        let foreground: HashSet<String> = self
            .foreground_tasks
            .iter()
            .map(|command| command.task.clone())
            .collect();
        let dead_task = |task: &String| -> bool {
            if foreground.contains(task) {
                return true;
            }
            let has_live_owner =
                self.agent_calls
                    .iter()
                    .any(|(agent, tool)| agent == task && self.background_agents.contains(tool))
                    || self.agent_task_calls.iter().any(|(tool, bound)| {
                        bound == task && self.background_agents.contains(tool)
                    });
            let has_any_owner = self.agent_calls.iter().any(|(agent, _)| agent == task)
                || self.agent_task_calls.iter().any(|(_, bound)| bound == task);
            has_any_owner && !has_live_owner
        };
        self.started_tasks.retain(|task| !dead_task(task));
        self.tasks.retain(|task| !dead_task(task));
        self.command_tasks.retain(|task| !foreground.contains(task));

        let mut surviving: Vec<String> = self.background_agents.iter().cloned().collect();
        surviving.sort_by(|a, b| {
            self.agent_profiles
                .position(a)
                .unwrap_or(usize::MAX)
                .cmp(&self.agent_profiles.position(b).unwrap_or(usize::MAX))
                .then_with(|| a.cmp(b))
        });

        let live_task = |task: &str| -> bool {
            self.background_level
                .as_ref()
                .is_some_and(|live| live.iter().any(|known| known == task))
                || self.started_tasks.iter().any(|known| known == task)
                || self.tasks.iter().any(|known| known == task)
                || self
                    .agent_calls
                    .iter()
                    .any(|(agent, tool)| agent == task && self.background_agents.contains(tool))
                || self
                    .agent_task_calls
                    .iter()
                    .any(|(tool, bound)| bound == task && self.background_agents.contains(tool))
        };
        let kept_reports: Vec<(String, ReportTask, String)> = self
            .report_tasks
            .iter()
            .filter(|(task, _, _)| live_task(task))
            .filter_map(|(task, kind, body)| {
                self.tool_bodies
                    .load(body)
                    .map(|name| (task.clone(), *kind, name))
            })
            .collect();

        // Retain in-flight child message/carrier correlation and tool state for
        // surviving background agents so mid-message carriers, in-flight child
        // Read/Edit/Bash/Skill calls, and forwarded child background commands
        // keep working seamlessly across `/clear`. When no background agent
        // survives, all of these become empty (preserving zero resident bytes).
        let surviving_set = &self.background_agents;
        let is_surviving_scope = |key: &ScopedId| -> bool {
            key.parent
                .as_deref()
                .is_some_and(|parent| surviving_set.contains(parent))
        };
        let kept_child_tools: Vec<(ScopedId, ToolKind, Option<ToolStatus>, Option<Item>)> = self
            .tool_order
            .iter()
            .filter(|key| is_surviving_scope(key))
            .filter_map(|key| {
                self.tools.get(key).map(|tool| {
                    (
                        key.clone(),
                        tool.kind,
                        tool.status,
                        tool.load(&self.tool_bodies),
                    )
                })
            })
            .collect();
        let kept_evicted_launches: Vec<(ScopedId, ToolKind, Option<ToolStatus>, Option<Item>)> =
            self.evicted_launches
                .iter()
                .filter(|(key, _)| is_surviving_scope(key))
                .map(|(key, tool)| {
                    (
                        key.clone(),
                        tool.kind,
                        tool.status,
                        tool.load(&self.tool_bodies),
                    )
                })
                .collect();
        let kept_child_tool_ids: HashSet<String> = kept_child_tools
            .iter()
            .map(|(key, ..)| key.id.clone())
            .chain(kept_evicted_launches.iter().map(|(key, ..)| key.id.clone()))
            .chain(
                self.launches
                    .iter()
                    .filter(|key| is_surviving_scope(key))
                    .map(|key| key.id.clone()),
            )
            .collect();
        self.message_offsets
            .retain(|key, _| is_surviving_scope(key));
        self.message_order.retain(is_surviving_scope);
        self.carrier_parent
            .retain(|_, parent| surviving_set.contains(parent));
        self.carrier_order
            .retain(|carrier| self.carrier_parent.contains_key(carrier));
        self.carrier_offsets
            .retain(|carrier, _| self.carrier_parent.contains_key(carrier));
        self.carrier_items
            .retain(|carrier, _| self.carrier_parent.contains_key(carrier));
        self.edit_tools.retain(|key, _| is_surviving_scope(key));
        self.tool_inputs.retain(|key, _| is_surviving_scope(key));
        self.tool_input_order.retain(is_surviving_scope);
        self.skill_loads.retain(|(key, _)| is_surviving_scope(key));
        self.loaded_skills.retain(is_surviving_scope);
        self.launches.retain(is_surviving_scope);
        self.command_task_calls
            .retain(|(_, tool)| kept_child_tool_ids.contains(tool));

        self.represented_agents.clear();
        for id in &surviving {
            let status = if self.waiting_agents.contains(id) {
                ToolStatus::Waiting
            } else {
                ToolStatus::Running
            };
            self.represented_agents.set(id, status);
        }
        self.labelled_agents.retain(|id| {
            self.background_agents.contains(id)
                && self
                    .agent_profiles
                    .get(id)
                    .is_some_and(|profile| !profile.label.kind.is_empty())
        });
        let surviving_set = &self.background_agents;
        self.streams
            .retain_parents(|parent| !parent.is_empty() && surviving_set.contains(parent));

        reset!(
            self,
            keep: [
                // The process, its launch and the session's settings outlive
                // the conversation.
                prepared_identity,
                settings,
                limits,
                added_rules,
                restore_settings,
                reported_permission_mode,
                resumed,
                shell_place,
                cwd,
                ready,
                async_input,
                side_questions,
                spares_background,
                moves_commands,
                send_now_advertised,
                saved_root,
                saved_source,
                transcripts,
                bypass_refused_as_root,
                launch_mode,
                saved_outputs,
                plans,
                mode_before_plan,
                history_only,
                forced_history,
                models,
                resolved,
                resolved_labels,
                selected,
                running,
                running_reasoning,
                reasoning,
                fast_mode,
                commands,
                authored,
                skills,
                aliases,
                context_model,
                context_result_window,
                unknown_frames,
                // Claude Code reconciles its schedule with its own reports, not
                // with the transcript.
                schedule,
                restore_durable_schedule,
                own_schedule_allowed,
                owned_schedule,
                // Background work belongs to the process: Claude Code keeps
                // background tasks running across `/clear`, and their later
                // frames, notices, and late launch receipts still name these.
                background_level,
                level_activity,
                level_tasks,
                level_tasks_due,
                published_tasks,
                published_commands,
                task_parents,
                stranded_agents,
                started_tasks,
                tasks,
                command_tasks,
                subagent_tasks,
                published_background_tasks,
                background_agents,
                waiting_agents,
                agent_calls,
                agent_task_calls,
                ended_agents,
                superseded_agents,
                labelled_agents,
                agent_profiles,
                represented_agents,
                streams,
                carrier_offsets,
                message_offsets,
                message_order,
                carrier_items,
                carrier_parent,
                carrier_order,
                edit_tools,
                tool_inputs,
                tool_input_order,
                skill_loads,
                loaded_skills,
                launches,
                command_task_calls,
                nested_calls,
                nested_messages,
                nested_tasks,
                // The command that cleared the conversation still has its own
                // turn, result and run to settle, and controls still in flight
                // are answered. State kept by generation can no longer match.
                execution,
                turn_start,
                turn_prompt,
                turn_prompt_received,
                idle_result,
                ended_interrupted,
                stop_marked,
                reported,
                retired_prompts,
                controls,
                permissions_asked,
                permissions_wanted,
                unconfirmed_permissions,
                attention_generation,
                stop_requests,
                deferred_attention,
                suggestion_turn,
                // Owed to the courier, which takes it after this frame.
                courier,
                between_turn_stop_generation,
                interruption,
                // Settled above, or below once everything else is gone.
                activity,
                login,
                titles,
                naming,
                usage,
                context_usage_stale,
                submissions,
                shown_missing,
                queued,
                attached_files,
                awaiting_courier,
                compaction,
                // The reader's still, and listed again below.
                held,
                held_state,
                next_held_turn,
                // The person's choice for the session, which goes on.
                bypass_awaited,
                // Granted to the process, which goes on too.
                allowed_for_session,
                folder_added,
                background_reported,
            ],
            // The rest is the discarded conversation's.
            forget: [
                stop_causes,
                session_id,
                history,
                history_rest,
                history_missing,
                begins_anew,
                restart_notice,
                pending,
                branch,
                retired,
                permissions,
                send_now,
                send_now_request,
                send_now_ask_again,
                hand_over,
                held_stop_notice,
                stop_drawn,
                refused_calls,
                root_message_starts,
                root_results,
                turn_carriers,
                stream_events,
                retracted,
                retracted_order,
                delivered_peer_sources,
                delivered_peer_source_order,
                tools,
                tool_bodies,
                visible_task_rows,
                plan_calls,
                plan_tasks,
                dismissed_denials,
                blocked_calls,
                history_blocked_calls,
                proposals,
                tool_order,
                agent_order,
                report_tasks,
                foreground_tasks,
                moved_commands,
                task_outcomes,
                history_outcomes,
                evicted_launches,
                failure_receipts,
                delivered_task_endings,
                handed_back,
                addressed_agents,
                refused_agents,
                restarted_agents,
                unreported_agents,
                unconfirmed_agents,
                recent_failed_agents,
                accepted_user_prompts,
                cache_read_tokens,
                cache_write_tokens,
                compaction_summary_due,
                compaction_failed,
                trying_again,
                compacted,
                turn_unsupported_content,
                turn_visible_content,
                queued_turn_reserved,
                staged_queue,
                turn_prompt_queued,
                turn_is_user_prompt,
                turn_sign_in_failed,
                capabilities_dirty,
                autonomous_turn,
                turn_error_items,
                context_usage_retry_at,
                context_usage_retries,
            ],
        );
        self.login.forget_refusal();

        // Re-save live report task metadata and surviving child tools into the
        // fresh `tool_bodies` cache so surviving background agents keep their
        // Report kind/name and in-flight child tool calls while empty resets
        // leave `tool_bodies.resident_bytes == 0`.
        for (task, kind, name) in kept_reports {
            let body = self.tool_bodies.save(&name, name.len(), None);
            self.report_tasks.push_back((task, kind, body));
            if self.report_tasks.len() > MAX_TOOLS {
                let (_, _, old) = self.report_tasks.pop_front().unwrap();
                self.tool_bodies.remove(old);
            }
        }
        for (key, kind, status, item) in kept_child_tools {
            let tool = match item {
                Some(item) => Tool::save(&mut self.tool_bodies, &item, None),
                None => Tool {
                    kind,
                    status,
                    body: Body::Unavailable,
                },
            };
            self.tools.insert(key.clone(), tool);
            self.tool_order.push_back(key);
        }
        for (key, kind, status, item) in kept_evicted_launches {
            let tool = match item {
                Some(item) => Tool::save(&mut self.tool_bodies, &item, None),
                None => Tool {
                    kind,
                    status,
                    body: Body::Unavailable,
                },
            };
            self.evicted_launches.insert(key, tool);
        }

        let mut stopped = Vec::new();
        for (id, submission) in std::mem::take(&mut self.submissions) {
            if submission.courier {
                self.drop_courier_steer(submission.admitted, submission.released, "cleared", step);
            } else if submission.hold.is_some() && !submission.missing {
                let place = self.queued.iter().position(|queued| queued.id == id);
                stopped.push((place.unwrap_or(usize::MAX), submission));
            } else if submission.deferred.is_some() || submission.missing {
                // Claude Code's queue outlives the conversation, and what
                // the person wrote behind `/clear` starts the next one.
                self.submissions.insert(id, submission);
            }
        }
        self.queued
            .retain(|message| self.submissions.contains_key(&message.id));
        // A message still to run reads the files it was given by path.
        if self
            .queued
            .iter()
            .all(|message| message.attachments.is_empty())
            && self
                .held
                .iter()
                .all(|held| held.input.preview.attachments.is_empty())
        {
            self.attached_files.clear();
        }
        stopped.sort_by_key(|(place, _)| *place);
        for (_, submission) in stopped {
            let hold = submission.hold.unwrap_or(Hold::ForReader);
            self.keep_held(submission.input, submission.deferred_bytes, hold, true);
        }
        // Nothing the courier sent is held any longer, whatever was.
        self.settle_awaiting_courier(step);
        // Whoever asked for a compaction hears that it went unconfirmed: no
        // later result can confirm it for a conversation that is gone.
        if self.compaction.take_requested().is_some() {
            step.compaction = Some(crate::agent_execution::CompactionOutcome::Unconfirmed(
                "Claude reset the conversation before confirming compaction".into(),
            ));
        }
        step.events.push(Event::Reset {
            reason: "Claude reset the conversation".into(),
        });
        self.show_missing_messages(step);
        if !self.held.is_empty() || !self.queued.is_empty() {
            self.publish_held(step);
        }
        step.events.push(Event::OpeningHistoryComplete);
        // Re-emit surviving live background agents so the cleared conversation
        // shows ongoing background work consistently (matching Claude Code's
        // surviving task set, sidebar activity, stop controls, and background
        // task count).
        for id in surviving {
            let status = if self.waiting_agents.contains(&id) {
                ToolStatus::Waiting
            } else {
                ToolStatus::Running
            };
            let profile = self.agent_profiles.get(&id).cloned().unwrap_or_default();
            step.events.push(Event::Subagent {
                id,
                kind: profile.label.kind,
                description: profile.label.description,
                status: Some(status),
                background: Some(true),
                model: profile.model,
                waiting: Some(false),
                detail: (status == ToolStatus::Waiting).then(|| WAITING_ON_BACKGROUND.to_owned()),
            });
        }
    }

    pub(super) fn receive_frame(&mut self, mut frame: Value) -> Result<Step, String> {
        let mut step = Step::default();
        let kind = string(&frame, "type");
        let parent = frame["parent_tool_use_id"]
            .as_str()
            .filter(|parent| !parent.is_empty());
        if parent.is_some() || kind == "system" {
            self.observe_nested(&frame);
        }
        if parent.is_some_and(|parent| {
            self.nested_call(parent)
                || (self.nested_messages.contains(parent)
                    && !self.tools.contains_key(&ScopedId::new(None, parent))
                    && !self.represented_agents.contains(parent))
        }) {
            // Forwarded grandchildren have no independent transcript in the
            // lead conversation. Their launch/result tool row is retained in
            // the direct worker's transcript; their own stream and outcome
            // must neither create a peer nor settle that direct worker.
            return Ok(step);
        }
        // Reject only exact previously accepted receipts, before metadata or
        // lifecycle bookkeeping. An old child failure cannot re-block fresh
        // activity; parent result and unrelated SDK frames are untouched.
        let child = frame["parent_tool_use_id"]
            .as_str()
            .is_some_and(|id| !id.is_empty());
        let guarded = match kind {
            "result" => child,
            "stream_event" => child && string(&frame["event"], "type") == "error",
            "system" => string(&frame, "subtype") == "task_notification",
            _ => false,
        };
        let receipt = if guarded {
            scoped_failure_receipt(&frame)?
        } else {
            None
        };
        if receipt
            .as_ref()
            .is_some_and(|key| self.failure_receipts.contains(key))
        {
            return Ok(step);
        }
        // Optional predictions cannot announce or replace the conversation.
        let session = (kind != "prompt_suggestion")
            .then(|| frame["session_id"].as_str().filter(|id| !id.is_empty()))
            .flatten();
        if let Some(id) = session {
            validate_id(id)?;
            if self
                .session_id
                .as_deref()
                .is_some_and(|expected| expected != id)
            {
                return Err("Claude emitted a different session ID; refusing to join a different conversation".into());
            }
        }
        // A command can resume emitting after it went idle. Its explicitly
        // tagged activity cannot reopen the turn or take over a newer one.
        let reports_activity = match kind {
            "assistant" | "stream_event" | "command_lifecycle" | "tool_progress" | "result" => true,
            "system" => matches!(
                string(&frame, "subtype"),
                "session_state_changed" | "status" | "compact_boundary"
            ),
            _ => false,
        };
        // Idle after a turn that made way opens nothing: it says that nothing
        // has followed.
        let idle_in_hand_over =
            self.hand_over.is_some() && kind == "system" && string(&frame, "state") == "idle";
        if !child
            && reports_activity
            && !idle_in_hand_over
            && frame["command_uuid"]
                .as_str()
                .is_some_and(|id| self.retired_prompts.iter().any(|retired| retired == id))
        {
            return Ok(step);
        }
        if kind == "result"
            && !child
            && (!self.matches_turn_command(&frame) || !self.new_root_result(frame["uuid"].as_str()))
        {
            return Ok(step);
        }
        if kind == "result"
            && !child
            && self.hand_over.is_some()
            && !self.turn_start.is_started()
            && frame["command_uuid"].as_str().is_none_or(str::is_empty)
            && cut_short(&frame)
        {
            // The turn that made way has been settled as one Claude Code left
            // without a result, which this is, late. The messages it made way
            // for have yet to start.
            return Ok(step);
        }
        if frame["parent_tool_use_id"].is_null() {
            self.fast_mode_metadata(&frame, &mut step);
        }
        if let Some(run) = self.execution.run_id()
            && matches!(kind, "assistant" | "stream_event" | "result")
            && !child
            && self.matches_turn_command(&frame)
        {
            run_execution::publish_scope(run, &mut step.events);
        }
        if !child && matches!(kind, "assistant" | "stream_event" | "result") {
            self.answered(&mut step);
        }
        if let Some(id) = session {
            if self.session_id.is_none() {
                self.session_id = Some(id.into());
            }
            // SessionStart hooks and other system frames name the session
            // before the CLI answers initialize. Only frames after it announce
            // the session: a resume is confirmed by that answer, and a fresh
            // conversation, as without hooks, by its first turn.
            if self.ready {
                step.events.push(Event::Session {
                    id: id.into(),
                    title: None,
                });
            }
        }
        match required(&frame, "type")? {
            "control_request" => return self.permission(frame),
            "control_cancel_request" => {
                self.retire(required(&frame, "request_id")?.into(), &mut step);
            }
            "conversation_reset" => self.reset_conversation(&mut step),
            "control_response" => {
                let response = &frame["response"];
                let id = required(response, "request_id")?;
                let request = self.controls.remove(id);
                if request
                    .as_ref()
                    .is_some_and(|request| string(request, "subtype") == "set_permission_mode")
                {
                    self.sync_mode_asked();
                }
                if let Some(index) = self
                    .stop_requests
                    .iter()
                    .position(|stop| stop.request_id == id)
                    && let Some(stop) = self.stop_requests.remove(index)
                {
                    let generation = stop.generation;
                    // A gap Stop can settle its peer after the next turn
                    // starts, but that turn owns its own outcome and marker.
                    let pending = request.is_some()
                        && !(stop.in_courier_gap
                            && (generation != self.attention_generation
                                || self.turn_start.is_started()));
                    let owns_notice = (pending || !stop.in_courier_gap)
                        && self.held_stop_notice.as_ref().is_some_and(|notice| {
                            notice.generation == generation
                                && (stop.held_message.as_ref() == Some(&notice.peer)
                                    || pending
                                        && self
                                            .submissions
                                            .get(&notice.peer)
                                            .is_none_or(|submission| submission.released))
                        });
                    match string(response, "subtype") {
                        "success" => {
                            // What the stopped turn took in shows ahead of
                            // the notice that it stopped, whichever of the
                            // answer and the turn's end came first.
                            let shown = step.events.len();
                            let still_queued = &response["response"]["still_queued"];
                            if let Some(id) = stop.held_message.as_deref() {
                                self.release_courier_steer(id, still_queued, &mut step);
                            }
                            if owns_notice && (pending || still_queued.is_array()) {
                                let moved = step.events.len() > shown;
                                self.publish_held_stop_notice(&mut step, moved);
                            }
                            if pending && stop.in_courier_gap {
                                // This Stop answered for the held peer; the
                                // next parent start retains its own authority.
                                self.clear_between_turn_interrupts();
                            } else if pending {
                                self.controls.retain(|_, other| {
                                    interrupt_generation(other) != Some(generation)
                                });
                                self.interrupt_accepted(generation, &mut step);
                            }
                            self.settle_awaiting_courier(&mut step);
                            return Ok(step);
                        }
                        _ if !pending => return Ok(step),
                        "error" => {
                            // Either attempt can establish that Stop took. A
                            // refused retry cannot overrule an outstanding one.
                            if self
                                .controls
                                .values()
                                .any(|other| interrupt_generation(other) == Some(generation))
                            {
                                return Ok(step);
                            }
                            // Every Stop was refused, which says nothing of the
                            // message: the stop Claude Code recorded is drawn
                            // where it is.
                            if owns_notice {
                                self.publish_held_stop_notice(&mut step, false);
                            }
                            if let Some(ended) = self.deferred_attention.remove(&generation) {
                                self.finish_deferred(generation, ended, false, &mut step);
                                if step.suppress_current_notification {
                                    return Ok(step);
                                }
                            } else if generation == self.attention_generation {
                                // The turn goes on, as Claude Code last said,
                                // which a note of a compaction that failed
                                // before the Stop no longer is.
                                let stopping = self.stopping();
                                // A refusal leaves any earlier idle available
                                // for a later Stop that succeeds.
                                self.interruption = None;
                                if stopping {
                                    self.compaction_failed = false;
                                    step.events.push(self.turn_status());
                                }
                            }
                        }
                        _ => return Err("Unsupported Claude control response subtype".into()),
                    }
                }
                let Some(request) = request else {
                    return Ok(step);
                };
                if request["_cagents_task"] == true {
                    // Whoever asked to stop the command hears how it went;
                    // the conversation did nothing wrong. The next level
                    // says what still runs.
                    let result = if string(response, "subtype") == "success" {
                        Ok(())
                    } else {
                        Err(match response["error"].as_str().map(str::trim) {
                            Some(reason) if !reason.is_empty() => reason.to_owned(),
                            _ => "Claude Code gave no reason".into(),
                        })
                    };
                    step.prompt_acknowledgement = Some(PromptAcknowledgement::Settled {
                        request: id.into(),
                        result,
                    });
                    return Ok(step);
                }
                let restoring_settings = request["_cagents_restore_setting"] == true;
                let send_now = self
                    .send_now_request
                    .as_ref()
                    .is_some_and(|request| request.id == id);
                if string(&request, "subtype") == "cancel_async_message"
                    && (string(response, "subtype") == "error"
                        || response["response"]["cancelled"] == false)
                    && let Some(id) = request["message_uuid"].as_str()
                {
                    self.lost_in_hand_over(id);
                    if request["_cagents_hold"] == true {
                        // A Stop asked, not the reader: the message was no
                        // longer waiting.
                        if let Some(submission) = self.submissions.get_mut(id) {
                            submission.hold = None;
                        }
                        return Ok(step);
                    }
                    // Claude kept the message. That answers the reader's
                    // take-back or removal, which says so where it was
                    // asked; the conversation itself did nothing wrong.
                    step.events.push(Event::QueueRemoval(chat::QueueRemoval {
                        id: id.into(),
                        removed: false,
                    }));
                    return Ok(step);
                }
                if request.get(login::CHECKS).is_some() {
                    self.login_checked(&request, response, &mut step);
                    return Ok(step);
                }
                if string(response, "subtype") == "error" {
                    if let Some(chosen) = request[restart::CHOSEN].as_bool()
                        && restart::needs_launch(response)
                    {
                        // One the person has since chosen otherwise over is
                        // answered by that.
                        if chosen {
                            self.await_bypass(&mut step)?;
                        }
                        self.chosen_mode_answered(true, &mut step)?;
                        return Ok(step);
                    }
                    if restoring_settings && request["mode"] == BYPASS {
                        self.bypass_not_restored(string(response, "error"), &mut step);
                        self.restore_next_setting(&mut step)?;
                        return Ok(step);
                    }
                    if restoring_settings {
                        let control = string(&request, "subtype");
                        let setting = match control {
                            "set_model" => "model",
                            "set_permission_mode" => "permission mode",
                            _ => "runtime settings",
                        };
                        tracing::warn!(
                            control,
                            error = %string(response, "error"),
                            "Claude refused a saved setting during resume"
                        );
                        step.events.push(Event::Item(notice_item(
                            format!("restore-setting:{id}"),
                            &format!("Claude could not restore the previous {setting}"),
                            "The conversation continues with the launch defaults for the settings Claude could not restore.".into(),
                        )));
                        self.restore_next_setting(&mut step)?;
                        return Ok(step);
                    }
                    if send_now {
                        self.send_now_request = None;
                        self.set_send_now(None, &mut step);
                    }
                    if string(&request, "subtype") == "initialize"
                        && request.get("promptSuggestions").is_some()
                    {
                        // Older CLIs may reject the optional SDK field. Retry
                        // the identical handshake once without suggestions.
                        let mut request = request.clone();
                        request.as_object_mut().unwrap().remove("promptSuggestions");
                        let retry = self.control(request)?;
                        step.writes.extend(retry.writes);
                        return Ok(step);
                    }
                    if string(&request, "subtype") == "get_context_usage"
                        && request["_cagents_automatic"] == true
                        && request.get("detail").is_some()
                    {
                        // Older CLIs may reject the optional `detail` field.
                        // Retry once without it while the reading is current.
                        if self.usage.context_budget() > 0 {
                            self.clear_context_usage_retry();
                        } else if !self.context_usage_stale {
                            if self.activity.is_busy() {
                                self.schedule_context_usage_retry();
                            } else {
                                tracing::debug!(
                                    error = %string(response, "error"),
                                    "Claude rejected automatic get_context_usage with detail; retrying without detail"
                                );
                                let mut request = request.clone();
                                request.as_object_mut().unwrap().remove("detail");
                                match self.control(request) {
                                    Ok(retry) => step.writes.extend(retry.writes),
                                    Err(error) => {
                                        tracing::debug!(
                                            %error,
                                            "could not queue fallback automatic get_context_usage"
                                        );
                                        self.schedule_context_usage_retry();
                                    }
                                }
                            }
                        }
                        return Ok(step);
                    }
                    // A context figure asked for unprompted is display data a
                    // CLI may not offer; its absence leaves the figure the
                    // turns report, which is nothing the reader has to act
                    // on. A refresh the reader asked for still says why not.
                    if let Some(side) = request["_cagents_side"].as_str() {
                        step.events.push(Event::SideAnswer(chat::SideAnswer::failed(
                            side,
                            side_failure(response),
                        )));
                    } else if permission_control(&request) {
                        self.permission_request_failed(
                            &request,
                            string(response, "error"),
                            &mut step,
                        );
                    } else if request["_cagents_automatic"] != true {
                        // During a turn it can be refused only for now.
                        if string(&request, "subtype") == "set_permission_mode"
                            && !self.activity.is_busy()
                            && !self
                                .controls
                                .values()
                                .any(|later| later["subtype"] == "set_permission_mode")
                        {
                            let mode = string(&request, "mode").into();
                            step.events.push(Event::PermissionModeRefused(mode));
                        }
                        let error = string(response, "error");
                        let message = match string(&request, "subtype") {
                            _ if request["send_now"] == true => format!("Claude send now: {error}"),
                            "set_permission_mode" => chat::failure::permission::mode_refused(error),
                            subtype => format!("Claude {subtype}: {error}"),
                        };
                        step.events.push(Event::Error {
                            message,
                            fatal: string(&request, "subtype") == "initialize",
                        });
                    } else if string(&request, "subtype") == "get_context_usage"
                        && !self.context_usage_stale
                    {
                        tracing::debug!(
                            error = %string(response, "error"),
                            retry = self.context_usage_retries,
                            "Claude automatic get_context_usage failed"
                        );
                        self.schedule_context_usage_retry();
                    }
                    if string(&request, "subtype") == "set_permission_mode" {
                        self.chosen_mode_answered(true, &mut step)?;
                    }
                } else if string(response, "subtype") != "success" {
                    return Err("Unsupported Claude control response subtype".into());
                } else {
                    match string(&request, "subtype") {
                        naming::REQUEST => {
                            self.title_answered(&request, &response["response"], &mut step);
                        }
                        "side_question" => {
                            let id = string(&request, "_cagents_side");
                            step.events
                                .push(Event::SideAnswer(side_answer(id, &response["response"])));
                        }
                        "initialize" => {
                            if std::mem::take(&mut self.restore_durable_schedule)
                                && let Some(session) = &self.session_id
                            {
                                self.schedule.restore_durable(&self.cwd, session);
                            }
                            let before = step.events.len();
                            self.restore_next_setting(&mut step)?;
                            let ready = step.events.split_off(before);
                            self.metadata(&response["response"], &mut step);
                            self.fast_mode_metadata(&response["response"], &mut step);
                            if let Some(mode) =
                                response["response"]["current_permission_mode"].as_str()
                            {
                                self.permission_mode(mode, false, &mut step);
                            }
                            // Whoever waits until the chat is ready goes by
                            // the mode and the models it shows then.
                            step.events.extend(ready);
                            self.status(self.activity.is_busy(), "Claude connected", &mut step);
                            self.mark_context_usage_stale();
                            for key in [
                                "pending_permission_requests",
                                "pending_user_dialog_requests",
                            ] {
                                if let Some(requests) = response[key].as_array() {
                                    for pending in requests {
                                        let replay = self.permission(pending.clone())?;
                                        step.writes.extend(replay.writes);
                                        step.events.extend(replay.events);
                                    }
                                }
                            }
                        }
                        "set_model" => {
                            self.selected = request["model"].as_str().map(str::to_owned);
                            self.settings.model.clone_from(&self.selected);
                            if !self.activity.is_busy() {
                                if let Some(model) = request["model"].as_str() {
                                    self.observe_context_model(model, &mut step);
                                }
                                self.running = self
                                    .selected
                                    .as_ref()
                                    .map(|id| self.resolved.get(id).unwrap_or(id).clone());
                            }
                            self.metadata(&Value::Null, &mut step);
                            if !restoring_settings {
                                let next = self.control(json!({"subtype":"apply_flag_settings", "settings":{"effortLevel":request["_cagents_reasoning"]}}))?;
                                step.writes.extend(next.writes);
                            }
                            self.mark_context_usage_stale();
                        }
                        "get_settings" => {
                            match super::super::claude_permissions::Snapshot::parse(
                                &response["response"],
                            ) {
                                Ok(snapshot) => {
                                    step.events.push(Event::PermissionSettings(
                                        self.shown_permissions(&snapshot.settings),
                                    ));
                                    for update in std::mem::take(&mut self.unconfirmed_permissions)
                                    {
                                        if snapshot.confirm(&update).is_ok() {
                                            self.keep_permission_change(&snapshot, &update);
                                        }
                                    }
                                    if let Some(update) = request.get("_cagents_permission_update")
                                    {
                                        let update = serde_json::from_value::<
                                            chat::PermissionSettingsUpdate,
                                        >(
                                            update.clone()
                                        )
                                        .map_err(|_| {
                                            "Malformed pending Claude permission settings update"
                                        })?;
                                        if let Err(message) = snapshot.confirm(&update) {
                                            step.events.push(Event::Error {
                                                message,
                                                fatal: false,
                                            });
                                            self.withdraw_unconfirmed(&mut step);
                                        } else {
                                            self.keep_permission_change(&snapshot, &update);
                                        }
                                    }
                                    let deferred =
                                        request.get("_cagents_deferred_update").map(|update| {
                                            serde_json::from_value::<chat::PermissionSettingsUpdate>(
                                                update.clone(),
                                            )
                                            .map_err(|_| {
                                                "Malformed deferred Claude permission settings update"
                                            })
                                        });
                                    let change = deferred.transpose()?.map(|update| {
                                        snapshot.update(&update).map(|settings| (settings, update))
                                    });
                                    self.permissions = Some(snapshot);
                                    self.permissions_asked = None;
                                    match change {
                                        Some(Ok((settings, update))) => {
                                            let next = self.ask_permissions(json!({"subtype":"apply_flag_settings", "settings":settings, "_cagents_permissions":true, "_cagents_permission_update":update}))?;
                                            step.writes.extend(next.writes);
                                        }
                                        Some(Err(error)) => {
                                            step.events.push(Event::Error {
                                                message: chat::failure::permission::change_failed(
                                                    error,
                                                ),
                                                fatal: false,
                                            });
                                            self.withdraw_unconfirmed(&mut step);
                                        }
                                        None => {}
                                    }
                                }
                                Err(error) => {
                                    // A malformed or older-CLI `get_settings` reply (for
                                    // example from a background settings-watcher refresh)
                                    // must not fatally tear down the live conversation.
                                    self.permission_request_failed(&request, &error, &mut step);
                                }
                            }
                        }
                        "apply_flag_settings"
                            if request["_cagents_permissions"].as_bool() == Some(true) =>
                        {
                            self.permissions = None;
                            let next = self.ask_permissions(json!({"subtype":"get_settings", "_cagents_permission_update":request["_cagents_permission_update"]}))?;
                            step.writes.extend(next.writes);
                        }
                        "apply_flag_settings" => {
                            let flags = request["settings"]
                                .as_object()
                                .ok_or("Malformed Claude flag settings request")?;
                            self.settings.flags.extend(flags.clone());
                            if let Some(enabled) = flags.get("fastMode").and_then(Value::as_bool) {
                                let mode = chat::FastMode {
                                    state: if enabled {
                                        chat::FastModeState::On
                                    } else {
                                        chat::FastModeState::Off
                                    },
                                    disabled_reason: None,
                                };
                                self.fast_mode = Some(mode.clone());
                                step.events.push(Event::FastMode(mode));
                                step.events.push(Event::Capabilities(self.capabilities()));
                                self.fast_mode_metadata(&response["response"], &mut step);
                            }
                            if let Some(effort) = flags.get("effortLevel") {
                                self.reasoning = effort.as_str().map(str::to_owned);
                                if !self.activity.is_busy() {
                                    self.running_reasoning = self.reasoning.clone();
                                }
                                self.metadata(&Value::Null, &mut step);
                            }
                        }
                        "set_permission_mode" => {
                            let mode = string(&request, "mode");
                            self.permission_mode(mode, true, &mut step);
                            if !restoring_settings {
                                let event =
                                    self.progress(format!("Claude permission mode: {mode}"));
                                step.events.push(event);
                                self.chosen_mode_answered(false, &mut step)?;
                            }
                        }
                        "interrupt" if request["send_now"] == true => {
                            // The turn's result or the messages starting say
                            // how it ended, and may have outrun this answer:
                            // only the request still in hand is updated.
                            if send_now {
                                match response["response"]["send_now"].as_str() {
                                    Some("delivering") => self
                                        .set_send_now(Some(chat::SendNow::Delivering), &mut step),
                                    Some("stopped") => {
                                        self.set_send_now(Some(chat::SendNow::Stopped), &mut step)
                                    }
                                    Some("nothing_waiting") => {
                                        self.set_send_now(Some(chat::SendNow::Declined), &mut step)
                                    }
                                    // A CLI that does not say what it did gives
                                    // nothing to show; the person may ask again.
                                    _ => {
                                        self.send_now_request = None;
                                        self.set_send_now(None, &mut step);
                                    }
                                }
                            }
                        }
                        "get_context_usage" => {
                            // A model change, reset or compaction after an
                            // automatic request makes its answer stale.
                            let automatic = request["_cagents_automatic"] == true;
                            if !automatic || !self.context_usage_stale {
                                self.context_report(&response["response"]);
                                if self.usage.context_budget() > 0 {
                                    self.clear_context_usage_retry();
                                } else if automatic {
                                    tracing::debug!(
                                        retry = self.context_usage_retries,
                                        "Claude automatic get_context_usage returned no positive maxTokens"
                                    );
                                    self.schedule_context_usage_retry();
                                }
                                step.events.push(Event::Usage(self.usage.clone()));
                            }
                        }
                        _ => {}
                    }
                    if restoring_settings {
                        self.restore_next_setting(&mut step)?;
                    }
                }
            }
            "assistant" | "user" => {
                // The replay acknowledgement can precede consumption. Its
                // stable IDs will upsert the deferred items after delivery.
                let awaiting_delivery = string(&frame, "type") == "user"
                    && frame["uuid"].as_str().is_some_and(|id| {
                        self.submissions
                            .get(id)
                            .is_some_and(|submission| submission.deferred.is_some())
                    });
                let supersedes_peer = frame["uuid"]
                    .as_str()
                    .and_then(|id| self.delivered_peer_sources.get(id))
                    .is_some_and(|attachment| {
                        frame["supersedes"].as_array().is_some_and(|ids| {
                            ids.iter()
                                .any(|id| id.as_str() == Some(attachment.as_str()))
                        })
                    });
                let duplicate_peer = string(&frame, "type") == "user"
                    && !supersedes_peer
                    && frame["uuid"]
                        .as_str()
                        .is_some_and(|id| self.delivered_peer_sources.contains_key(id))
                    && !delivery(&frame).is_empty();
                if !awaiting_delivery && !duplicate_peer {
                    if actual_user_prompt(&frame)
                        && frame["parent_tool_use_id"]
                            .as_str()
                            .is_none_or(str::is_empty)
                        && let Some(id) = frame["uuid"].as_str()
                    {
                        if self.is_turn_prompt(Some(id)) {
                            self.turn_prompt_received = true;
                            self.turn_prompt_queued = false;
                            self.confirm_staged_prompt(id);
                            self.autonomous_turn = false;
                        }
                        if !self.submissions.contains_key(id) {
                            self.accept_user_prompt(id, &mut step);
                        }
                    }
                    self.message(&frame, &mut step)?;
                    if string(&frame, "parent_tool_use_id").is_empty()
                        && frame["isReplay"] != true
                        && frame["isSidechain"] != true
                        && string(&frame, "teamName").is_empty()
                        && !model_only(&frame)
                        && !(frame["type"] == "user" && stop_record(&frame["message"]))
                        && let Some(id) = frame["uuid"].as_str()
                        && !self.retracted.contains(id)
                    {
                        self.turn_carriers.observe(id);
                    }
                }
            }
            "attachment" if has_queued_peer_delivery(&frame) => {
                let duplicate = queued_peer_source(&frame).is_some_and(|source| {
                    self.carrier_items.contains_key(source)
                        || self.retracted.contains(source)
                        || self.delivered_peer_sources.contains_key(source)
                });
                if !duplicate && promote_queued_peer_attachment(&mut frame) {
                    self.message(&frame, &mut step)?;
                    if string(&frame, "parent_tool_use_id").is_empty()
                        && frame["isReplay"] != true
                        && frame["isSidechain"] != true
                        && string(&frame, "teamName").is_empty()
                        && let Some(id) = frame["uuid"].as_str()
                        && !self.retracted.contains(id)
                    {
                        self.turn_carriers.observe(id);
                    }
                }
            }
            "stream_event" => {
                if !guarded
                    && let Some(id) = frame["uuid"].as_str()
                    && !self.stream_events.record(id)
                {
                    return Ok(step);
                }
                if !child && frame["isReplay"] != true && self.matches_turn_command(&frame) {
                    self.idle_result = None;
                }
                let event_start = step.events.len();
                self.stream(&frame, &mut step)?;
                if let Some(parent) = frame["parent_tool_use_id"]
                    .as_str()
                    .filter(|id| !id.is_empty())
                {
                    route_subagent_events(&mut step.events, event_start, parent);
                }
            }
            "result" => {
                let failed = reports_failure(&frame);
                // A delegated result still carries scoped permission evidence,
                // even though it must never settle the parent turn.
                for denial in frame["permission_denials"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .take(chat::PermissionDenial::LIMIT)
                {
                    self.permission_denied(
                        frame["parent_tool_use_id"].as_str(),
                        denial,
                        &mut step,
                    )?;
                }
                if let Some(parent) = frame["parent_tool_use_id"]
                    .as_str()
                    .filter(|id| !id.is_empty())
                {
                    let already_settled_pre_clear = !self.represented_agent(parent)
                        && (self.ended_agent(parent).is_some() || self.is_superseded(parent));
                    // A child result settles this exact delegated turn, not the
                    // parent's prompt, usage, interrupt or accepted execution.
                    let errors = content_text(&frame["errors"]);
                    let detail = if !errors.is_empty() {
                        errors
                    } else {
                        string(&frame, "result").to_owned()
                    };
                    let status = if self.ended_agent(parent) == Some(ToolStatus::Stopped) {
                        ToolStatus::Stopped
                    } else if failed {
                        ToolStatus::Failed
                    } else if self.waiting_agents.contains(parent) {
                        // Its turn ending is what put it in this state, and
                        // only a notice can say it has finished its work.
                        ToolStatus::Waiting
                    } else {
                        ToolStatus::Succeeded
                    };
                    if status != ToolStatus::Waiting {
                        self.background_agents.remove(parent);
                        if self.ended_agent(parent) != Some(ToolStatus::Stopped) {
                            self.ended_agents.retain(|(known, _)| known != parent);
                            self.ended_agents.push_back((parent.into(), status));
                            if self.ended_agents.len() > MAX_TOOLS {
                                self.ended_agents.pop_front();
                            }
                        }
                    }
                    if let Some(tool) = self.tools.get_mut(&ScopedId::new(None, parent))
                        && !matches!(tool.kind, ToolKind::Command(_) | ToolKind::Changes)
                    {
                        tool.status = Some(status);
                    }
                    self.set_represented_status(parent, status);
                    let settled = |task: &String| {
                        self.agent_task_calls
                            .iter()
                            .any(|(tool, known)| tool == parent && known == task)
                            || self
                                .agent_calls
                                .iter()
                                .any(|(known, tool)| tool == parent && known == task)
                    };
                    let settled = self
                        .tasks
                        .iter()
                        .chain(&self.started_tasks)
                        .filter(|task| settled(task))
                        .cloned()
                        .collect::<Vec<_>>();
                    for task in settled {
                        self.tasks.retain(|running| running != &task);
                        self.task_ended(&task, status);
                    }
                    self.end_stream(parent, &mut step);
                    if already_settled_pre_clear {
                        self.remember_failure_receipt(receipt);
                        return Ok(step);
                    }
                    if !self.agent_tool(parent) {
                        self.represented_agents.set(parent, status);
                    }
                    if failed && !detail.is_empty() {
                        step.events.push(Event::SubagentItem {
                            id: parent.into(),
                            item: child_failure_item(&frame, "result-error", detail.clone()),
                        });
                    }
                    step.events.push(Event::Subagent {
                        id: parent.into(),
                        kind: String::new(),
                        description: String::new(),
                        status: Some(status),
                        background: None,
                        model: None,
                        waiting: Some(false),
                        detail: Some(if status == ToolStatus::Waiting {
                            WAITING_ON_BACKGROUND.to_owned()
                        } else {
                            detail
                        }),
                    });
                    self.remember_failure_receipt(receipt);
                    return Ok(step);
                }
                if frame["parent_tool_use_id"].is_null() {
                    self.observe_title(&mut step);
                }
                // A successful reply must not look empty when its only content
                // could not be shown. The private content itself stays omitted.
                if std::mem::take(&mut self.turn_unsupported_content)
                    && !std::mem::take(&mut self.turn_visible_content)
                    && !failed
                {
                    step.events.push(Event::Item(unsupported_content_item(
                        frame["uuid"]
                            .as_str()
                            .map(str::to_owned)
                            .unwrap_or_else(|| uuid::Uuid::new_v4().to_string()),
                    )));
                }
                self.turn_visible_content = false;
                let untagged_result = frame["command_uuid"]
                    .as_str()
                    .filter(|id| !id.is_empty())
                    .is_none();
                let turn_prompt_queued = self.turn_prompt_queued;
                let autonomous_before_prompt = untagged_result
                    && self.turn_prompt.is_some()
                    && (turn_prompt_queued || (self.autonomous_turn && !self.turn_prompt_received));
                let turn_was_user_prompt = !autonomous_before_prompt && self.turn_is_user_prompt;
                let turn_sign_in_failed = self.turn_sign_in_failed;
                if !autonomous_before_prompt {
                    self.retire_turn_submission(&mut step);
                    // What Claude Code lost while this turn ran won't start
                    // now.
                    self.show_missing_messages(&mut step);
                }
                // The turn made way for messages the person asked to send now.
                // How it ended is that request's doing, not a failure or a
                // stop of theirs, and the turn it made way for carries on
                // the work, and so the run that asked for it: that turn's
                // own result settles both.
                let made_way = self.result_made_way(&frame);
                self.settle_stop_drawn(made_way, &mut step);
                // Until the messages it made way for start, the conversation
                // is still at work on them.
                let handing_over = made_way && !self.queued.is_empty();
                self.send_now_request = None;
                // The control request is over, but the queue is still on its
                // way. Its next turn can compact before starting any message.
                self.set_send_now(handing_over.then_some(chat::SendNow::Stopped), &mut step);
                if made_way {
                    // Its stop record has already been drawn where it was.
                    self.stop_marked = false;
                }
                let can_suggest = !made_way
                    && frame["parent_tool_use_id"].is_null()
                    && !failed
                    && frame["subtype"] == "success"
                    && self.interruption.is_none()
                    && !self.stop_marked
                    && self.turn_start.is_started();
                let had_turn = self.activity.is_busy();
                let interruption = self.interruption.take();
                let native_stop = std::mem::take(&mut self.stop_marked);
                // An acknowledgement can race natural completion. Older
                // providers leave the terminal reason out, so keep using the
                // acknowledgement when the result gives no explicit verdict.
                let stopped = !made_way
                    && (native_stop
                        || (interruption == Some(StopProgress::Accepted)
                            && frame["terminal_reason"] != "completed"));
                let result_id = frame["uuid"]
                    .as_str()
                    .filter(|id| !id.trim().is_empty())
                    .map(str::to_owned)
                    .unwrap_or_else(|| uuid::Uuid::new_v4().to_string());
                let carriers = std::mem::take(&mut self.turn_carriers);
                let stop = carriers.finish(
                    format!("{result_id}:stopped"),
                    frame["command_uuid"].as_str(),
                );
                let mut result_error = (failed && !stopped && !made_way).then(|| {
                    let errors = content_text(&frame["errors"]);
                    if !errors.is_empty() {
                        errors
                    } else if !string(&frame, "result").is_empty() {
                        string(&frame, "result").into()
                    } else {
                        format!("Claude result: {}", string(&frame, "subtype"))
                    }
                });
                result_error = self.login.closing(result_error);
                let blocking_failure = result_error.as_deref().and_then(blocking_turn_failure);
                match blocking_failure {
                    Some(chat::failure::FailureKind::Authentication) => {
                        self.hold_queue_for_sign_in(&mut step)?;
                    }
                    Some(
                        chat::failure::FailureKind::AccountLimit
                        | chat::failure::FailureKind::NoAllowance,
                    ) => {
                        self.hold_queue_for_usage_limit(&mut step)?;
                    }
                    Some(_) => {
                        self.hold_queue_for_reader(&mut step)?;
                    }
                    None => {}
                }
                if turn_sign_in_failed
                    && blocking_failure != Some(chat::failure::FailureKind::Authentication)
                {
                    self.hold_queue_for_sign_in(&mut step)?;
                }
                if !autonomous_before_prompt
                    && self.compaction.requested().is_some_and(|compaction| {
                        frame["command_uuid"]
                            .as_str()
                            .is_none_or(|id| id == compaction.prompt)
                    })
                    && let Some(compaction) = self.compaction.take_requested()
                {
                    use crate::agent_execution::CompactionOutcome::{
                        Completed, Failed, Unconfirmed,
                    };
                    step.compaction = Some(if stopped || made_way {
                        Failed("Claude compaction was interrupted".into())
                    } else if failed {
                        let errors = content_text(&frame["errors"]);
                        let detail = if !errors.is_empty() {
                            errors
                        } else {
                            frame["result"]
                                .as_str()
                                .filter(|text| !text.is_empty())
                                .unwrap_or("Claude compaction failed")
                                .into()
                        };
                        Failed(detail)
                    } else if compaction.boundary && frame["subtype"] == "success" {
                        Completed
                    } else {
                        Unconfirmed("Claude did not report a manual compaction boundary".into())
                    });
                }
                if stopped {
                    self.settle_stopped_turn(native_stop, &stop, &mut step);
                }
                if had_turn || frame["uuid"].as_str().is_some() {
                    TurnBoundary::Settled.publish(&mut step.events);
                }
                self.hand_over = handing_over.then(|| HandOver::new(format!("claude:{result_id}")));
                if !handing_over && (had_turn || frame["uuid"].as_str().is_some()) {
                    use crate::notifications::Kind;
                    let key = Some(format!("claude:{result_id}"));
                    let outcome = if stopped {
                        Kind::Cancelled
                    } else if failed && !made_way {
                        Kind::Failed
                    } else {
                        Kind::Succeeded
                    };
                    let execution = (!autonomous_before_prompt)
                        .then(|| self.execution.take().map(|active| active.run))
                        .flatten();
                    if let Some(run) = execution {
                        run_execution::publish_settled(run, &mut step.events);
                    }
                    // A late acknowledgement can only change the outcome
                    // of an abort-shaped error or a named abort.
                    let awaiting_stop = interruption == Some(StopProgress::Pending) && !stopped;
                    if awaiting_stop
                        && cut_short(&frame)
                        && (failed || frame["terminal_reason"].is_string())
                    {
                        self.deferred_attention.insert(
                            self.attention_generation,
                            DeferredAttention {
                                deadline: Instant::now() + STOP_REPLY_GRACE,
                                key,
                                outcome,
                                execution,
                                session: self.session_id.clone(),
                                stop,
                                abort_diagnostic: result_error.take(),
                            },
                        );
                    } else {
                        if awaiting_stop {
                            let generation = self.attention_generation;
                            self.controls.retain(|_, request| {
                                interrupt_generation(request) != Some(generation)
                            });
                        }
                        publish_turn_outcome(key, outcome, execution, &mut step);
                    }
                }
                let turn_error_items = std::mem::take(&mut self.turn_error_items);
                if native_stop {
                    for submission in self.submissions.values_mut() {
                        if submission.hold.is_some() {
                            submission.hold = Some(Hold::ForReader);
                        }
                    }
                    if !self.held.is_empty() {
                        self.held_state = BufferedState::ForReader;
                    }
                }
                if autonomous_before_prompt {
                    let preserved_prompt = self.turn_prompt.take();
                    let preserved_user_prompt = self.turn_is_user_prompt;
                    self.advance_attention_generation();
                    self.turn_prompt = preserved_prompt;
                    self.turn_prompt_received = turn_prompt_queued;
                    self.turn_prompt_queued = turn_prompt_queued;
                    self.turn_is_user_prompt = preserved_user_prompt;
                    self.activity.end_turn();
                    if let Some(id) = self.turn_prompt.clone() {
                        self.start_turn(&mut step);
                        self.turn_carriers.observe(&id);
                        self.turn_start.submit(id);
                    }
                    self.queued_turn_reserved = false;
                    self.suggestion_turn = None;
                    self.awaiting_courier = false;
                    self.activity.set_compacting(false);
                    self.show_held_stop_notice(&mut step);
                    self.status(true, WORKING, &mut step);
                } else {
                    self.advance_attention_generation();
                    self.activity.end_turn();
                    self.refresh_mode_asked();
                    // Background agents have their own status. They must not
                    // prevent new input once the main turn has ended. A message
                    // the courier steered in that the turn ended before taking
                    // starts the next: until then the conversation is not free
                    // for a run, a compaction or closing.
                    if blocking_failure.is_none()
                        && !turn_sign_in_failed
                        && !native_stop
                        && !stopped
                        && !made_way
                        && turn_was_user_prompt
                        && self.deferred_attention.is_empty()
                        && (self.held_state == BufferedState::ForSignIn
                            || self
                                .submissions
                                .values()
                                .any(|submission| submission.hold == Some(Hold::ForSignIn)))
                    {
                        self.release_sign_in_held(&mut step);
                    }
                    let courier_held = self.courier_held();
                    let reserve_next = !native_stop
                        && !handing_over
                        && !courier_held
                        && blocking_failure.is_none()
                        && !turn_sign_in_failed
                        && self.can_auto_advance_buffered();
                    self.queued_turn_reserved = reserve_next;
                    let busy =
                        !self.pending.is_empty() || handing_over || courier_held || reserve_next;
                    self.suggestion_turn = (can_suggest && !busy).then(|| {
                        (
                            self.attention_generation,
                            format!("claude:{}", self.attention_generation),
                        )
                    });
                    self.awaiting_courier = courier_held && !handing_over;
                    self.ended_interrupted = stopped;
                    // A compaction is over with its turn, even one that hands
                    // over to the queued messages.
                    self.activity.set_compacting(false);
                    // The turn is over: its stop shows now, whatever the answer
                    // to the Stop says later.
                    self.show_held_stop_notice(&mut step);
                    self.status(
                        busy,
                        if handing_over {
                            "Claude is starting the queued messages"
                        } else if reserve_next {
                            "Claude is starting the next queued message"
                        } else if courier_held && self.pending.is_empty() {
                            "Claude is starting a message from another session"
                        } else if busy {
                            "Claude turn ended; decisions remain"
                        } else if stopped {
                            chat::TURN_INTERRUPTED
                        } else {
                            "Claude turn complete"
                        },
                        &mut step,
                    );
                    if can_suggest {
                        self.ask_title(string(&frame, "result"), &mut step);
                    }
                }
                self.end_stream("", &mut step);
                // Result input totals span multiple API calls; they are not the
                // context occupancy of the last individual model call.
                if let Some(tokens) = frame["usage"]["input_tokens"].as_u64() {
                    self.usage.input_tokens = tokens;
                }
                if let Some(tokens) = frame["usage"]["output_tokens"].as_u64() {
                    self.usage.output_tokens = tokens;
                }
                if let Some(cost) = frame["total_cost_usd"]
                    .as_f64()
                    .filter(|v| v.is_finite() && *v >= 0.0)
                {
                    self.usage.cost_microusd = Some((cost * 1_000_000.0).round() as u64);
                }
                if let Some(models) = frame["modelUsage"].as_object() {
                    let model = self.context_model.as_deref().or(self.running.as_deref());
                    let data = match model {
                        Some(model) => models.get(model).or_else(|| {
                            // Model usage can be keyed by a provider-specific
                            // request ID. A unique canonical match still
                            // identifies the model the assistant reported.
                            let mut matches = models
                                .values()
                                .filter(|entry| entry["canonicalModel"].as_str() == Some(model));
                            let entry = matches.next()?;
                            matches.next().is_none().then_some(entry)
                        }),
                        // Local turns can repeat cumulative usage for a prior
                        // model, so a sole row only helps without a model ID.
                        None if models.len() == 1 => models.values().next(),
                        None => None,
                    };
                    if let Some(window) = data
                        .and_then(|data| data["contextWindow"].as_u64())
                        .filter(|window| *window > 0)
                    {
                        let previous = self.context_result_window.replace(window);
                        if previous != Some(window) || self.usage.context_limit == 0 {
                            self.usage.context_limit = window;
                        }
                        if previous.is_some_and(|previous| previous != window) {
                            self.usage.compact_limit = None;
                            self.mark_context_usage_stale();
                        } else if self.usage.context_budget() > 0 {
                            self.clear_context_usage_retry();
                        }
                    }
                }
                step.events.push(Event::Usage(self.usage.clone()));
                if let Some(message) = result_error {
                    let body = chat::failure::reported_text(&message);
                    let body = if body.trim().is_empty() {
                        message.as_str()
                    } else {
                        body
                    };
                    if !turn_error_items
                        .iter()
                        .any(|seen| seen.trim() == body.trim())
                    {
                        let mut item = text_item(
                            format!("claude-result-error:{result_id}:0"),
                            Role::System,
                            body.to_owned(),
                            false,
                        );
                        chat::failure::mark_provider_error(Provider::Claude, &mut item);
                        step.events.push(Event::Item(item));
                    }
                    step.events.push(Event::Error {
                        message,
                        fatal: false,
                    });
                }
            }
            "system" => self.system(&frame, &mut step)?,
            "auth_status" => {
                let output = content_text(&frame["output"]);
                let event = self.progress(format!("Claude authentication: {output}"));
                step.events.push(event);
                if let Some(error) = frame["error"].as_str() {
                    step.events.push(Event::Error {
                        message: error.into(),
                        fatal: false,
                    });
                }
                for token in output.split_whitespace() {
                    if token.starts_with("https://") {
                        step.events.push(Event::OpenUrl { url:token.into(), instructions:"Complete Claude authentication in your browser; never share authentication codes in chat".into() });
                    }
                }
            }
            "command_lifecycle" => {
                // UUID-tagged user messages receive these transport lifecycle
                // notifications. A submitted command can be refused here.
                let state = required(&frame, "state")?;
                // A turn Claude Code starts on schedule has no message of its
                // own on the wire; a notice stands for its prompt.
                if !child && let Some(notice) = self.schedule.fired(&frame, self.schedule.now()) {
                    step.events.push(Event::Item(notice));
                }
                if let Some(id) = frame["command_uuid"].as_str() {
                    // Claude Code 2.1.325 also refuses a command outright.
                    let dropped = matches!(state, "cancelled" | "discarded" | "refused");
                    if !child && self.turn_prompt.as_deref() == Some(id) {
                        if matches!(state, "queued" | "started" | "completed") {
                            self.turn_prompt_received = true;
                            self.confirm_staged_prompt(id);
                        }
                        if state == "queued" {
                            self.turn_prompt_queued = true;
                        }
                        if matches!(state, "started" | "completed") || dropped {
                            self.turn_prompt_queued = false;
                        }
                        if matches!(state, "started" | "completed") {
                            self.autonomous_turn = false;
                        }
                        if matches!(state, "queued" | "started") {
                            self.idle_result = None;
                        }
                    }
                    if dropped
                        && self
                            .compaction
                            .requested()
                            .is_some_and(|compact| compact.prompt == id)
                    {
                        self.compaction.reset();
                        step.compaction = Some(crate::agent_execution::CompactionOutcome::Failed(
                            "Claude discarded the compaction command".into(),
                        ));
                    }
                    if !dropped
                        && let Some(message) = self.submissions.get_mut(id)
                        && message.courier
                    {
                        // Claude Code holds the courier's message from here
                        // on: it runs in this turn, or after it if none is
                        // left. The courier hears as it starts.
                        message.admit();
                    }
                    if state == "queued" {
                        if let Some(message) = self.submissions.get_mut(id) {
                            message.admit();
                            if !message.courier
                                && message.deferred.is_some()
                                && !self.queued.iter().any(|queued| queued.id == id)
                            {
                                self.queued.push(message.input.preview.clone());
                            }
                        }
                    } else if matches!(state, "started" | "completed") || dropped {
                        if !dropped
                            && self.submissions.get(id).is_some_and(|submission| {
                                submission.missing && submission.deferred.is_none()
                            })
                        {
                            // It went after all.
                            step.events.push(Event::ItemsRemoved {
                                ids: vec![chat::may_not_have_gone_id(id)],
                            });
                            self.shown_missing.retain(|shown| shown != id);
                        }
                        if matches!(state, "started" | "completed")
                            && self.submissions.contains_key(id)
                        {
                            self.note_folder_added(id);
                            self.accept_user_prompt(id, &mut step);
                        }
                        // A courier message is delivered as it starts; one
                        // dropped is answered below, and one let go of at a
                        // Stop was answered then.
                        if matches!(state, "started" | "completed")
                            && self.submissions.get(id).is_some_and(|submission| {
                                submission.courier && !submission.released
                            })
                        {
                            self.courier.accept();
                        }
                        if state == "started"
                            && (self.submissions.contains_key(id)
                                || self.turn_prompt.as_deref() == Some(id))
                        {
                            self.awaiting_courier = false;
                            // Claude Code starts what it holds in order, so
                            // one it let go of before this is not coming.
                            self.submissions
                                .retain(|other, submission| other == id || !submission.released);
                            if self.turn_prompt.is_none()
                                && (!self.turn_start.is_confirmed() || self.hand_over.is_some())
                            {
                                self.turn_prompt = Some(id.into());
                                if let Some(submission) = self.submissions.get(id) {
                                    let text = submission
                                        .input
                                        .full_text
                                        .as_deref()
                                        .unwrap_or(&submission.input.preview.text);
                                    self.turn_is_user_prompt =
                                        !submission.courier && !text.trim_start().starts_with('/');
                                }
                            }
                            if self.hand_over.take().is_some() {
                                self.set_send_now(None, &mut step);
                            }
                            if self
                                .turn_prompt
                                .as_deref()
                                .is_none_or(|prompt| prompt == id)
                            {
                                self.confirm_turn_start(&mut step);
                            }
                            self.turn_carriers.observe(id);
                            self.status(true, WORKING, &mut step);
                        }
                        self.queued.retain(|message| message.id != id);
                        // A turn that is running, as one that compacts first,
                        // settles with its own ending.
                        if self.queued.is_empty() && !self.turn_start.is_started() {
                            self.finish_hand_over(&mut step);
                        }
                        if dropped && self.turn_start.is_submitted(id) {
                            self.finish_rejected_prompt(id, state, &frame, &mut step);
                        }
                        if let Some(submission) = self.submissions.remove(id)
                            && let Some(items) = submission.deferred
                        {
                            if dropped && let Some(hold) = submission.hold {
                                self.remember_retracted(id);
                                self.keep_held(
                                    submission.input,
                                    submission.deferred_bytes,
                                    hold,
                                    true,
                                );
                                match hold {
                                    Hold::ForReader | Hold::ForUsageLimit | Hold::ForSignIn => {
                                        step.events.push(Event::Capabilities(self.capabilities()))
                                    }
                                    Hold::Released => {
                                        self.release_reader_held(&mut step);
                                        if !self.activity.is_busy() && !self.turn_start.is_started()
                                        {
                                            self.reserve_queued_turn(&mut step);
                                        }
                                    }
                                    Hold::ForRestart => {}
                                }
                            } else if matches!(state, "started" | "completed") {
                                // Claude Code may take a message queued for
                                // after the turn into the same run.
                                if submission.mode == PromptMode::Queue {
                                    step.follow_ups
                                        .extend(items.iter().map(|item| item.id.clone()));
                                }
                                step.events.extend(items.into_iter().map(Event::Item));
                            } else if submission.courier {
                                // Never shown, so nothing is taken back; the
                                // courier delivers it later.
                                self.remember_retracted(id);
                                self.drop_courier_steer(
                                    submission.admitted,
                                    submission.released,
                                    state,
                                    &mut step,
                                );
                            } else {
                                // A delayed replay acknowledgement must not
                                // resurrect a message the provider discarded.
                                self.remember_retracted(id);
                                step.events.push(Event::QueueRemoval(chat::QueueRemoval {
                                    id: id.into(),
                                    removed: true,
                                }));
                            }
                        }
                    }
                    if self.hand_over.is_none() {
                        self.show_missing_messages(&mut step);
                    }
                    step.events.push(self.queue_listing());
                    self.settle_send_now(&mut step);
                    if dropped
                        && !self.activity.is_busy()
                        && !self.turn_start.is_started()
                        && !self.ended_interrupted
                        && !self.queued_turn_reserved
                    {
                        self.reserve_queued_turn(&mut step);
                    }
                }
                // A message's own progress says nothing of what the turn does.
                let status = if self.queued_turn_reserved {
                    self.activity
                        .status("Claude is starting the next queued message")
                } else if self.activity.is_busy() {
                    self.progress(WORKING)
                } else {
                    self.activity.status("Claude turn complete")
                };
                step.events.push(status);
            }
            "tool_progress" => {
                if !child && self.matches_turn_command(&frame) {
                    self.idle_result = None;
                }
                step.events.push(self.progress(format!(
                    "{} running ({} seconds)",
                    string(&frame, "tool_name"),
                    frame["elapsed_time_seconds"]
                )));
            }
            "tool_use_summary" => {
                step.events.push(Event::Item(text_item(
                    required(&frame, "uuid")?.into(),
                    Role::System,
                    string(&frame, "summary").into(),
                    false,
                )));
            }
            "rate_limit_event" => {
                let info = &frame["rate_limit_info"];
                if let Some(update) = account::claude::parse_rate_limit_event(info) {
                    step.events
                        .push(Event::AccountUsage(LiveReport::Claude(update)));
                }
                let detail = rate_limit_detail(info);
                if !detail.is_empty() {
                    let event = self.progress(detail);
                    step.events.push(event);
                }
            }
            "prompt_suggestion" => {
                // Claude's SDK emits at most one suggestion after each result,
                // with session identity but no turn ID. Accept only the current
                // result-delimited idle generation; new input invalidates it.
                if !self.activity.is_busy()
                    && frame["session_id"].as_str() == self.session_id.as_deref()
                    && self.session_id.is_some()
                    && let Some((generation, source)) = self.suggestion_turn.take()
                    && generation == self.attention_generation
                    && let Some(text) = frame["suggestion"].as_str()
                    && chat::PromptSuggestion::valid_text(text)
                {
                    step.events.push(Event::PromptSuggestion {
                        session_id: self.session_id.clone().unwrap(),
                        source,
                        text: text.into(),
                    });
                }
            }
            "keep_alive" => {}
            other => self.warn_unknown("frame", other),
        }
        self.remember_failure_receipt(receipt);
        Ok(step)
    }
}
