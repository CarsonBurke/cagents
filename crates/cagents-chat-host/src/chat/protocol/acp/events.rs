use super::*;
use std::path::Path;

impl Acp {
    pub(super) fn respond(&mut self, id: u64, outcome: Result<&Value, &Value>, step: &mut Step) {
        let Some(pending) = self.pending.remove(&id) else {
            return;
        };
        match pending {
            Pending::Initialize => match outcome {
                Ok(result) => self.initialized(result, step),
                Err(error) => {
                    let message = self.failure(error);
                    self.fail(message, step);
                }
            },
            Pending::Open => match outcome {
                Ok(result) => self.opened(result, step),
                Err(error) => {
                    let message = match &self.resume {
                        Some(_) if !(self.profile.sign_in_required)(error) => format!(
                            "{} could not resume this conversation: {}",
                            self.profile.label,
                            self.failure(error)
                        ),
                        _ => self.failure(error),
                    };
                    self.replay = None;
                    self.fail(message, step);
                }
            },
            Pending::ListTitle { pages_left } => self.listed_title(outcome, pages_left, step),
            Pending::Setting {
                setting,
                setter,
                prior_mode,
            } => {
                self.setting_in_flight = false;
                match outcome {
                    Ok(result) => self.setting_applied(&setting, setter, result, step),
                    Err(error) => {
                        if let Setting::Mode(mode) = &setting
                            && self.stage == Stage::Ready
                            && !self.activity.is_busy()
                            && !self
                                .settings
                                .iter()
                                .any(|later| matches!(later, Setting::Mode(_)))
                            && crate::chat::protocol::refuses_for_good(error)
                        {
                            let mode = self.shown_mode(mode);
                            step.events.push(Event::PermissionModeRefused(mode));
                        }
                        let (what, value) = setting.choice();
                        let message =
                            if (self.profile.sign_in_required)(error) || no_allowance(error) {
                                self.failure(error)
                            } else {
                                setting::not_changed(
                                    self.profile.label,
                                    what,
                                    value,
                                    &rpc::error_message(error),
                                )
                            };
                        self.setting_failed(&setting, message, step);
                        if let Some(prior_mode) = prior_mode
                            && self.config.current_mode() == Some(prior_mode.as_str())
                        {
                            self.save_current_antigravity_mode(step);
                        }
                    }
                }
                self.advance_settings(step);
            }
            Pending::Prompt => {
                if self.compaction.requested() == Some(&id) {
                    self.compaction.reset();
                    use crate::agent_execution::CompactionOutcome::{Failed, Unconfirmed};
                    // ACP confirms how a prompt ended but does not report
                    // whether a slash command replaced the model's context.
                    step.compaction = Some(match outcome {
                        Err(error) => Failed(self.failure(error)),
                        Ok(result) if result["stopReason"] == "end_turn" => Unconfirmed(
                            "This provider finished /compact without confirming context compaction"
                                .into(),
                        ),
                        Ok(result) => Failed(format!(
                            "{} ended /compact with {}",
                            self.profile.label,
                            result["stopReason"]
                                .as_str()
                                .unwrap_or("an unknown stop reason")
                        )),
                    });
                }
                self.answered(id, outcome, step);
            }
        }
    }

    pub(super) fn initialized(&mut self, result: &Value, step: &mut Step) {
        let version = result["protocolVersion"].as_u64();
        if version != Some(PROTOCOL_VERSION) {
            let version =
                version.map_or_else(|| "an unknown version".into(), |v| format!("version {v}"));
            return self.fail(
                format!(
                    "{} speaks Agent Client Protocol {version}; cagents supports version {PROTOCOL_VERSION}.",
                    self.profile.label
                ),
                step,
            );
        }
        self.agent_version = result["agentInfo"]["version"]
            .as_str()
            .filter(|version| version.len() <= 64)
            .map(str::to_owned);
        if self.separate_antigravity_home
            && !self
                .agent_version
                .as_deref()
                .is_some_and(crate::agent::antigravity::supports_account_home)
        {
            return self.fail(
                crate::agent::antigravity::ACCOUNT_HOME_UNSUPPORTED.into(),
                step,
            );
        }
        let capabilities = &result["agentCapabilities"];
        self.images = capabilities["promptCapabilities"]["image"].as_bool();
        self.list_titles = capabilities["sessionCapabilities"]["list"].is_object();
        self.load_session = capabilities["loadSession"].as_bool() == Some(true);
        self.stage = Stage::Opening;
        let cwd = self.cwd.clone();
        match self.resume.clone() {
            Some(id) => {
                if !self.load_session {
                    return self.fail(
                        format!(
                            "This version of {} cannot resume a conversation in cagents.",
                            self.profile.label
                        ),
                        step,
                    );
                }
                self.session = Some(id.clone());
                self.replay = Some(history::Replay::default());
                if !self.resumed_in_place {
                    step.events.push(Event::HistoryLoading(true));
                }
                let (_, frame) = self.request(
                    "session/load",
                    json!({"sessionId": id, "cwd": cwd, "mcpServers": []}),
                    Pending::Open,
                );
                step.writes.push(frame);
            }
            None => {
                let (_, frame) = self.request(
                    "session/new",
                    json!({"cwd": cwd, "mcpServers": []}),
                    Pending::Open,
                );
                step.writes.push(frame);
            }
        }
    }

    pub(super) fn opened(&mut self, result: &Value, step: &mut Step) {
        if self.resume.is_none() {
            let Some(id) = result["sessionId"]
                .as_str()
                .filter(|id| chat::valid_acp_session_id(id))
            else {
                return self.fail(
                    format!("{} did not name its new conversation.", self.profile.label),
                    step,
                );
            };
            self.session = Some(id.to_owned());
        }
        if self.resumed_in_place {
            // The transcript already holds what was replayed.
            self.replay = None;
            self.calls.stop_running();
        }
        if let Some(mut replay) = self.replay.take() {
            // A step the saved conversation left running ended with the
            // process that ran it; it is not running now.
            for (id, content) in self.calls.stop_running() {
                replay.absorb(Event::Item(tool_item(id, content)));
            }
            let (mut items, opening_title, plan) = replay.finish();
            // A replay says no times. Antigravity's own records say when the
            // conversation was last at work, which is when its end came.
            if let Some(last) = items.last_mut() {
                last.at = self.subagents.last_active(self.session_id());
            }
            if let Some(title) = opening_title {
                step.events.push(Event::OpeningTitle(title));
            }
            step.events.push(Event::History {
                items,
                has_earlier: false,
                unfetched: None,
            });
            step.events.extend(plan.map(|steps| Event::Plan { steps }));
            // The transcript store consumes History before it reaches the
            // snapshot. End loading after the replay has been saved.
            step.events.push(Event::HistoryLoading(false));
        }
        self.segment = None;
        step.events.push(Event::Session {
            id: self.session_id().to_owned(),
            title: None,
        });
        if self.resume.is_none() {
            step.events.push(Event::OpeningHistoryComplete);
        }
        self.config.learn(result);
        self.config.retain_models(self.profile.offers_model);
        if self.prefer_loaded_model && self.resume.is_some() && self.config.has_current_model() {
            // The saved model's own effort is bound to it. Keep enforcing
            // the launch's permission mode before any prompt is admitted.
            self.settings
                .retain(|setting| matches!(setting, Setting::Mode(_)));
        }
        self.configuration_changed(step, result["configOptions"].is_array());
        self.stage = Stage::Configuring;
        self.advance_settings(step);
        // Session load replays messages, but an agent may only publish a
        // saved conversation's title in session/list.
        if self.stage != Stage::Failed && self.resume.is_some() {
            self.refresh_title(MAX_SAVED_TITLE_LIST_PAGES, step);
        }
    }

    pub(super) fn permission(&mut self, rpc: &Value, params: &Value, step: &mut Step) {
        let call = &params["toolCall"];
        let call_id = call["toolCallId"].as_str().unwrap_or_default().to_owned();
        let known_parent_call = self.calls.contains(&call_id);
        let live = self.activity.turn_is_busy() && self.replay.is_none();
        let session = self.session.as_deref().filter(|_| self.replay.is_none());
        let child = if self.profile.subagents {
            self.subagents.step(false, call, live, session, None)
        } else {
            None
        };
        let subagent = match child {
            Some(events) => {
                step.events.extend(events);
                let owner = self.subagents.owner(&call_id).map(str::to_owned);
                if owner
                    .as_deref()
                    .is_some_and(|id| self.subagents.is_live(id))
                {
                    self.at_work(&mut step.events);
                }
                owner
            }
            None => {
                if self.profile.subagents {
                    step.events.extend(self.subagents.invoked(call, live));
                }
                if let Some((id, content)) = self.calls.merge(true, call, None) {
                    self.segment = None;
                    step.events.push(Event::Item(tool_item(id, content)));
                }
                self.at_work(&mut step.events);
                None
            }
        };
        const MAX_ANSWERS: usize = 16;
        let mut offered = params["options"].as_array().map_or(0, Vec::len);
        let mut options: Vec<(String, String, String)> = Vec::new();
        // One answer sent twice is one answer. One id for two answers leaves
        // no way to say which was chosen, so none can be offered.
        let mut unclear = false;
        for option in params["options"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|option| {
                Some((
                    option["optionId"].as_str()?.to_owned(),
                    option["name"].as_str().unwrap_or_default().to_owned(),
                    option["kind"].as_str().unwrap_or_default().to_owned(),
                ))
            })
        {
            match options.iter().find(|(id, _, _)| *id == option.0) {
                None => options.push(option),
                Some(same) if *same == option => offered -= 1,
                Some(_) => unclear = true,
            }
        }
        // Among all that are offered: one that isn't listed can still make
        // it unclear which allows the least.
        let (allows, refuses) = (
            narrowest(&options, "allow_once"),
            narrowest(&options, "reject_once"),
        );
        options.truncate(MAX_ANSWERS);
        let listed = |answer: &String| options.iter().any(|(option, _, _)| option == answer);
        let (allows, refuses) = (allows.filter(listed), refuses.filter(listed));
        let background = self.background_request(subagent.as_deref());
        // Explicit Stop takes background requests with it when the
        // profile's session cancellation also stops background work.
        let stopping = self.outcome_pending();
        if unclear
            || options.is_empty()
            || (stopping && (!background || self.profile.cancel_stops_background))
            || self.permissions.len() >= MAX_PERMISSIONS
        {
            step.writes.push(rpc::result(
                rpc,
                json!({"outcome": {"outcome": "cancelled"}}),
            ));
            if unclear && !stopping {
                step.events.push(Event::Error {
                    message: "The agent offered two answers under one name, so its request was \
                              declined."
                        .into(),
                    fatal: false,
                });
            }
            self.declined(&call_id, ToolStatus::Stopped, &mut step.events);
            if background && !self.has_request(&call_id) {
                step.events
                    .extend(self.subagents.settle_request(&call_id, ToolStatus::Stopped));
            }
            return;
        }
        if background {
            step.events.extend(self.subagents.reopen_request(&call_id));
        }
        if live && !call_id.is_empty() && subagent.is_none() && !known_parent_call {
            self.observe_prompt_work(&mut step.events);
        }
        let from_child = subagents::child_of(&call_id).is_some();
        let calls = if from_child {
            // One heard of late may be an earlier turn's.
            self.subagents
                .calls(&call_id)
                .filter(|_| self.subagents.is_matched(&call_id))
        } else {
            Some(&self.calls)
        };
        // One that outlived its turn may have been stopped with it.
        if live
            && !background
            // The person is already asked about this call.
            && !self.has_request(&call_id)
            && !tools::reviewed(params)
            && let Some(once) = &allows
            && self.approves_edits_unasked()
            && calls.is_some_and(|calls| {
                let folder = Path::new(&self.cwd);
                if tools::guarded(params) {
                    calls.only_guarded_in(&call_id, call, folder)
                } else {
                    // Antigravity decides what the conversation itself asks.
                    from_child && calls.only_edits_in(&call_id, call, folder)
                }
            })
        {
            tracing::debug!(call = %call_id, "Approved a file request as the conversation's mode does");
            step.writes.push(rpc::result(
                rpc,
                json!({"outcome": {"outcome": "selected", "optionId": once}}),
            ));
            return;
        }
        self.next_permission += 1;
        let id = format!("acp-permission:{}", self.next_permission);
        let mut actions: Vec<_> = options
            .iter()
            .map(|(option, name, kind)| Choice {
                id: option.clone(),
                label: option_label(name, kind)
                    .map(str::to_owned)
                    .unwrap_or_else(|| {
                        option_line(if name.trim().is_empty() { option } else { name })
                    }),
                description: match kind.as_str() {
                    "allow_once" => chat::ACP_ALLOW_ONCE_DESCRIPTION.into(),
                    "reject_once" => chat::ACP_REJECT_ONCE_DESCRIPTION.into(),
                    // The protocol says only that the agent keeps the
                    // answer. What it covers is the agent's to say in the
                    // option's name.
                    "allow_always" | "reject_always" if option_label(name, kind).is_some() => {
                        format!(
                            "{}. {} doesn\u{2019}t say what this covers or how long it lasts.",
                            chat::ACP_LASTING_DESCRIPTION,
                            self.profile.label
                        )
                    }
                    "allow_always" | "reject_always" => chat::ACP_LASTING_DESCRIPTION.into(),
                    _ => chat::subject::UNKNOWN_ANSWER.into(),
                },
            })
            .collect();
        distinguish_options(&options, &mut actions);
        let calls = self.subagents.calls(&call_id).unwrap_or(&self.calls);
        // A subagent's request says which subagent asks: the agent's own
        // says only what it asks to do.
        let title = match (&subagent, calls.title(&call_id)) {
            (Some(subagent), Some(title)) => format!("{}: {title}", self.subagents.name(subagent)),
            (Some(subagent), None) => format!("{} asks to continue", self.subagents.name(subagent)),
            (None, Some(title)) => title.to_owned(),
            (None, None) => format!("{} asks to continue", self.profile.label),
        };
        let asker = subagent.as_ref().map_or_else(
            || self.profile.label.to_string(),
            |subagent| self.subagents.name(subagent).to_string(),
        );
        let mut subject = chat::Subject {
            allows,
            refuses,
            ..calls.subject(&call_id, &asker, &params["toolCall"])
        };
        subject.also_sent(self.profile.label, unknown_fields(params));
        match offered - options.len() {
            0 => {}
            1 => subject.notes.push(format!(
                "{} offers one more answer, which can\u{2019}t be shown here.",
                self.profile.label
            )),
            more => subject.notes.push(format!(
                "{} offers {more} more answers, which can\u{2019}t be shown here.",
                self.profile.label
            )),
        }
        step.events.push(Event::Request(Request {
            kind: RequestKind::Approval,
            id: id.clone(),
            title,
            description: calls.summary(&call_id, &subject),
            fields: Vec::new(),
            actions,
            subject: Some(Box::new(subject)),
        }));
        self.clear_unshown_answer(&mut step.events);
        step.events.push(Event::Waiting(true));
        if let Some(subagent) = &subagent {
            step.events
                .push(subagents::waiting(subagent.clone(), true, background));
        }
        self.subagents.request_open(&call_id, true);
        self.permissions.insert(
            id,
            Permission {
                rpc: rpc.clone(),
                asks: Asks::Approval(
                    options
                        .into_iter()
                        .map(|(option, _, kind)| (option, kind))
                        .collect(),
                ),
                call: call_id,
                subagent,
                background,
            },
        );
    }

    /// The agent asks the reader to fill in a form, as Antigravity asks its
    /// questions. It is shown as a question card and stays open until the
    /// reader answers, the agent withdraws it, or the turn stops or ends.
    pub(super) fn elicitation(&mut self, rpc: &Value, params: &Value, step: &mut Step) {
        let call = params["toolCallId"].as_str().unwrap_or_default().to_owned();
        let stopping = self.outcome_pending();
        // MCP takes a request that names no mode for a form, as an agent
        // that predates URL elicitation sends it.
        if !matches!(params["mode"].as_str(), Some("form") | None) {
            // Only forms were offered; a link to open is not.
            step.writes.push(rpc::error(
                rpc,
                rpc::INVALID_PARAMS,
                "cagents offers form elicitation only",
            ));
            return;
        }
        let child = self.profile.subagents && subagents::child_of(&call).is_some();
        if self.permissions.len() >= MAX_PERMISSIONS
            || (!self.activity.turn_is_busy() && (!child || self.stage != Stage::Ready))
        {
            step.writes
                .push(rpc::result(rpc, json!({"action": "cancel"})));
            return;
        }
        // A child can ask before its tool call update. Give the question a
        // transcript step so its answer has a place to go.
        if child
            && !self
                .subagents
                .calls(&call)
                .is_some_and(|calls| !calls.needs_question_title(&call))
        {
            let update =
                json!({"toolCallId": call, "title": "Run ask_question", "status": "pending"});
            let questions = self
                .antigravity_records
                .as_ref()
                .zip(self.session.as_deref());
            step.events.extend(
                self.subagents
                    .step(
                        false,
                        &update,
                        self.activity.turn_is_busy(),
                        self.session.as_deref(),
                        questions,
                    )
                    .into_iter()
                    .flatten(),
            );
        }
        let message = params["message"].as_str().unwrap_or_default().trim();
        let (asks, fields, actions, description) =
            match elicitation::form(&params["requestedSchema"], elicitation::Dialect::Acp) {
                Ok((form, fields)) => {
                    let actions = vec![
                        Choice {
                            id: "accept".into(),
                            label: if fields.len() == 1 {
                                "Submit answer"
                            } else {
                                "Submit answers"
                            }
                            .into(),
                            description: String::new(),
                        },
                        Choice {
                            id: "decline".into(),
                            label: if fields.len() == 1 {
                                "Skip question"
                            } else {
                                "Skip questions"
                            }
                            .into(),
                            description: String::new(),
                        },
                    ];
                    let shown = fields.clone();
                    // Antigravity introduces its questions only by counting
                    // them, under a title that already says it asks.
                    let description = if elicitation::counts_questions(message) {
                        String::new()
                    } else {
                        message.to_owned()
                    };
                    (
                        Asks::Form {
                            form: Some(form),
                            fields,
                        },
                        shown,
                        actions,
                        description,
                    )
                }
                // A form that cannot be shown faithfully is still the
                // agent's question: the reader sees it, and can only skip it.
                Err(reason) => {
                    (
                        Asks::Form {
                            form: None,
                            fields: Vec::new(),
                        },
                        Vec::new(),
                        vec![Choice {
                            id: "decline".into(),
                            label: "Skip".into(),
                            description: String::new(),
                        }],
                        format!(
                            "{message}\n\ncagents can't show this form: {reason}. Skip it, or stop the turn and answer in a message."
                        )
                        .trim_start()
                        .to_owned(),
                    )
                }
            };
        let subagent = self.subagents.owner(&call).map(str::to_owned);
        let background = self.background_request(subagent.as_deref());
        let permission = Permission {
            rpc: rpc.clone(),
            asks,
            call,
            subagent,
            background,
        };
        if stopping && (!background || self.profile.cancel_stops_background) {
            step.writes.push(rpc::result(rpc, permission.cancelled()));
            self.unanswered(
                &permission,
                "Stopped before it was answered",
                &mut step.events,
            );
            return;
        }
        if background {
            step.events
                .extend(self.subagents.reopen_request(&permission.call));
        }
        if !background {
            self.at_work(&mut step.events);
        }
        self.next_permission += 1;
        let id = format!("acp-permission:{}", self.next_permission);
        let subagent = &permission.subagent;
        let who = match subagent {
            Some(subagent) => self.subagents.name(subagent).to_string(),
            None => self.profile.label.to_owned(),
        };
        step.events.push(Event::Request(Request {
            kind: RequestKind::Question,
            id: id.clone(),
            title: format!("{who} asks"),
            description,
            fields,
            actions,
            subject: None,
        }));
        self.clear_unshown_answer(&mut step.events);
        step.events.push(Event::Waiting(true));
        if let Some(subagent) = subagent {
            step.events
                .push(subagents::waiting(subagent.clone(), true, background));
        }
        self.subagents.request_open(&permission.call, true);
        self.permissions.insert(id, permission);
    }

    /// Keeps `record`, what became of a form's questions, as the output of
    /// the call that asked them, so the transcript still says so once the
    /// card is gone.
    pub(super) fn record(
        &mut self,
        permission: &Permission,
        record: String,
        events: &mut Vec<Event>,
    ) {
        // A subagent's call is kept with the subagent's own steps.
        let questions = self
            .antigravity_records
            .as_ref()
            .zip(self.session.as_deref());
        if permission.subagent.is_some() {
            events.extend(self.subagents.answered(&permission.call, record, questions));
        } else if let Some((id, content)) = self.calls.answered(&permission.call, record, questions)
        {
            events.push(Event::Item(tool_item(id, content)));
        }
    }

    /// Records a form that went unanswered, saying `why`.
    pub(super) fn unanswered(
        &mut self,
        permission: &Permission,
        why: &str,
        events: &mut Vec<Event>,
    ) {
        if let Some(record) = permission.asks.record(Outcome::Unanswered(why)) {
            self.record(permission, record, events);
        }
    }

    /// Notes that the call `id`, the parent's or a subagent's, will not run:
    /// the reader refused it, or its request was cancelled. A subagent it
    /// would have started never ran either.
    pub(super) fn declined(&mut self, id: &str, status: ToolStatus, events: &mut Vec<Event>) {
        if !self.subagents.declined(id) {
            self.calls.declined(id);
            events.extend(self.subagents.unstarted(id, status));
        }
    }

    pub(super) fn background_request(&self, subagent: Option<&str>) -> bool {
        self.stage == Stage::Ready && subagent.is_some_and(|id| !self.subagents.is_live(id))
    }

    pub(super) fn has_request(&self, call: &str) -> bool {
        self.permissions.values().any(|open| open.call == call)
    }

    /// The subagents of `answered` requests no longer wait, unless another
    /// of theirs is still open.
    pub(super) fn released(
        &mut self,
        answered: impl IntoIterator<Item = Permission>,
        events: &mut Vec<Event>,
    ) {
        let mut asked = BTreeMap::new();
        for permission in answered {
            let Some(subagent) = permission.subagent else {
                continue;
            };
            if !self.has_request(&permission.call) {
                self.subagents.request_open(&permission.call, false);
            }
            asked.insert(subagent, permission.background);
        }
        for (subagent, background) in asked {
            if !self
                .permissions
                .values()
                .any(|open| open.subagent.as_ref() == Some(&subagent))
            {
                events.push(self.subagents.request_released(subagent, background));
            }
        }
    }

    pub(super) fn cancel_requests(&mut self, why: &str, include_background: bool, step: &mut Step) {
        let cancelled: Vec<_> = self
            .permissions
            .extract_if(.., |_, request| include_background || !request.background)
            .collect();
        if cancelled.is_empty() {
            return;
        }
        for (id, permission) in &cancelled {
            step.writes
                .push(rpc::result(&permission.rpc, permission.cancelled()));
            self.unanswered(permission, why, &mut step.events);
            self.settle_background_request(permission, ToolStatus::Stopped, &mut step.events);
            step.events.push(Event::RequestResolved { id: id.clone() });
        }
        self.released(
            cancelled.into_iter().map(|(_, permission)| permission),
            &mut step.events,
        );
        if self.permissions.is_empty() {
            step.events.push(Event::Waiting(false));
        }
    }

    pub(super) fn settle_background_request(
        &mut self,
        permission: &Permission,
        status: ToolStatus,
        events: &mut Vec<Event>,
    ) {
        if permission.background && !self.has_request(&permission.call) {
            events.extend(self.subagents.settle_request(&permission.call, status));
        }
    }

    /// The agent no longer wants an answer to an approval it asked for.
    pub(super) fn withdrawn(&mut self, rpc: &Value, step: &mut Step) {
        let Some(id) = self
            .permissions
            .iter()
            .find(|(_, permission)| permission.rpc == *rpc)
            .map(|(id, _)| id.clone())
        else {
            return;
        };
        let withdrawn = self.permissions.remove(&id);
        if let Some(permission) = &withdrawn {
            self.unanswered(
                permission,
                "Withdrawn before it was answered",
                &mut step.events,
            );
            self.settle_background_request(permission, ToolStatus::Stopped, &mut step.events);
        }
        step.writes
            .push(rpc::error(rpc, rpc::REQUEST_CANCELLED, "Request cancelled"));
        step.events.push(Event::RequestResolved { id });
        self.released(withdrawn, &mut step.events);
        if self.permissions.is_empty() {
            step.events.push(Event::Waiting(false));
        }
    }

    pub(super) fn update(&mut self, params: &Value, step: &mut Step) {
        let update = &params["update"];
        let mut events = Vec::new();
        // What the agent does live, rather than replays, says whether it is
        // at work or waits on its background commands.
        let live = self.activity.turn_is_busy() && self.replay.is_none();
        match update["sessionUpdate"].as_str().unwrap_or_default() {
            kind @ ("user_message_chunk" | "agent_message_chunk" | "agent_thought_chunk") => {
                let role = if kind == "user_message_chunk" {
                    Role::User
                } else {
                    Role::Assistant
                };
                if role == Role::User
                    && self.profile.provider == crate::agent::Provider::Muse
                    && let Some(delivery) = self.muse_subagent_result(update, live, &mut events)
                {
                    self.segment = None;
                    let id = self.item_id();
                    events.push(Event::Item(Item {
                        started_at: None,
                        id,
                        role: Role::User,
                        content: delivery,
                        at: None,
                    }));
                } else {
                    // The reader's own message is shown when it is sent; an agent
                    // that echoes it during the turn would show it twice.
                    if role == Role::User && live {
                        return;
                    }
                    if live {
                        self.went_on();
                        self.at_work(&mut events);
                        // The first words of a model response: one that began
                        // after a steer has read it. Words of the response last
                        // written go on with it and read nothing: a steer joins
                        // the transcript between responses, never inside one.
                        let message = update["messageId"].as_str();
                        let goes_on =
                            message.is_some() && message == self.response_message.as_deref();
                        if !self.responding && !goes_on {
                            self.read_steered(&mut events);
                        }
                        self.responding = true;
                        self.response_message = message.map(str::to_owned);
                        self.generating = true;
                    }
                    let voice = match kind {
                        "agent_thought_chunk" if self.profile.thoughts_narrate => Voice::Narration,
                        "agent_thought_chunk" => Voice::Reasoning,
                        _ => Voice::Message,
                    };
                    self.chunk(role, voice, update, &mut events);
                    if live
                        && events
                            .iter()
                            .any(|event| matches!(event, Event::Item(_) | Event::TextDelta { .. }))
                    {
                        self.observe_prompt_work(&mut step.events);
                    }
                }
            }
            "subagent_result" if self.profile.provider == crate::agent::Provider::Muse => {
                if let Some(delivery) = self.muse_subagent_result(update, live, &mut events) {
                    self.segment = None;
                    let id = self.item_id();
                    events.push(Event::Item(Item {
                        started_at: None,
                        id,
                        role: Role::User,
                        content: delivery,
                        at: None,
                    }));
                }
            }
            "tool_call" | "tool_call_update" => {
                // What a subagent sets, or a turn that began by itself, counts
                // as well. What a reopened conversation repeats of an earlier
                // process ended with that.
                if self.stage == Stage::Ready && self.replay.is_none() && self.profile.tracks_timers
                {
                    self.timers.observe(update, std::time::Instant::now());
                }
                let questions = self
                    .antigravity_records
                    .as_ref()
                    .zip(self.session.as_deref());
                // A subagent's step is its own, not the parent's, though the
                // turn is at work on it.
                let child = if self.profile.subagents {
                    let session = self.session.as_deref().filter(|_| self.replay.is_none());
                    let observe_start =
                        session.is_some() && self.stage == Stage::Ready && !self.outcome_pending();
                    self.subagents
                        .step(observe_start, update, live, session, questions)
                } else {
                    None
                };
                if let Some(child) = child {
                    events.extend(child);
                    if live
                        && update["toolCallId"]
                            .as_str()
                            .and_then(|call| self.subagents.owner(call))
                            .is_some_and(|owner| self.subagents.is_live(owner))
                    {
                        self.at_work(&mut events);
                    }
                } else {
                    // Only an actual new parent call can establish this
                    // turn. Earlier calls and child work can continue here.
                    let new_parent_call = live
                        && update["sessionUpdate"] == "tool_call"
                        && update["toolCallId"]
                            .as_str()
                            .is_some_and(|id| !id.is_empty() && !self.calls.contains(id));
                    if self.profile.subagents {
                        if new_parent_call {
                            // It may give a finished subagent more work.
                            self.subagents.stir();
                        }
                        events.extend(self.subagents.invoked(update, live));
                    }
                    // A response that wrote nothing, and whose usage was not
                    // taken for its own, still began: its call shows it, after
                    // what it read.
                    if live && new_parent_call && self.generating && !self.responding {
                        self.read_steered(&mut events);
                    }
                    let questions = self
                        .antigravity_records
                        .as_ref()
                        .zip(self.session.as_deref());
                    let waited = self.calls.foreground_live();
                    if let Some((id, mut content)) = self.calls.merge(true, update, questions) {
                        self.segment = None;
                        if self.profile.subagents {
                            self.subagents
                                .address(self.session.as_deref(), &mut content);
                        }
                        events.push(Event::Item(tool_item(id, content)));
                    }
                    // Antigravity runs the calls a model response made once
                    // the response has ended, and begins the next response
                    // once those it waits on finish, though that may not
                    // show for a while. Words after the call belong to the
                    // next response, whatever ID they carry.
                    if live && new_parent_call {
                        self.response_ended();
                        self.response_message = None;
                    }
                    if live && (waited || new_parent_call) && !self.calls.foreground_live() {
                        self.generating = true;
                    }
                    if new_parent_call {
                        self.observe_prompt_work(&mut step.events);
                    }
                    // A background command's own progress is not the agent
                    // at work; its end, or any other step, is.
                    if live && (waited || new_parent_call || !self.calls.only_background_live()) {
                        self.at_work(&mut events);
                    }
                }
            }
            "plan" => events.push(Event::Plan {
                steps: update["entries"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .take(MAX_PLAN_STEPS)
                    .filter_map(|entry| {
                        Some(PlanStep {
                            text: entry["content"].as_str()?.to_owned(),
                            status: match entry["status"].as_str() {
                                Some("in_progress") => PlanState::Active,
                                Some("completed") => PlanState::Done,
                                _ => PlanState::Pending,
                            },
                        })
                    })
                    .collect(),
            }),
            "available_commands_update" => {
                let skills;
                (self.commands, skills) =
                    catalog(self.profile.commands, &update["availableCommands"]);
                events.push(Event::Commands(self.commands.clone()));
                events.push(Event::Skills(skills));
                if self.stage == Stage::Ready {
                    events.push(self.capabilities());
                }
            }
            "current_mode_update" => {
                if let Some(mode) = update["currentModeId"].as_str() {
                    self.config.mode_changed(mode);
                    let mode = self.shown_mode(mode);
                    events.push(Event::PermissionMode(Some(mode.clone())));
                    self.save_antigravity_mode(&mode, step);
                }
            }
            "config_option_update" => {
                if let Some(options) = update["configOptions"].as_array() {
                    self.config.learn_options(options);
                    self.config.retain_models(self.profile.offers_model);
                    let mut changed = Step::default();
                    self.configuration_changed(&mut changed, true);
                    self.save_current_antigravity_mode(&mut changed);
                    events.extend(changed.events);
                }
            }
            "session_info_update" => {
                if let Some(title) = title_text(&update["title"]) {
                    // An agent that publishes title changes live needs no
                    // listing, and an outstanding list may be older.
                    self.list_titles = false;
                    self.discard_title_request();
                    self.set_title(title, &mut events);
                }
            }
            "usage_update" => {
                if let (Some(used), Some(size)) = (update["used"].as_u64(), update["size"].as_u64())
                {
                    self.usage.context_tokens = used;
                    self.usage.context_limit = size;
                    if update["cost"]["currency"] == "USD"
                        && let Some(amount) = update["cost"]["amount"]
                            .as_f64()
                            .filter(|amount| amount.is_finite() && *amount >= 0.0)
                    {
                        self.usage.cost_microusd = Some((amount * 1_000_000.0) as u64);
                    }
                    events.push(Event::Usage(self.usage.clone()));
                }
                // A model response ended: what it left running runs on in
                // the background, and may be all the turn waits for.
                if live {
                    // Commands the agent went on from run in the background:
                    // a response began as it stopped waiting on them.
                    let waited = self.calls.foreground_live();
                    self.went_on();
                    let began = self.generating || (waited && !self.calls.foreground_live());
                    // Subagents working while the agent waits on no call of
                    // its own, and has written nothing since, may report
                    // their usage here: it is not known whether Antigravity
                    // sends theirs on the parent's session. That says
                    // nothing of the parent's response.
                    let child_may_report = self.subagents.working() && !waited && !self.responding;
                    if !child_may_report {
                        // One that wrote nothing, only calling tools, began
                        // after a steer sent while none was under way, and
                        // read it. Usage while the agent waits on its tools,
                        // such as a subagent's, says nothing of a response.
                        if began && !self.responding {
                            self.read_steered(&mut events);
                        }
                        self.response_ended();
                    }
                    self.awaits_background(&mut events);
                }
            }
            // A kind from a later protocol revision, or an agent's own
            // extension, says nothing this client can show.
            _ => {}
        }
        match &mut self.replay {
            // A replay into a transcript that already shows it adds only
            // what the session says of itself now.
            Some(_) if self.resumed_in_place => step.events.extend(
                events
                    .into_iter()
                    .filter(|event| matches!(event, Event::Commands(_) | Event::Session { .. })),
            ),
            Some(replay) => step
                .events
                .extend(events.into_iter().filter_map(|event| replay.absorb(event))),
            None => step.events.extend(events),
        }
    }

    pub(super) fn chunk(
        &mut self,
        role: Role,
        voice: Voice,
        update: &Value,
        events: &mut Vec<Event>,
    ) {
        let content = &update["content"];
        // What an agent added to the reader's message for its model alone isn't
        // theirs. OpenCode puts the text of an attached file there, after the
        // call that would have read it.
        if role == Role::User
            && let Some(audience) = content["annotations"]["audience"].as_array()
            && !audience.is_empty()
            && !audience.iter().any(|reader| reader == "user")
        {
            return;
        }
        // A file the reader sent reads as that file, as an image does, also
        // when the agent was given what it says.
        let file = match content["type"].as_str() {
            Some("resource_link") => content["uri"].as_str(),
            Some("resource") => content["resource"]["uri"].as_str(),
            _ => None,
        };
        if role == Role::User
            && let Some(path) = file
                .and_then(prompt::uri_path)
                .filter(|path| path.starts_with('/'))
        {
            let id = self.item_id();
            events.push(Event::Item(super::super::file_references::item(
                id, path, None,
            )));
            return;
        }
        let delta = match content["type"].as_str() {
            Some("text") => content["text"].as_str().map(str::to_owned),
            Some(kind @ ("resource" | "resource_link")) => {
                let said = if kind == "resource" {
                    content["resource"]["text"].as_str().map(str::to_owned)
                } else {
                    content["uri"]
                        .as_str()
                        .map(|uri| prompt::uri_path(uri).unwrap_or_else(|| uri.to_owned()))
                };
                if role == Role::User {
                    // It isn't the reader's words, though it is in the middle
                    // of their message.
                    said.as_deref()
                        .and_then(chat::quotation::words)
                        .map(|text| format!("\n\n{text}\n\n"))
                } else {
                    said
                }
            }
            Some("image") => {
                let (Some(mime), Some(data)) =
                    (content["mimeType"].as_str(), content["data"].as_str())
                else {
                    return;
                };
                let path = format!("data:{mime};base64,{data}");
                if path.len() > chat::MAX_INLINE_IMAGE_URL_BYTES || !mime.starts_with("image/") {
                    return;
                }
                // An image interrupts an agent's text, but belongs to the
                // reader's message it came with.
                if role != Role::User {
                    self.segment = None;
                }
                let id = self.item_id();
                events.push(Event::Item(Item {
                    started_at: None,
                    id,
                    role,
                    content: ItemContent::Image {
                        path,
                        description: "Image".into(),
                        reference: None,
                        steered: false,
                    },
                    at: None,
                }));
                return;
            }
            _ => None,
        };
        let Some(delta) = delta.filter(|delta| !delta.is_empty()) else {
            return;
        };
        let message = update["messageId"].as_str().map(str::to_owned);
        let continues = self.segment.as_ref().is_some_and(|segment| {
            segment.role == role
                && segment.voice == voice
                && (message.is_none() || segment.message == message)
        });
        if continues
            && role == Role::User
            && message.is_none()
            && let Some(replay) = &mut self.replay
        {
            replay.may_begin_message();
        }
        if !continues {
            let base = message.as_ref().map(|message| {
                format!(
                    "acp-{}:{message}",
                    match (role, voice) {
                        (Role::User, _) => "user",
                        (_, Voice::Reasoning | Voice::Narration) => "thought",
                        _ => "message",
                    }
                )
            });
            let id = match base {
                Some(base)
                    if self.segment_ids.len() < MAX_SEGMENT_IDS
                        || self.segment_ids.contains_key(&base) =>
                {
                    let opened = self.segment_ids.entry(base.clone()).or_default();
                    *opened += 1;
                    match *opened {
                        1 => base,
                        n => format!("{base}:{n}"),
                    }
                }
                // Past the bound, a message is told apart by its order alone.
                _ => self.item_id(),
            };
            self.segment = Some(Segment {
                role,
                voice,
                message,
                id,
            });
        }
        let id = self
            .segment
            .as_ref()
            .map(|segment| segment.id.clone())
            .unwrap_or_default();
        // ACP never closes a message with a whole item. The first chunk
        // opens it as one, so the transcript holds an authoritative start
        // that later chunks extend and Copy can read; a bare delta with no
        // such start is only a suffix the store won't offer to copy. The
        // reader's own message stays a delta stream for history replay.
        // A delta carries no phase, so the opening item is also what says
        // narration is narration, live and replayed alike.
        events.push(if continues || role == Role::User {
            Event::TextDelta {
                id,
                role,
                thinking: voice == Voice::Reasoning,
                delta,
            }
        } else {
            Event::Item(Item {
                id,
                role,
                content: ItemContent::Text {
                    text: delta,
                    thinking: voice == Voice::Reasoning,
                    phase: match voice {
                        Voice::Narration => chat::Phase::Commentary,
                        Voice::Message | Voice::Reasoning => chat::Phase::Final,
                    },
                },
                started_at: None,
                at: None,
            })
        });
    }

    /// Recognizes a pushed Muse `subagent_result` event or `<subagent_result>`
    /// envelope, correlates its sender with any tracked subagent row, and
    /// settles that subagent when delivered live.
    fn muse_subagent_result(
        &mut self,
        update: &Value,
        live: bool,
        events: &mut Vec<Event>,
    ) -> Option<ItemContent> {
        let text = update["content"]["text"]
            .as_str()
            .or_else(|| update["result"].as_str())
            .or_else(|| update["text"].as_str())
            .unwrap_or_default();
        let meta = if update["_meta"].is_object() {
            Some(&update["_meta"])
        } else if update["source"].is_string() || update["sessionUpdate"] == "subagent_result" {
            Some(update)
        } else {
            None
        };
        let mut delivery = crate::agent::muse::subagent_result_delivery(text, meta)?;
        if self.profile.subagents
            && let ItemContent::Delivery { sender, .. } = &mut delivery
            && !sender.is_empty()
        {
            let (listed, settled) = self.subagents.report_delivered(sender, live);
            if let Some(listed) = listed {
                *sender = listed;
            }
            events.extend(settled);
        }
        Some(delivery)
    }
}

/// What a permission request carries that the protocol doesn't name, as lines
/// to read: beside its call, in the call, or in an answer it offers. `_meta`
/// is the protocol's own place for what a client may ignore.
fn unknown_fields(params: &Value) -> String {
    fn beyond(value: &Value, known: &[&str]) -> serde_json::Map<String, Value> {
        value
            .as_object()
            .into_iter()
            .flatten()
            .filter(|(key, value)| {
                !value.is_null() && *key != "_meta" && !known.contains(&key.as_str())
            })
            .map(|(key, value)| (key.clone(), value.clone()))
            .collect()
    }
    let mut unknown = beyond(params, &["sessionId", "toolCall", "options"]);
    let mut call = beyond(
        &params["toolCall"],
        &[
            "sessionUpdate",
            "toolCallId",
            "title",
            "name",
            "kind",
            "status",
            "content",
            "locations",
            "rawInput",
            "rawOutput",
        ],
    );
    // Antigravity sends a call's input under both names.
    if call.get("args") == Some(&params["toolCall"]["rawInput"]) {
        call.remove("args");
    }
    if !call.is_empty() {
        unknown.insert("toolCall".into(), Value::Object(call));
    }
    // Each part of a list that has more than is read of it, by the field that
    // tells it apart.
    let mut parts =
        |list: &Value, name: &str, by: &str, known: &dyn Fn(&Value) -> &'static [&'static str]| {
            let parts: Vec<_> = list
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(|part| {
                    let mut terms = beyond(part, known(part));
                    if terms.is_empty() {
                        return None;
                    }
                    terms.insert(by.into(), part[by].clone());
                    Some(Value::Object(terms))
                })
                .collect();
            if !parts.is_empty() {
                unknown.insert(name.into(), Value::Array(parts));
            }
        };
    parts(&params["options"], "options", "name", &|_| {
        &["optionId", "name", "kind"]
    });
    let call = &params["toolCall"];
    parts(&call["locations"], "locations", "path", &|_| {
        &["path", "line"]
    });
    parts(&call["content"], "content", "type", &|block| {
        match block["type"].as_str() {
            Some("diff") => &["type", "path", "oldText", "newText"],
            Some("content") => &["type", "content"],
            // Its request says that it can't be shown.
            _ => &["type"],
        }
    });
    if unknown.is_empty() {
        String::new()
    } else {
        crate::chat::readable::value(&Value::Object(unknown))
    }
}

const OPTION_KINDS: [&str; 4] = ["allow_once", "reject_once", "allow_always", "reject_always"];

/// The option of `kind` that answers this request and nothing more, out of
/// each option's ID, name and kind. An agent may offer several of a kind,
/// apart only by their names: then it is the one plainly named, since the
/// others may cover more. One named as another kind of answer is none.
fn narrowest(options: &[(String, String, String)], kind: &str) -> Option<String> {
    let mut of_kind = options.iter().filter(|(_, _, of)| of == kind);
    let named = |(_, name, _): &&(String, String, String)| option_label(name, kind).is_some();
    let one = match of_kind.clone().find(named) {
        Some(plain) => plain,
        None => of_kind.next().filter(|_| of_kind.next().is_none())?,
    };
    let (id, name, _) = one;
    // Joining lines may reveal a contrary name, but must never promote
    // an option over another of the same kind.
    let name = option_line(name);
    let otherwise = !name.is_empty()
        && OPTION_KINDS
            .iter()
            .any(|other| *other != kind && option_label(&name, other).is_some());
    (!otherwise).then(|| id.clone())
}

/// Let the card wrap an agent's label to the space it has. Keep spaces
/// inside a line, which can be part of a quoted command. The original name
/// and ID still decide whether two offers are the same and which is plain.
fn option_line(name: &str) -> String {
    name.split(['\r', '\n', '\u{85}', '\u{2028}', '\u{2029}'])
        .map(str::trim)
        .filter(|line| !line.is_empty())
        .collect::<Vec<_>>()
        .join(" ")
}

/// Joining lines or naming a plain answer can leave two buttons saying the
/// same thing. Say what each does, keeping any scope the agent named. The
/// original options still decide which ID is offered and which one leads.
fn distinguish_options(options: &[(String, String, String)], actions: &mut [Choice]) {
    let names: Vec<_> = actions
        .iter()
        .map(|choice| option_words(&choice.label))
        .collect();
    for (index, (_, _, kind)) in options.iter().enumerate() {
        let (earlier, rest) = actions.split_at_mut(index);
        let label = &mut rest[0].label;
        if names
            .iter()
            .filter(|name| **name == names[index])
            .nth(1)
            .is_some()
            && let Some(does) = option_label("", kind)
        {
            *label = if OPTION_KINDS
                .iter()
                .any(|kind| option_label(label, kind).is_some())
            {
                does.into()
            } else {
                format!("{does} · {label}")
            };
        }
        // Two IDs of the same kind can still carry the same name.
        if earlier.iter().any(|choice| choice.label == *label) {
            let original = std::mem::take(label);
            for number in 2.. {
                *label = format!("{original} ({number})");
                if earlier.iter().all(|choice| choice.label != *label) {
                    break;
                }
            }
        }
    }
}

fn option_words(name: &str) -> String {
    name.trim().trim_end_matches(['.', '!']).to_lowercase()
}

/// What an option is called when its own name says no more than its kind
/// does. Agents name the same answer Allow, Approve or Yes, and Reject,
/// Decline or No; it reads the same whoever asks. A name that says more,
/// such as what a lasting answer covers, is the agent's to keep.
fn option_label(name: &str, kind: &str) -> Option<&'static str> {
    let name = option_words(name);
    let (label, bare): (_, &[&str]) = match kind {
        "allow_once" => (
            "Allow once",
            &[
                "",
                "allow",
                "allow once",
                "approve",
                "accept",
                "yes",
                "ok",
                "proceed",
            ],
        ),
        "reject_once" => (
            "Deny",
            &[
                "",
                "reject",
                "reject once",
                "deny",
                "deny once",
                "decline",
                "no",
            ],
        ),
        "allow_always" => (
            chat::ALLOW_AND_REMEMBER,
            &[
                "",
                "always",
                "always allow",
                "allow always",
                "always approve",
                "always accept",
            ],
        ),
        "reject_always" => (
            chat::DENY_AND_REMEMBER,
            &[
                "",
                "never",
                "always reject",
                "reject always",
                "always deny",
                "deny always",
                "never allow",
            ],
        ),
        _ => return None,
    };
    bare.contains(&name.as_str()).then_some(label)
}

#[cfg(test)]
mod option_tests {
    use super::*;

    #[test]
    fn an_option_keeps_its_name_only_when_that_says_more_than_its_kind() {
        assert_eq!(option_label("Approve", "allow_once"), Some("Allow once"));
        assert_eq!(option_label("Reject", "reject_once"), Some("Deny"));
        assert_eq!(
            option_label("Allow Always", "allow_always"),
            Some("Always allow")
        );
        assert_eq!(option_label("Allow for this session", "allow_always"), None);
        // A name is never replaced by one that says the opposite of its kind.
        assert_eq!(option_label("Allow", "reject_once"), None);
        assert_eq!(option_label("Reject", "allow_once"), None);
        assert_eq!(option_label("Allow", "unknown"), None);
    }

    #[test]
    fn the_end_of_an_agents_option_stays_on_its_label() {
        assert_eq!(
            option_line("Always\r\n  allow\n\n “git  status”\u{2028}except\u{2029}here"),
            "Always allow “git  status” except here"
        );
    }

    /// The narrowest yes is what the card leads with, so it is never one
    /// whose name says no, or says that it lasts.
    #[test]
    fn an_answer_is_the_narrowest_only_when_its_name_agrees() {
        let of = |options: &[(&str, &str, &str)]| {
            let options: Vec<_> = options
                .iter()
                .map(|(id, name, kind)| (id.to_string(), name.to_string(), kind.to_string()))
                .collect();
            narrowest(&options, "allow_once")
        };
        assert_eq!(of(&[("a", "Allow", "allow_once")]).as_deref(), Some("a"));
        assert_eq!(of(&[("a", "Run it", "allow_once")]).as_deref(), Some("a"));
        for contrary in ["Reject", "Always allow", "Never", "Always\nallow"] {
            assert_eq!(of(&[("a", contrary, "allow_once")]), None, "{contrary}");
        }
        let no = [("refuse".into(), "Allow\nonce".into(), "reject_once".into())];
        assert_eq!(narrowest(&no, "reject_once"), None);
        // Of several, the plainly named one; of several others, none.
        let wide = ("wide", "Yes, and allow all edits", "allow_once");
        let plain = ("plain", "Yes", "allow_once");
        assert_eq!(of(&[wide, plain]).as_deref(), Some("plain"));
        assert_eq!(of(&[wide, ("b", "Allow\nonce", "allow_once")]), None);
        assert_eq!(of(&[wide, ("b", "Yes, in /tmp", "allow_once")]), None);
    }
}
