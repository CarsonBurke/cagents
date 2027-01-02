//! Moving an open conversation to a process launched in [`BYPASS`]. Claude
//! Code goes over to that mode only in a process started for it, and one
//! merely allowed to go over later runs actions unasked before anyone chose
//! it, so no launch in another mode allows it.

use super::*;
use crate::model::LaunchRecipe;

/// Marks the request made for the person's own choice of [`BYPASS`], which
/// alone may restart the process: false once they have chosen another mode
/// before its answer.
pub(super) const CHOSEN: &str = "_cagents_chosen";

/// The option that opens the conversation `id`, or starts it under that ID.
pub(super) fn session_argument(resumed: bool, id: &str) -> String {
    if resumed {
        format!("--resume={id}")
    } else {
        format!("--session-id={id}")
    }
}

/// The options that launch a process in [`BYPASS`]. Claude Code takes the
/// last mode its command line names.
pub(super) fn bypass_arguments() -> [String; 2] {
    ["--permission-mode".into(), BYPASS.into()]
}

/// Whether Claude Code refused a mode because its process was not launched
/// for it, rather than because of a policy, which a new process would meet
/// as well.
pub(super) fn needs_launch(response: &Value) -> bool {
    match response["error_code"].as_str() {
        Some(code) => code == "bypass_not_launched",
        None => {
            string(response, "error").contains("not launched with --dangerously-skip-permissions")
        }
    }
}

/// Whether a process launched for `recipe` would exit rather than start in
/// [`BYPASS`]: as root, Claude Code does unless it is told it is sandboxed.
pub(super) fn refused_as_root(recipe: &LaunchRecipe) -> bool {
    // SAFETY: `geteuid` has no preconditions and returns the effective UID.
    let root = unsafe { libc::geteuid() } == 0;
    root && !sandboxed(recipe)
}

pub(super) fn sandboxed(recipe: &LaunchRecipe) -> bool {
    let set = |name: &str| {
        recipe.environment.get(name).cloned().or_else(|| {
            (!recipe.unset_environment.contains(name))
                .then(|| std::env::var(name).ok())
                .flatten()
        })
    };
    // Claude Code reads the one exactly and the other as a switch.
    set("IS_SANDBOX").is_some_and(|value| value == "1")
        || set("CLAUDE_CODE_BUBBLEWRAP").is_some_and(|value| {
            matches!(
                value.trim().to_ascii_lowercase().as_str(),
                "1" | "true" | "yes" | "on"
            )
        })
}

/// `names` as a sentence lists them.
fn listed(names: &[String]) -> String {
    match names {
        [] => String::new(),
        [only] => only.clone(),
        [first @ .., last] => format!("{} and {last}", first.join(", ")),
    }
}

fn mode_label() -> &'static str {
    chat::permission_mode::label(Provider::Claude, BYPASS)
}

impl Claude {
    /// The request that opens the protocol with a new process.
    pub(super) fn handshake(&mut self) -> Result<Step, String> {
        self.control(json!({
            "subtype": "initialize",
            "forwardSubagentText": true,
            "supportedDialogKinds": [],
            "promptSuggestions": true,
        }))
    }

    /// This process can't take [`BYPASS`], which the person chose, so the
    /// conversation goes on in a new one once it is at rest.
    pub(super) fn await_bypass(&mut self, step: &mut Step) -> Result<(), String> {
        if self.bypass_refused_as_root {
            step.events.push(Event::Error {
                message: chat::failure::permission::mode_not_entered(
                    mode_label(),
                    "Claude Code doesn't start in that mode as root",
                ),
                fatal: false,
            });
            return Ok(());
        }
        self.bypass_awaited = true;
        if self.activity.is_busy() {
            step.events.push(self.turn_status());
        }
        // The new process is given what Claude confirmed, so a change it may
        // have made without saying so has to be known first.
        if !self.unconfirmed_permissions.is_empty()
            && !self.controls.values().any(permission_control)
        {
            let Ok(read) = self.ask_permissions(json!({"subtype":"get_settings"})) else {
                self.withdraw_unconfirmed(step);
                return Ok(());
            };
            step.writes.extend(read.writes);
        }
        self.queue_for_restart(step)
    }

    /// The person named `mode`, in the picker or in approving a plan. One this
    /// process takes answers for an earlier choice of [`BYPASS`], and any for
    /// the mode a process that starts was still to be asked for, which would
    /// win by going out later. Whatever lets them name a mode comes here.
    pub(super) fn mode_chosen(&mut self, mode: &str, step: &mut Step) {
        self.restore_settings
            .retain(|request| request["subtype"] != "set_permission_mode");
        if mode != BYPASS {
            self.stay_in_mode(step);
        }
        self.publish_next_mode(step);
    }

    /// The person answered for [`BYPASS`], chosen before, by staying in the
    /// mode in force or naming one this process takes.
    pub(super) fn stay_in_mode(&mut self, step: &mut Step) {
        self.withdraw_restart(step);
        self.settle_restart_wait(step);
        self.publish_next_mode(step);
    }

    /// Whether the conversation is to go on in [`BYPASS`]: it waits for a new
    /// process, or the one started for it has yet to confirm the mode.
    fn bypass_ahead(&self) -> bool {
        if self.bypass_awaited {
            // Whatever takes the conversation on meanwhile gives it this mode,
            // which it mustn't have without a rule Claude may have taken or is
            // still to answer for; see [`Self::withdraw_unconfirmed`].
            return self.unconfirmed_permissions.is_empty()
                && !self.controls.values().any(changes_permissions);
        }
        let mut asked = self
            .restore_settings
            .iter()
            .chain(self.controls.values())
            .filter(|request| request["subtype"] == "set_permission_mode")
            .peekable();
        self.next_mode_told
            && !self.ready
            && self.reported_permission_mode.as_deref() != Some(BYPASS)
            && asked.peek().is_some()
            && asked.all(|request| request["mode"] == BYPASS)
    }

    /// Shows [`BYPASS`] as the next mode from when it waits until it is in
    /// force or given up.
    pub(super) fn publish_next_mode(&mut self, step: &mut Step) {
        let ahead = self.bypass_ahead();
        if ahead != self.next_mode_told {
            self.next_mode_told = ahead;
            step.events
                .push(Event::NextPermissionMode(ahead.then(|| BYPASS.to_owned())));
        }
    }

    /// Whether Claude has yet to answer for a mode the person chose, rather
    /// than one asked for again as the process starts.
    pub(super) fn chosen_mode_asked(&self) -> bool {
        self.controls.values().any(|request| {
            request["subtype"] == "set_permission_mode"
                && request["_cagents_restore_setting"] != true
        })
    }

    /// Claude answered for a mode the person chose. A process that starts
    /// takes messages only once it has, so none runs in the mode it was
    /// launched in; one that refuses is asked for the mode the conversation
    /// was in.
    pub(super) fn chosen_mode_answered(
        &mut self,
        refused: bool,
        step: &mut Step,
    ) -> Result<(), String> {
        if self.ready {
            return Ok(());
        }
        if refused {
            self.restore_previous_mode();
        }
        let starting = self.controls.values().any(|request| {
            request["subtype"] == "initialize" || request["_cagents_restore_setting"] == true
        });
        if starting {
            // Its answer goes on from here.
            return Ok(());
        }
        self.restore_next_setting(step)
    }

    fn withdraw_restart(&mut self, step: &mut Step) {
        for request in self.controls.values_mut() {
            if let Some(chosen) = request.get_mut(CHOSEN) {
                *chosen = json!(false);
            }
        }
        if !std::mem::take(&mut self.bypass_awaited) {
            return;
        }
        self.retract_restart_notice(step);
        if self.activity.is_busy() {
            step.events.push(self.turn_status());
        }
    }

    fn retract_restart_notice(&mut self, step: &mut Step) {
        if let Some(id) = self.restart_notice.take() {
            step.events.push(Event::ItemsRemoved { ids: vec![id] });
        }
    }

    /// What the restart waits for, in words for the status.
    pub(super) fn restart_wait(&self) -> Option<String> {
        self.bypass_awaited.then(|| {
            let mode = mode_label();
            if self.activity.is_busy() {
                format!("Claude switches to {mode} when this turn ends")
            } else if self.restart_holders() > 0 {
                format!("Claude switches to {mode} when its background work ends")
            } else {
                format!("Claude is switching to {mode}")
            }
        })
    }

    /// How much background work the restart waits for. What Claude Code marks
    /// as only watching holds nothing up: the conversation doesn't list it, so
    /// nobody could tell what to stop, and closing an idle conversation for
    /// another account ends it as well.
    pub(super) fn restart_holders(&self) -> usize {
        if self.background_level.is_some() {
            self.level_activity.len()
        } else {
            self.background_tasks()
        }
    }

    /// Names that work, as far as Claude Code says what it is.
    fn restart_holder_names(&self) -> Option<String> {
        const NAMED: usize = 4;
        self.background_level.as_ref()?;
        let mut names: Vec<_> = self
            .level_tasks
            .iter()
            .take(NAMED)
            .map(|(_, task)| match task.label.as_str() {
                "" if task.command => "a command".to_owned(),
                "" => "a task".to_owned(),
                label => label.to_owned(),
            })
            .collect();
        match self.level_tasks.len().saturating_sub(NAMED) {
            0 => {}
            more => names.push(format!("{more} more")),
        }
        match self
            .level_activity
            .len()
            .saturating_sub(self.level_tasks.len())
        {
            0 => {}
            1 => names.push("a subagent".into()),
            agents => names.push(format!("{agents} subagents")),
        }
        (!names.is_empty()).then(|| listed(&names))
    }

    /// Whether what the person queues goes to the new process. While
    /// background work keeps this one, that may be long in coming, and it
    /// takes the queue as ever.
    pub(super) fn restart_takes_queue(&self) -> bool {
        self.bypass_awaited && self.restart_holders() == 0
    }

    /// Marks locally buffered `NextTurn` messages to wait for the new process,
    /// and takes any wire-queued `PromptMode::Queue` messages out of Claude
    /// Code's queue. What is steered into the turn stays, and so does what
    /// follows a queue left to the reader.
    pub(super) fn queue_for_restart(&mut self, step: &mut Step) -> Result<(), String> {
        if !self.restart_takes_queue()
            || !self.activity.is_busy()
            || self.holds_for_reader()
            || self.send_now_may_act()
        {
            return Ok(());
        }
        if !self.held.is_empty() && self.held_state == BufferedState::NextTurn {
            self.held_state = BufferedState::ForRestart;
        }
        let writes = self.take_from_queue(Hold::ForRestart, |submission| {
            submission.mode == PromptMode::Queue && submission.hold.is_none()
        })?;
        step.writes.extend(writes);
        Ok(())
    }

    /// The reader has written since their Stop, so what it held goes again,
    /// to the new process.
    pub(super) fn leave_held_to_restart(&mut self, step: &mut Step) {
        let held = self.holds_for_reader();
        for submission in self.submissions.values_mut() {
            if matches!(
                submission.hold,
                Some(Hold::ForReader | Hold::ForUsageLimit | Hold::Released | Hold::ForRestart)
            ) {
                submission.hold = Some(Hold::ForRestart);
            }
        }
        if !self.held.is_empty() && self.held_state != BufferedState::ForSignIn {
            self.held_state = BufferedState::ForRestart;
        }
        self.publish_hold_change(held, step);
    }

    /// Says what a restart waits for once only background work is left, and
    /// sends what was held for one that is over, or that such work puts off.
    pub(super) fn settle_restart_wait(&mut self, step: &mut Step) {
        if !self.ready {
            return;
        }
        let busy = self.activity.is_busy();
        let background = self.restart_holders() > 0;
        if background
            && !busy
            && (self.restart_notice.is_none()
                || self.level_tasks_due
                || step
                    .events
                    .iter()
                    .any(|event| matches!(event, Event::Status { .. })))
            && let Some(wait) = self.restart_wait()
        {
            step.events.push(self.activity.status(wait.clone()));
            // A conversation at rest shows its background work rather than
            // its status, so the transcript says it too, and keeps to what
            // still runs.
            let id = self
                .restart_notice
                .get_or_insert_with(|| format!("restart-wait:{}", uuid::Uuid::new_v4()))
                .clone();
            let running = self
                .restart_holder_names()
                .map(|names| format!("Still running: {names}.\n\n"))
                .unwrap_or_default();
            step.events.push(Event::Item(notice_item(
                id,
                &wait,
                format!(
                    "Claude Code takes this mode only in a new process, and what runs in the background would end with this one.\n\n{running}To switch sooner, ask Claude to stop it. To keep the mode Claude is in, choose any mode other than {}.",
                    mode_label()
                ),
            )));
        }
        if self.held.is_empty()
            || self.held_state != BufferedState::ForRestart
            || (self.bypass_awaited && (busy || !background))
        {
            return;
        }
        self.held_state = BufferedState::NextTurn;
        if busy {
            self.release_reader_held(step);
            return;
        }
        match self.send_held_now() {
            Ok(sent) => {
                step.writes.extend(sent.writes);
                step.events.extend(sent.events);
            }
            Err(message) => {
                self.held_state = BufferedState::ForReader;
                self.publish_held(step);
                step.events.push(Event::Error {
                    message,
                    fatal: false,
                });
            }
        }
    }

    /// Whether Claude has yet to answer for the person's choice of [`BYPASS`].
    pub(super) fn bypass_asked(&self) -> bool {
        self.controls
            .values()
            .any(|request| request[CHOSEN] == true)
    }

    /// Takes the switch back over a permission settings change that failed or
    /// went unanswered: the new process is given only what Claude confirmed,
    /// so it would run actions unasked without, say, a rule that denies some.
    pub(super) fn withdraw_unconfirmed(&mut self, step: &mut Step) {
        if !self.bypass_awaited {
            return;
        }
        let label = mode_label();
        step.events.push(Event::Item(notice_item(
            format!("restart-withdrawn:{}", uuid::Uuid::new_v4()),
            &format!("Claude did not switch to {label}"),
            format!("You changed the permission settings, and Claude did not confirm it. The new process this mode needs would have started without that change.\n\nThe conversation goes on in the mode it shows. Check the permission settings, then choose {label} again."),
        )));
        self.stay_in_mode(step);
    }

    /// Whether the answer to `request` tells if Claude has made a change to
    /// the permission settings: the one it carries, or an earlier one.
    fn settles_change(&self, request: &Value) -> bool {
        changes_permissions(request)
            || (permission_control(request) && !self.unconfirmed_permissions.is_empty())
    }

    /// When the switch is taken back for a permission settings change Claude
    /// hasn't confirmed.
    pub(super) fn change_given_up_at(&self) -> Option<Instant> {
        self.controls
            .values()
            .any(|request| self.settles_change(request))
            .then_some(self.permissions_asked)
            .flatten()
            .map(|at| at + PERMISSION_READ_GRACE)
    }

    /// When a restart may go ahead without another frame, once
    /// [`BACKGROUND_REPORT_GRACE`] is over or an answer is given up on, or is
    /// taken back; see [`Self::change_given_up_at`].
    pub(super) fn restart_deadline(&self) -> Option<Instant> {
        if !self.bypass_awaited {
            return None;
        }
        let change = self.change_given_up_at();
        if self.activity.is_busy() {
            return change;
        }
        let now = Instant::now();
        self.controls
            .values()
            .filter_map(|request| self.given_up_at(request))
            .filter(|at| *at > now)
            .chain(self.background_reported)
            .chain(change)
            .min()
    }

    /// When the answer to `request`, which only asks, no longer counts, as
    /// the next such request would find. `None` for one that counts until it
    /// comes, as a change does.
    fn given_up_at(&self, request: &Value) -> Option<Instant> {
        if self.settles_change(request) {
            None
        } else if permission_control(request) {
            self.permissions_asked.map(|at| at + PERMISSION_READ_GRACE)
        } else if request.get(login::CHECKS).is_some() {
            self.login.check_given_up_at()
        } else {
            None
        }
    }

    /// Whether the answer to `request` would be missed. The next process is
    /// asked for the context's use anew, and a Send now has nothing left to
    /// send once the queue is empty, which a restart waits for.
    fn owed_before_restart(&self, request: &Value, now: Instant) -> bool {
        request["subtype"] != "get_context_usage"
            && request["send_now"] != true
            && self.given_up_at(request).is_none_or(|at| now < at)
    }

    /// Whether nothing would be lost with this process: it is at rest, has
    /// answered everything asked of it, and runs nothing in the background.
    pub(super) fn ready_to_restart(&self, now: Instant) -> bool {
        self.ready
            && !self.activity.is_busy()
            && !self.queued_turn_reserved
            && !self.turn_start.is_started()
            && self.execution.is_empty()
            && self.pending.is_empty()
            && !self
                .controls
                .values()
                .any(|request| self.owed_before_restart(request, now))
            && self.queued.is_empty()
            && self
                .submissions
                .values()
                .all(|submission| submission.released || submission.missing)
            && self.hand_over.is_none()
            && !self.courier.has_outcome()
            && self.deferred_attention.is_empty()
            && !self.compaction.pending()
            && self.restart_holders() == 0
            && self.background_reported.is_none_or(|at| at <= now)
    }

    /// Whether Claude Code saved anything of `session` to resume. It saves
    /// nothing before the first prompt.
    fn has_transcript(&self, session: &str) -> bool {
        match &self.transcripts {
            Some((config, cwd)) => !matches!(
                History::confirm(config, cwd, session),
                Err(HistoryUnavailable::Missing(_))
            ),
            None => self.resumed,
        }
    }

    /// The same conversation in a new process launched in [`BYPASS`]. The
    /// mode in force, and the one it would reopen in, stay as they were until
    /// that process confirms the new one.
    pub(super) fn restarted(&mut self) -> Result<super::super::ProviderRestart, String> {
        let mut left = Step::default();
        self.controls.clear();
        // Nothing fallible follows it.
        let mut initial = self.handshake()?;
        let remove = self
            .prepared_identity
            .as_ref()
            .map(|launched| session_argument(launched.resumed, &launched.session_id))
            .into_iter()
            .collect();
        let session = self
            .session_id
            .clone()
            .unwrap_or_else(|| uuid::Uuid::new_v4().to_string());
        let saved = self.has_transcript(&session);
        let mut add = vec![session_argument(saved, &session)];
        add.extend(bypass_arguments());

        // What a project that is off forbids goes to the new process as well,
        // but isn't the chat's own to keep.
        let mut confirmed = self.settings.without(
            &self.limits,
            self.prepared_identity
                .as_ref()
                .map(|launched| &launched.settings),
            &self.added_rules,
        );
        if let Some(mode) = &self.reported_permission_mode {
            confirmed.permission_mode = Some(mode.clone());
        }
        let mut chosen = confirmed.restricted(&self.limits);
        chosen.permission_mode = Some(BYPASS.into());

        let mut events = vec![
            Event::Ready(false),
            Event::Status {
                busy: false,
                detail: format!("Restarting Claude in {}", mode_label()),
            },
        ];
        self.retract_restart_notice(&mut left);
        let restores_schedule = saved && !self.owned_schedule && self.own_schedule_allowed;
        if let Some(notice) = self.lost_with_process(restores_schedule) {
            left.events.push(Event::Item(notice));
        }
        events.append(&mut left.events);
        events.append(&mut initial.events);
        initial.events = events;

        let mut fresh = std::mem::take(self);
        fresh.leave_process();
        fresh.restore_settings = chosen.controls();
        fresh.prepared_identity = Some(PreparedIdentity {
            session_id: session.clone(),
            resumed: saved,
            settings: confirmed,
            // Read from the adapter, which goes on being held to them.
            limits: serde_json::Map::new(),
        });
        fresh.session_id = Some(session);
        fresh.resumed = saved;
        fresh.restore_durable_schedule = restores_schedule;
        fresh.level_tasks_due = true;
        Ok(super::super::ProviderRestart {
            remove,
            add,
            adapter: Box::new(fresh),
            initial,
        })
    }

    /// Ends the schedule this process kept for itself, and says in one notice
    /// what the person would miss: what `restores_schedule` won't bring back
    /// of it, and what they granted for the session only.
    fn lost_with_process(&mut self, restores_schedule: bool) -> Option<Item> {
        let now = self.schedule.now();
        let ended = self.schedule.process_ended(now);
        let prompts = if self.owned_schedule {
            Vec::new()
        } else {
            schedule::described(&ended, now, |job| !(job.durable && restores_schedule))
        };
        let mut lost = Vec::new();
        let mut body = Vec::new();
        // The switch doesn't wait for what only watches; see
        // [`Self::restart_holders`].
        if self
            .background_level
            .as_ref()
            .is_some_and(|all| all.len() > self.level_activity.len())
        {
            lost.push("something Claude was watching".to_owned());
            body.push("Ask Claude to watch it again if you still want that.".to_owned());
        }
        if !prompts.is_empty() {
            lost.push(match prompts.len() {
                1 => "a scheduled prompt".to_owned(),
                several => format!("{several} scheduled prompts"),
            });
            let them = if prompts.len() == 1 { "it" } else { "them" };
            body.push(format!(
                "Claude had scheduled:\n\n- {}\n\nAsk Claude to schedule {them} again if you still want {them}.",
                prompts.join("\n- "),
            ));
        }
        if self.allowed_for_session {
            lost.push("what you allowed for the session".into());
            body.push("In a mode that asks, Claude asks about that again.".into());
        }
        if self.folder_added {
            lost.push("folders added with /add-dir".into());
            body.push("Add a folder again if Claude still needs it.".into());
        }
        (!lost.is_empty()).then(|| {
            notice_item(
                format!("restart-ended:{}", uuid::Uuid::new_v4()),
                &format!("The switch to {} ended {}", mode_label(), listed(&lost)),
                body.join("\n\n"),
            )
        })
    }

    /// Notes a folder the person's message `id` gives Claude for the session.
    pub(super) fn note_folder_added(&mut self, id: &str) {
        let adds = self.submissions.get(id).is_some_and(|submission| {
            let mut words = submission.input.preview.text.split_whitespace();
            words.next() == Some("/add-dir") && words.next().is_some()
        });
        if adds && self.commands.iter().any(|known| known.name == "add-dir") {
            self.folder_added = true;
        }
    }

    /// Forgets what belongs to the process that ends, and keeps the
    /// conversation and the person's choices for it.
    fn leave_process(&mut self) {
        reset!(
            self,
            keep: [
                session_id,
                prepared_identity,
                limits,
                added_rules,
                permissions_wanted,
                unconfirmed_permissions,
                titles,
                resumed,
                begins_anew,
                cwd,
                async_input,
                side_questions,
                spares_background,
                moves_commands,
                send_now_advertised,
                // What waits goes to the new process, or for the reader.
                held,
                held_state,
                next_held_turn,
                bypass_refused_as_root,
                // Still told, until the new process confirms the mode.
                next_mode_told,
                launch_mode,
                courier,
                held_stop_notice,
                attention_generation,
                retired_prompts,
                root_message_starts,
                root_results,
                saved_root,
                saved_source,
                saved_outputs,
                transcripts,
                retired,
                // Only the handshake, asked before.
                controls,
                unknown_frames,
                stream_events,
                carrier_offsets,
                message_offsets,
                message_order,
                carrier_items,
                carrier_parent,
                carrier_order,
                retracted,
                retracted_order,
                delivered_peer_sources,
                delivered_peer_source_order,
                tools,
                tool_bodies,
                labelled_agents,
                agent_profiles,
                represented_agents,
                visible_task_rows,
                edit_tools,
                skill_loads,
                attached_files,
                loaded_skills,
                plan_calls,
                plan_tasks,
                tool_inputs,
                tool_input_order,
                dismissed_denials,
                blocked_calls,
                history_blocked_calls,
                permissions,
                plans,
                mode_before_plan,
                proposals,
                tool_order,
                agent_order,
                report_tasks,
                task_outcomes,
                history_outcomes,
                evicted_launches,
                failure_receipts,
                delivered_task_endings,
                handed_back,
                // Agents an earlier process left, as history told of them.
                background_agents,
                restarted_agents,
                agent_calls,
                addressed_agents,
                refused_agents,
                agent_task_calls,
                ended_agents,
                superseded_agents,
                nested_calls,
                nested_messages,
                nested_tasks,
                unreported_agents,
                level_tasks_due,
                published_tasks,
                published_commands,
                published_background_tasks,
                schedule,
                restore_durable_schedule,
                own_schedule_allowed,
                owned_schedule,
                command_task_calls,
                unconfirmed_agents,
                recent_failed_agents,
                accepted_user_prompts,
                models,
                resolved,
                resolved_labels,
                selected,
                running,
                running_reasoning,
                cache_read_tokens,
                cache_write_tokens,
                reasoning,
                fast_mode,
                commands,
                authored,
                skills,
                aliases,
                usage,
                context_model,
                context_result_window,
                context_usage_stale,
                history,
                // The rest of the file is read on whichever process runs.
                history_rest,
                history_missing,
                history_only,
                forced_history,
                compaction_summary_due,
                login,
                branch,
            ],
            forget: [
                stop_causes,
                settings,
                restore_settings,
                reported_permission_mode,
                shell_place,
                ready,
                activity,
                send_now,
                send_now_request,
                send_now_ask_again,
                hand_over,
                submissions,
                shown_missing,
                queued,
                bypass_awaited,
                allowed_for_session,
                folder_added,
                restart_notice,
                background_reported,
                awaiting_courier,
                interruption,
                stop_requests,
                between_turn_stop_generation,
                reported,
                ended_interrupted,
                stop_marked,
                stop_drawn,
                refused_calls,
                suggestion_turn,
                turn_start,
                turn_prompt,
                turn_prompt_received,
                idle_result,
                deferred_attention,
                turn_carriers,
                execution,
                pending,
                streams,
                permissions_asked,
                tasks,
                command_tasks,
                subagent_tasks,
                foreground_tasks,
                moved_commands,
                launches,
                waiting_agents,
                background_level,
                level_activity,
                level_tasks,
                task_parents,
                stranded_agents,
                started_tasks,
                compaction,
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
    }

    /// Claude Code refused [`BYPASS`] in a process launched for it, as a
    /// policy may, and runs in a mode of its own choosing: it is asked for
    /// the one the conversation was in instead.
    pub(super) fn bypass_not_restored(&mut self, error: &str, step: &mut Step) {
        let label = mode_label();
        step.events.push(Event::Item(notice_item(
            format!("restore-setting:{}", uuid::Uuid::new_v4()),
            &format!("Claude could not switch to {label}"),
            format!("Claude Code said: {error}\n\nThe conversation goes on in the mode it shows."),
        )));
        self.restore_previous_mode();
    }

    /// Asks a process that starts for the mode the conversation was in,
    /// unless the person has chosen one since: that one stands, taken or
    /// still to be answered.
    fn restore_previous_mode(&mut self) {
        if self.settings.permission_mode.is_some() || self.chosen_mode_asked() {
            return;
        }
        let previous = self
            .prepared_identity
            .as_ref()
            .and_then(|identity| identity.settings.permission_mode.as_deref())
            .filter(|mode| *mode != BYPASS)
            .or(self.launch_mode.as_deref())
            .map(|mode| if mode == "default" { "manual" } else { mode })
            .filter(|mode| {
                *mode != BYPASS && self.reported_permission_mode.as_deref() != Some(*mode)
            });
        if let Some(mode) = previous {
            self.restore_settings
                .push_front(json!({"subtype":"set_permission_mode", "mode":mode}));
        }
    }
}
