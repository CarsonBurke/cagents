//! Pure snapshot event projection, turn outcome tracking, and subagent history trimming.

use super::*;

pub(super) fn recover_login_error(
    error: &mut Option<String>,
    pending: &mut Option<String>,
    event: &Event,
) {
    match event {
        Event::LoginVerificationFailed { failure, detail } => {
            if pending.as_ref() == Some(failure) && error.as_ref() == Some(failure) {
                *error = Some(super::super::sign_in_verification_failure(failure, detail));
                *pending = None;
            }
        }
        Event::LoginRecovered { failure } => {
            if pending.as_ref() == Some(failure) && error.as_ref() == Some(failure) {
                *error = None;
            }
            *pending = None;
        }
        // Even an identical later error is a new failure and invalidates the
        // old proof. No unrelated transcript/cache error or turn is cleared.
        Event::Error { .. }
        | Event::HistoryError(_)
        | Event::Reset { .. }
        | Event::Exited { .. }
        | Event::TurnStarted
        | Event::Request(_)
        | Event::Waiting(true)
        | Event::Status { busy: true, .. } => *pending = None,
        _ => {}
    }
}

pub(super) fn recover_history_error(
    error: &mut Option<String>,
    history_error: &mut Option<String>,
    event: &Event,
) {
    match event {
        // A provider accepting a new turn recovers the preceding operation's
        // error. A failed history page has its own recovery contract.
        Event::TurnStarted if history_error.is_none() => *error = None,
        Event::HistoryError(message) => *history_error = Some(message.clone()),
        Event::HistoryRecovered => {
            if history_error
                .take()
                .as_ref()
                .is_some_and(|previous| error.as_ref() == Some(previous))
            {
                *error = None;
            }
        }
        Event::Error { .. } | Event::Reset { .. } | Event::Exited { .. } => *history_error = None,
        _ => {}
    }
}

/// Protocol regressions project through the same reducer as a resident actor.
#[cfg(test)]
pub(crate) fn project_events_for_test(state: &mut Snapshot, events: Vec<Event>) {
    let mut indices = state
        .items
        .iter()
        .enumerate()
        .map(|(index, item)| (item.id.clone(), index))
        .collect();
    let mut retired = Retired::default();
    for event in events {
        apply_projected_event(state, &mut indices, &mut retired, event, false);
    }
}

/// Notes that the current turn ended, where the provider confirmed that it
/// had started. One it never confirmed may not have been a turn at all.
pub(super) fn end_confirmed_turn(state: &mut Snapshot) {
    if std::mem::take(&mut state.turn_confirmed) {
        state.ended_turn = Some(crate::chat::EndedTurn {
            turn: state.turn_generation,
            generation: state.generation,
        });
    }
}

pub(super) fn begin_turn_outcome(state: &mut Snapshot) {
    state.parent_turn_active = true;
    state.turn_confirmed = false;
    state.finished_at = None;
    state.turn_outcome = None;
    state.turn_awaits_outcome = true;
    state.reader_stop_accepted = false;
    state.unknown_turn_stopped_by_reader = false;
    say_turn_outcome(state);
}

/// Keeps how the parent's last turn ended, where a started turn is still
/// waiting to say so, and says it at once where the conversation is already
/// at rest. A message withdrawn before its turn started, or a second account
/// of a turn already settled, changes nothing. Whether `detail` changed.
pub(super) fn record_turn_outcome(
    state: &mut Snapshot,
    outcome: crate::notifications::Kind,
) -> bool {
    if !std::mem::take(&mut state.turn_awaits_outcome) {
        return false;
    }
    state.turn_outcome = Some(outcome);
    state.unknown_turn_stopped_by_reader = std::mem::take(&mut state.reader_stop_accepted)
        && outcome == crate::notifications::Kind::Interrupted;
    say_turn_outcome(state)
}

/// Sets `detail` from what the provider last said and how the last turn
/// ended. At rest, a turn that failed, was stopped or was left without an
/// outcome says so in the words every client reads, whatever the provider
/// calls its idle state: OMP and the ACP agents say "Ready" after any turn,
/// and Claude "Claude turn complete" after one that ended in an error.
/// Otherwise the provider's own words stand.
/// Whether `detail` changed.
pub(super) fn say_turn_outcome(state: &mut Snapshot) -> bool {
    use crate::notifications::Kind;
    let said = match state.turn_outcome {
        _ if state.busy => None,
        Some(Kind::Interrupted) => Some(super::super::TURN_OUTCOME_UNKNOWN),
        Some(Kind::Cancelled) => Some(super::super::TURN_INTERRUPTED),
        Some(Kind::Failed) => Some(super::super::TURN_FAILED),
        _ => None,
    };
    let detail = match (said, &state.provider_detail) {
        (Some(said), _) => said,
        (None, Some(provider)) => provider.as_str(),
        (None, None) => return false,
    };
    if state.detail == detail {
        return false;
    }
    state.detail = detail.to_owned();
    true
}

#[cfg(test)]
pub(super) fn apply_event(
    state: &mut Snapshot,
    indices: &mut BTreeMap<String, usize>,
    event: Event,
) {
    apply_projected_event(state, indices, &mut Retired::default(), event, false);
}

/// Finished subagents trimmed from the snapshot, kept without their
/// transcripts, so that a late frame from one lists it again as it was,
/// named and finished, rather than as a new nameless row that looks at work.
#[derive(Default)]
pub(super) struct Retired {
    rows: std::collections::HashMap<String, Subagent>,
    order: VecDeque<String>,
}

impl Retired {
    pub(super) const LIMIT: usize = 256;

    fn insert(&mut self, mut agent: Subagent) {
        compact(&mut agent);
        let id = agent.id.clone();
        if self.rows.insert(id.clone(), agent).is_some() {
            self.order.retain(|retired| *retired != id);
        } else if self.order.len() == Self::LIMIT
            && let Some(oldest) = self.order.pop_front()
        {
            self.rows.remove(&oldest);
        }
        self.order.push_back(id);
    }

    fn take(&mut self, id: &str) -> Option<Subagent> {
        let agent = self.rows.remove(id)?;
        self.order.retain(|retired| retired != id);
        Some(agent)
    }

    fn clear(&mut self) {
        self.rows.clear();
        self.order.clear();
    }
}

pub(super) fn apply_projected_event(
    state: &mut Snapshot,
    indices: &mut BTreeMap<String, usize>,
    retired: &mut Retired,
    event: Event,
    preview_observed: bool,
) {
    // Frame events have already reached the resident preview before Store.
    // Do not consume a restored start boundary or append a delta twice.
    if !preview_observed {
        Arc::make_mut(&mut state.notification_preview).observe(&event);
    }
    // A trimmed subagent heard from again is listed as it was, and what it
    // says next joins it.
    let heard = match &event {
        Event::Subagent { id, .. }
        | Event::SubagentItem { id, .. }
        | Event::SubagentHistory { id, .. }
        | Event::SubagentTextDelta { id, .. }
        | Event::SubagentOutputDelta { id, .. } => Some(id),
        Event::SubagentMerged { into, .. } => Some(into),
        Event::SubagentRetired { id } => {
            retired.take(id);
            None
        }
        _ => None,
    };
    if let Some(agent) = heard.and_then(|id| retired.take(id)) {
        state.subagents.push(agent);
    }
    let mut child_copy_update = child_text_copy::prepare(state, &event);
    let latest_history = matches!(&event, Event::LatestHistory { .. });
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
    );
    match event {
        Event::OutputDelta { id, offset, delta } => {
            if let Some(&index) = indices.get(&id) {
                let item = Arc::make_mut(&mut state.items[index]);
                let body = match &mut item.content {
                    ItemContent::Command { output, .. } | ItemContent::Tool { output, .. } => {
                        Some(output)
                    }
                    _ => None,
                };
                if let Some(body) = body.filter(|body| body.len() == offset) {
                    body.push_str(&delta);
                    let at = observed_at();
                    item.grew(at, at);
                }
            }
        }
        Event::TurnStarted => {
            state.prompt_suggestion = None;
            state.turn_generation = state.turn_generation.wrapping_add(1);
            begin_turn_outcome(state);
        }
        Event::TurnAdopted => {
            begin_turn_outcome(state);
        }
        Event::TurnSettled => {
            state.parent_turn_active = false;
            end_confirmed_turn(state);
        }
        Event::TurnFinished { outcome, .. } => {
            state.parent_turn_active = false;
            record_turn_outcome(state, outcome);
        }
        Event::ReaderStopAccepted => {
            if state.turn_awaits_outcome {
                state.reader_stop_accepted = true;
            }
        }
        Event::UnknownTurnRestored(outcome) => {
            if !state.turn_awaits_outcome
                && state.turn_outcome.is_none()
                && state.finished_at.is_none()
            {
                state.turn_outcome = Some(crate::notifications::Kind::Interrupted);
                state.finished_at = Some(outcome.finished_at);
                state.unknown_turn_stopped_by_reader = outcome.stopped_by_reader;
                say_turn_outcome(state);
            }
        }
        Event::TurnStartConfirmed => state.turn_confirmed = true,
        Event::Execution { .. } | Event::ToolInputDelta { .. } => {}
        Event::ItemsRemoved { ids } => {
            let removed: std::collections::BTreeSet<_> = ids.into_iter().collect();
            state.items.retain(|item| !removed.contains(&item.id));
            indices.clear();
            indices.extend(
                state
                    .items
                    .iter()
                    .enumerate()
                    .map(|(index, item)| (item.id.clone(), index)),
            );
        }
        Event::QueueChanged(messages) => state.queued_messages = messages,
        Event::SendNow(send_now) => state.send_now = send_now,
        Event::QueueRemoval(removal) => {
            state.queue_removals.push(removal);
            let excess = state
                .queue_removals
                .len()
                .saturating_sub(crate::chat::QueueRemoval::LIMIT);
            state.queue_removals.drain(..excess);
        }
        Event::HistoryLoading(loading) => state.history_loading = loading,
        Event::LatestHistoryStarted => state.history_loading = true,
        Event::HistoryError(message) => state.error = Some(message),
        Event::HistoryRecovered => {}
        Event::InterruptMode(mode) => state.interrupt_mode = Some(mode),
        Event::BranchPoints(points) => state.branch_points = points,
        Event::ForkMade(fork) => state.fork_made = Some(fork),
        Event::Forked(id) => state.forked = Some(id),
        Event::Reset { reason } => {
            state.parent_turn_active = false;
            state.turn_confirmed = false;
            state.finished_at = None;
            state.turn_outcome = None;
            state.turn_awaits_outcome = false;
            state.reader_stop_accepted = false;
            state.unknown_turn_stopped_by_reader = false;
            state.provider_detail = Some(reason.clone());
            state.prompt_suggestion = None;
            state.branch_points.clear();
            state.forked = None;
            state.fork_made = None;
            state.interrupt_mode = None;
            state.queued_messages.clear();
            state.queue_removals.clear();
            state.send_now = None;
            state.items.clear();
            state.subagents.clear();
            indices.clear();
            retired.clear();
            state.requests.clear();
            // Where the conversation compacts is the session's setting, not
            // the cleared conversation's.
            state.usage = crate::chat::Usage {
                compact_limit: state.usage.compact_limit,
                ..Default::default()
            };
            state.session_id = None;
            state.title = None;
            state.provider_title_cleared = false;
            state.opening_title = None;
            state.has_earlier = false;
            state.has_later = false;
            state.history = Default::default();
            state.history_loading = false;
            state.detail = reason;
            state.busy = false;
            state.waiting = false;
            state.error = None;
            state.read_only_reason = None;
            state.plan.clear();
            state.plan_turn = None;
            state.permission_mode = None;
            state.next_permission_mode = None;
            state.granted_access = None;
            state.refused_permission_mode = None;
            state.left_to_do = None;
            state.permissions = None;
            state.permission_denials.clear();
        }
        Event::Session { id, title } => {
            if state.session_id.as_deref() != Some(id.as_str()) {
                state.prompt_suggestion = None;
                if state.session_id.is_some() {
                    state.opening_title = None;
                }
                state.title = title;
                state.provider_title_cleared = false;
            } else if title.is_some() {
                // Identity-only frames carry no new naming information.
                state.title = title;
                state.provider_title_cleared = false;
            }
            state.session_id = Some(id);
        }
        Event::ProviderTitleCleared { id } => {
            if state.session_id.as_ref() == Some(&id) {
                state.title = None;
                state.provider_title_cleared = true;
            }
        }
        Event::OpeningTitle(title) => state.opening_title = Some(title),
        Event::OpeningHistoryComplete => {}
        Event::Plan { steps } => {
            if steps.is_empty() {
                state.plan.clear();
                state.plan_turn = None;
            } else if state.plan != steps {
                state.plan = steps;
                state.plan_turn = Some(state.turn_generation);
            }
        }
        // About the account rather than the conversation: `step` forwards it
        // to the surfaces before the store, so it never reaches a snapshot.
        Event::AccountUsage(_)
        | Event::AgentAddress(_)
        | Event::PromptCache(_)
        | Event::SideAnswer(_)
        | Event::LoginRecovered { .. }
        | Event::LoginVerificationFailed { .. } => {}
        Event::Capabilities(value) => state.capabilities = value,
        Event::PermissionMode(mode) => {
            // The one it stays in says nothing of the one it refused.
            if mode != state.permission_mode {
                state.refused_permission_mode = None;
            }
            state.permission_mode = mode;
        }
        Event::NextPermissionMode(mode) => {
            if mode.is_some() {
                state.refused_permission_mode = None;
            }
            state.next_permission_mode = mode;
        }
        Event::GrantedAccess(access) => state.granted_access = access,
        Event::PermissionModeRefused(mode) => state.refused_permission_mode = Some(mode),
        Event::LeftToDo(left) => state.left_to_do = Some(left),
        Event::PermissionSettings(settings) => state.permissions = Some(settings),
        Event::PermissionDenied(mut denial) => {
            if let Some(previous) = state
                .permission_denials
                .iter_mut()
                .find(|old| old.tool_use_id == denial.tool_use_id)
            {
                if denial.tool_input.is_none() {
                    denial.tool_input = previous.tool_input.take();
                }
                if denial.reason.is_empty() {
                    denial.reason = std::mem::take(&mut previous.reason);
                }
                if denial.reason_type.is_none() {
                    denial.reason_type = previous.reason_type.take();
                }
                if denial.agent_id.is_none() {
                    denial.agent_id = previous.agent_id.take();
                }
                *previous = denial;
            } else {
                if state.permission_denials.len() >= super::super::PermissionDenial::LIMIT {
                    state.permission_denials.remove(0);
                }
                state.permission_denials.push(denial);
            }
        }
        Event::PermissionDenialDismissed { tool_use_id } => state
            .permission_denials
            .retain(|denial| denial.tool_use_id != tool_use_id),
        Event::Models {
            models,
            selected,
            reasoning,
            acp_reasoning_observed,
        } => {
            if !models.is_empty() {
                state.reasoning_observed_at = acp_reasoning_observed.map(|observed| {
                    let mut stamps = state.reasoning_observed_at.take().unwrap_or_default();
                    let stamps_mut = Arc::make_mut(&mut stamps);
                    stamps_mut.retain(|id, _| models.iter().any(|model| &model.id == id));
                    if let Some(now) = observed_at() {
                        stamps_mut.extend(observed.into_iter().map(|id| (id, now)));
                    }
                    stamps
                });
                state.models = models;
            }
            if selected.is_some() {
                state.selected_model = selected;
                state.reasoning = reasoning;
            } else if reasoning.is_some() {
                state.reasoning = reasoning;
            }
        }
        Event::ActiveModel(model) => state.active_model = model,
        Event::FastMode(value) => state.fast_mode = Some(value),
        Event::Commands(value) => state.commands = value,
        Event::Skills(value) => state.skills = value,
        Event::Item(mut item) => {
            let index = indices.get(&item.id).copied();
            // The daemon actually observes a live item's change here.
            item.observed(index.map(|index| &*state.items[index]), observed_at());
            if let Some(index) = index {
                if let (
                    ItemContent::Tool { name, input, .. },
                    ItemContent::Tool {
                        name: old_name,
                        input: old_input,
                        ..
                    },
                ) = (&mut item.content, &state.items[index].content)
                {
                    if name.is_empty() {
                        name.clone_from(old_name);
                    }
                    if input.is_empty() {
                        input.clone_from(old_input);
                    }
                }
                state.items[index] = Arc::new(item);
            } else {
                indices.insert(item.id.clone(), state.items.len());
                state.items.push(Arc::new(item));
            }
        }
        Event::Subagent {
            id,
            kind,
            description,
            status,
            background,
            model,
            waiting,
            detail,
        } => {
            let agent = subagent(state, &id);
            if let Some(background) = background {
                agent.background = background;
            }
            if !kind.is_empty() {
                agent.kind = kind;
            }
            if !description.is_empty() {
                agent.description = description;
            }
            if let Some(model) = model {
                agent.model = Some(model);
            }
            if let Some(waiting) = waiting {
                agent.waiting = waiting;
            }
            let has_detail = detail.is_some();
            if let Some(detail) = detail {
                agent.detail = detail;
            }
            if let Some(status) = status {
                agent.status = status;
                if status != ToolStatus::Running {
                    agent.waiting = false;
                    if !has_detail {
                        agent.detail.clear();
                    }
                }
            }
        }
        Event::SubagentRetired { id } => {
            state.subagents.retain(|agent| agent.id != id);
        }
        Event::SubagentMerged { from, into } => {
            if let Some(index) = state.subagents.iter().position(|agent| agent.id == from) {
                let provisional = state.subagents.remove(index);
                let agent = subagent(state, &into);
                // Either may have been read from the child's own conversation.
                join_history(&mut agent.items, provisional.items);
            }
        }
        Event::SubagentItem { id, mut item } => {
            let agent = subagent(state, &id);
            let old = agent.items.iter_mut().find(|old| old.id == item.id);
            item.observed(old.as_deref().map(|old| &**old), observed_at());
            if let Some(old) = old {
                *old = Arc::new(item);
            } else {
                agent.items.push(Arc::new(item));
            }
            trim_subagent(agent, &mut child_copy_update);
        }
        Event::SubagentHistory { id, items } => {
            let agent = subagent(state, &id);
            join_history(&mut agent.items, items.into_iter().map(Arc::new));
            trim_subagent(agent, &mut child_copy_update);
        }
        Event::ToolSettlement {
            parent,
            id,
            status,
            exit_code,
            detail,
        } => {
            let settle = |item: &mut Arc<Item>| {
                Arc::make_mut(item).settle_tool(status, exit_code, detail, observed_at());
            };
            if let Some(parent) = parent {
                if let Some(agent) = state.subagents.iter_mut().find(|agent| agent.id == parent)
                    && let Some(item) = agent.items.iter_mut().find(|item| item.id == id)
                {
                    settle(item);
                    trim_subagent(agent, &mut child_copy_update);
                }
            } else if let Some(item) = indices
                .get(&id)
                .and_then(|&index| state.items.get_mut(index))
            {
                settle(item);
            }
        }
        Event::SubagentTextDelta {
            id,
            item_id,
            role,
            thinking,
            delta,
        } => {
            let agent = subagent(state, &id);
            if let Some(item) = agent.items.iter_mut().find(|item| item.id == item_id) {
                let item = Arc::make_mut(item);
                if let ItemContent::Text { text, .. } = &mut item.content {
                    text.push_str(&delta);
                    let at = observed_at();
                    item.grew(at, at);
                }
            } else {
                let at = observed_at();
                agent.items.push(Arc::new(Item {
                    id: item_id,
                    role,
                    content: ItemContent::Text {
                        text: delta,
                        thinking,
                        phase: Phase::Final,
                    },
                    started_at: at,
                    at,
                }));
            }
            trim_subagent(agent, &mut child_copy_update);
        }
        Event::SubagentOutputDelta {
            id,
            item_id,
            offset,
            delta,
        } => {
            if let Some(agent) = state.subagents.iter_mut().find(|agent| agent.id == id)
                && let Some(item) = agent.items.iter_mut().find(|item| item.id == item_id)
            {
                let item = Arc::make_mut(item);
                if let ItemContent::Command { output, .. } | ItemContent::Tool { output, .. } =
                    &mut item.content
                    // An excerpt still ends where the output does, while the
                    // provider counts all of it.
                    && (output.len() == offset
                        || (offset > output.len() && super::super::is_excerpt(output)))
                {
                    output.push_str(&delta);
                    let at = observed_at();
                    item.grew(at, at);
                }
                trim_subagent(agent, &mut child_copy_update);
            }
        }
        Event::SubagentItemsRemoved { id, ids } => {
            if let Some(agent) = state.subagents.iter_mut().find(|agent| agent.id == id) {
                agent.items.retain(|item| !ids.contains(&item.id));
            }
        }
        Event::History {
            items, has_earlier, ..
        }
        | Event::LatestHistory {
            items, has_earlier, ..
        } => {
            state.history_loading = false;
            let mut run = Vec::new();
            let mut after = None;
            let mut seen = std::collections::BTreeSet::new();
            for item in items {
                if !seen.insert(item.id.clone()) {
                    continue;
                }
                if let Some(index) = state.items.iter().position(|cached| cached.id == item.id) {
                    state
                        .items
                        .splice(index..index, run.drain(..).map(Arc::new));
                    after = Some(item.id);
                } else {
                    run.push(item);
                }
            }
            let insertion = after
                .and_then(|id| {
                    state
                        .items
                        .iter()
                        .position(|item| item.id == id)
                        .map(|index| index + 1)
                })
                .unwrap_or(if latest_history { state.items.len() } else { 0 });
            state
                .items
                .splice(insertion..insertion, run.into_iter().map(Arc::new));
            indices.clear();
            indices.extend(
                state
                    .items
                    .iter()
                    .enumerate()
                    .map(|(index, item)| (item.id.clone(), index)),
            );
            state.has_earlier = has_earlier;
        }
        Event::TextDelta {
            id,
            role,
            thinking,
            delta,
        } => {
            let at = observed_at();
            if let Some(&index) = indices.get(&id) {
                let item = Arc::make_mut(&mut state.items[index]);
                if let ItemContent::Text { text, .. } = &mut item.content {
                    text.push_str(&delta);
                    item.grew(at, at);
                } else {
                    state.error = Some(format!(
                        "Provider reused non-text item ID {id} for a text delta"
                    ));
                }
            } else {
                indices.insert(id.clone(), state.items.len());
                state.items.push(Arc::new(Item {
                    id,
                    role,
                    // The delta stream carries no phase, so the item created to
                    // receive the text declares the default instead of guessing
                    // that an unfinished message is narration.
                    content: ItemContent::Text {
                        text: delta,
                        thinking,
                        phase: Phase::Final,
                    },
                    started_at: at,
                    at,
                }));
            }
        }
        Event::Request(request) => {
            if let Some(old) = state.requests.iter_mut().find(|r| r.id == request.id) {
                *old = request;
            } else {
                state.requests.push(request);
            }
        }
        Event::RequestResolved { id } => state.requests.retain(|request| request.id != id),
        Event::Waiting(waiting) => state.waiting = waiting,
        Event::BackgroundTasks(live) => state.background_tasks = live,
        Event::LeftRunning(tasks) => state.left_running = tasks,
        Event::BackgroundCommands(commands) => state.background_commands = commands,
        Event::Schedule(schedule) => state.schedule = schedule,
        Event::Status { busy, detail } => {
            if busy {
                state.prompt_suggestion = None;
            }
            state.busy = busy;
            state.provider_detail = Some(detail);
            say_turn_outcome(state);
        }
        Event::ContextBudgetInvalidated => {
            state.usage.context_limit = 0;
            state.usage.compact_limit = None;
        }
        Event::Usage(value) => {
            if value.input_tokens != 0 {
                state.usage.input_tokens = value.input_tokens;
            }
            if value.output_tokens != 0 {
                state.usage.output_tokens = value.output_tokens;
            }
            if value.context_tokens != 0 {
                state.usage.context_tokens = value.context_tokens;
            }
            if value.context_limit != 0 {
                state.usage.context_limit = value.context_limit;
            }
            if value.cost_microusd.is_some() {
                state.usage.cost_microusd = value.cost_microusd;
            }
            if value.cost_estimate.is_some() {
                state.usage.cost_estimate = value.cost_estimate;
            }
            // Every reading states where the provider compacts as it knows it
            // then, and `None` says it doesn't compact early or hasn't said.
            state.usage.compact_limit = value.compact_limit;
        }
        Event::PromptSuggestion {
            session_id,
            source,
            text,
        } => {
            if !state.busy
                && !state.exited
                && state.session_id.as_deref() == Some(session_id.as_str())
                && crate::chat::PromptSuggestion::valid_text(&text)
            {
                state.prompt_suggestion = Some(crate::chat::PromptSuggestion {
                    session_id,
                    source,
                    turn_generation: state.turn_generation,
                    text,
                });
            }
        }
        Event::PromptSuggestionCleared => state.prompt_suggestion = None,
        Event::Composer { text, returned } => {
            state.composer = Some(text);
            state.returned_draft = returned;
        }
        Event::ComposerCleared => {
            state.composer = None;
            state.returned_draft = None;
        }
        Event::OpenUrl { url, instructions } => state.open_url = Some((url, instructions)),
        Event::Error { message, fatal } => {
            state.error = Some(message);
            if fatal {
                state.prompt_suggestion = None;
                state.busy = false;
                state.history_loading = false;
            }
        }
        Event::Exited { .. } => {
            state.prompt_suggestion = None;
            state.exited = true;
            // No turn is left to take what is queued, nor compaction to
            // wait for.
            state.send_now = None;
            state.compacting = false;
            for agent in &mut state.subagents {
                if agent.status == ToolStatus::Waiting {
                    agent.status = ToolStatus::Stopped;
                    agent.detail =
                        "The provider exited before its background work reported back".to_owned();
                }
            }
            state.waiting = false;
            state.busy = false;
            state.ready = false;
            state.history_loading = false;
            state.background_tasks = 0;
            state.left_running = Default::default();
            // What the provider scheduled ran in its process. What cagents
            // keeps waits for the conversation to run again, and can be
            // stopped meanwhile.
            if !state.capabilities.stops_schedule {
                state.schedule = Default::default();
            } else if !state.schedule.is_empty() {
                state.schedule.paused = true;
            }
        }
        Event::ReadOnlyHistory { reason } => state.read_only_reason = Some(reason.into()),
        Event::Ready(ready) => {
            if !ready {
                state.prompt_suggestion = None;
            }
            state.ready = ready;
        }
    }
    if child_changed {
        trim_subagents(state, retired);
    }
    child_text_copy::finish(state, child_copy_update);
}

/// Retires the actor's live subagents from its work and shutdown inventories.
pub(super) fn stop_snapshot_subagents(state: &mut Snapshot) {
    for agent in &mut state.subagents {
        if agent.is_running() {
            agent.status = ToolStatus::Stopped;
            agent.waiting = false;
        }
    }
}

/// Marks unfinished transcript items as stopped after provider teardown,
/// copying only the items that change.
pub(super) fn stop_snapshot_steps(state: &mut Snapshot) {
    stop_running_steps(&mut state.items);
    for agent in &mut state.subagents {
        stop_running_steps(&mut agent.items);
    }
}

pub(super) fn stop_running_steps(items: &mut [Arc<Item>]) {
    let now = observed_at();
    for item in items {
        if item.content.status().is_some_and(ToolStatus::is_live) {
            let item = Arc::make_mut(item);
            if let Some(status) = item.content.status_mut() {
                *status = ToolStatus::Stopped;
                // It ended now, so its duration runs to the provider's exit.
                item.ended(now);
            }
        }
    }
}

/// Running task identities authorize interruption and idle waits. Retiring
/// presentation history must never retire that ownership evidence. Keep only
/// the newest 32 rich child transcripts, with older active entries remaining
/// available for status and selective Stop. Rows themselves are small, so a
/// fleet's finished subagents stay listed, and counted, up to 256.
pub(super) fn trim_subagents(state: &mut Snapshot, retired: &mut Retired) {
    const RICH_HISTORY: usize = 32;
    const ROWS: usize = Retired::LIMIT;
    // The provider bounds its unloaded listing separately. A catalog row,
    // running or settled, neither evicts a followed child's transcript nor
    // is itself retired: its notice would then recreate it as a nameless
    // child that only looks like it is working.
    let followed_history =
        |agent: &Subagent| !agent.listed_only() && agent.detail != crate::chat::UNLOADED_CHILD;
    let mut followed = state
        .subagents
        .iter()
        .filter(|agent| followed_history(agent))
        .count();
    while followed > ROWS {
        let Some(finished) = state
            .subagents
            .iter()
            .position(|agent| followed_history(agent) && !agent.is_live())
        else {
            break;
        };
        retired.insert(state.subagents.remove(finished));
        followed -= 1;
    }
    for agent in state
        .subagents
        .iter_mut()
        .rev()
        .filter(|agent| followed_history(agent))
        .skip(RICH_HISTORY)
    {
        compact(agent);
    }
}

/// A subagent past the newest, listed by its name and the start of its
/// task without its transcript, so that a fleet's rows stay small.
fn compact(agent: &mut Subagent) {
    const DESCRIPTION: usize = 512;
    /// Room for the marker that closes code cut short, so that a task already
    /// cut isn't cut again at every later trim.
    const CLOSING: usize = 8;
    agent.items.clear();
    if agent.description.len() > DESCRIPTION + CLOSING {
        let mut end = DESCRIPTION;
        while !agent.description.is_char_boundary(end) {
            end -= 1;
        }
        agent.description = crate::chat::cut_markdown::cut(&agent.description, end).into_owned();
    }
}

pub(super) fn subagent<'a>(state: &'a mut Snapshot, id: &str) -> &'a mut Subagent {
    if let Some(index) = state.subagents.iter().position(|agent| agent.id == id) {
        return &mut state.subagents[index];
    }
    state.subagents.push(Subagent {
        model: None,
        waiting: false,
        detail: String::new(),
        id: id.into(),
        kind: String::new(),
        description: String::new(),
        // Claude and OMP can deliver live child output before child metadata.
        // Codex declares an initial status when it admits a transcript.
        status: ToolStatus::Running,
        background: false,
        items: Vec::new(),
    });
    state.subagents.last_mut().expect("subagent was inserted")
}

/// Takes up what was read back of a subagent's transcript, in order: a row
/// already there is brought up to date, and those read before it go before it.
fn join_history(items: &mut Vec<Arc<Item>>, read: impl IntoIterator<Item = Arc<Item>>) {
    let mut run = Vec::new();
    for mut item in read {
        let at = items.iter().position(|old| old.id == item.id);
        Arc::make_mut(&mut item).read_back(at.map(|at| &*items[at]));
        match at {
            Some(at) => {
                items[at] = item;
                items.splice(at..at, run.drain(..));
            }
            None => run.push(item),
        }
    }
    items.append(&mut run);
}

pub(super) const MAX_SUBAGENT_HISTORY_BYTES: usize = 64 * 1024;

pub(super) fn trim_subagent(agent: &mut Subagent, copies: &mut child_text_copy::Update) {
    const MAX_ITEMS: usize = 64;
    // Not only the last: of several steps running at once, any can end with
    // more than the transcript holds, and would take those before it along.
    for item in &mut agent.items {
        if item.content.byte_len() > MAX_SUBAGENT_HISTORY_BYTES
            && child_diagnostics::marked(item)
            && child_diagnostics::project(Arc::make_mut(item))
        {
            copies.revoke(&item.id);
        }
        if item.content.byte_len() > MAX_SUBAGENT_HISTORY_BYTES
            && child_excerpt::shorten(Arc::make_mut(item), 1)
        {
            copies.revoke(&item.id);
        }
    }
    let size = |items: &[Arc<Item>]| {
        let sizes = items.iter().map(|item| item.content.byte_len());
        sizes.sum::<usize>()
    };
    // What still runs, and the newest, which may be being written.
    let current = |items: &[Arc<Item>], at: usize| {
        at + 1 == items.len() || items[at].content.status() == Some(ToolStatus::Running)
    };
    if size(&agent.items) > MAX_SUBAGENT_HISTORY_BYTES {
        // Together they can be too much with none too long alone. The longest
        // give up their middles before any row goes.
        let all = (0..agent.items.len()).collect();
        shorten_longest(&mut agent.items, all, 1, copies);
        // The current ones stay, so they give up more until they fit.
        for share in [2, 4, 8, 16, 32, 64] {
            let kept = (0..agent.items.len())
                .filter(|&at| current(&agent.items, at))
                .collect();
            shorten_longest(&mut agent.items, kept, share, copies);
        }
    }
    while agent.items.len() > MAX_ITEMS || size(&agent.items) > MAX_SUBAGENT_HISTORY_BYTES {
        let oldest = (0..agent.items.len()).find(|&at| !current(&agent.items, at));
        agent.items.remove(oldest.unwrap_or(0));
    }
}

/// Cuts the longest of `rows` until those together are no more than the
/// transcript holds.
fn shorten_longest(
    items: &mut [Arc<Item>],
    mut rows: Vec<usize>,
    share: usize,
    copies: &mut child_text_copy::Update,
) {
    let mut bytes = rows
        .iter()
        .map(|&at| items[at].content.byte_len())
        .sum::<usize>();
    rows.sort_by_key(|&at| std::cmp::Reverse(items[at].content.byte_len()));
    for at in rows {
        if bytes <= MAX_SUBAGENT_HISTORY_BYTES {
            break;
        }
        bytes -= items[at].content.byte_len();
        let item = Arc::make_mut(&mut items[at]);
        // An error's whole text is kept apart from its row, which shows how
        // it starts.
        let cut = if child_diagnostics::marked(item) {
            child_diagnostics::project(item)
        } else {
            child_excerpt::shorten(item, share)
        };
        if cut {
            copies.revoke(&item.id);
        }
        bytes += item.content.byte_len();
    }
}
