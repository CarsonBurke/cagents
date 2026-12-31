use super::*;
use crate::agent_execution::permission::allows_no_more;

impl Codex {
    pub(super) fn observe_scalar_busy(&mut self, busy: bool) {
        self.activity
            .observe_snapshot(self.activity.stamp(), Some(busy), None);
    }

    pub(super) fn adopt_turn(&mut self, id: String, step: &mut Step) {
        self.bind_model_turn(&id);
        self.turn_boundary.adopt(id);
        if !self.is_child {
            self.activity.continue_turn();
            step.events.push(Event::TurnAdopted);
        }
    }

    /// Notes from the answer that opened this subagent's thread whether a turn
    /// was under way there that this connection wasn't told the start of: the
    /// warnings Codex opens a thread with came before it. The start of any
    /// other is still to be read, after those warnings.
    pub(super) fn joined_turn_under_way(&mut self, result: &Value) {
        let turns = result["initialTurnsPage"]["data"]
            .as_array()
            .or_else(|| result["thread"]["turns"].as_array());
        if turns.into_iter().flatten().any(|turn| {
            turn["status"] == "inProgress"
                && turn["id"]
                    .as_str()
                    .is_some_and(|id| !self.live_turns.contains(id))
        }) {
            self.opening_warnings = false;
        }
    }

    pub(super) fn adopted_parent_turn(&self) -> bool {
        !self.is_child && matches!(self.turn_boundary, NamedTurnBoundary::Adopted { .. })
    }

    pub(super) fn publish_released_start(&self, step: &mut Step) {
        if self.activity.is_busy() || (!self.is_child && self.stopping_turn()) {
            return;
        }
        let detail = || {
            if self.subagent_detail.is_empty() {
                "Ready".into()
            } else {
                self.subagent_detail.clone()
            }
        };
        if step.suppress_current_notification {
            step.released_reservation = Some(detail());
        } else if !step
            .events
            .iter()
            .any(|event| matches!(event, Event::Status { busy: false, .. }))
        {
            step.events.push(Event::Waiting(false));
            step.events.push(Event::Status {
                busy: false,
                detail: detail(),
            });
        }
    }

    pub(super) fn turn(&self) -> Option<&str> {
        if self.activity.is_busy() {
            self.turn_boundary
                .current()
                .or(self.history_turn.as_deref())
        } else {
            None
        }
    }

    /// Has Codex end `turn` of this thread.
    pub(super) fn send_interrupt(&mut self, turn: String, step: &mut Step) -> Result<(), String> {
        self.call(
            step,
            "turn/interrupt",
            json!({"threadId":self.thread,"turnId":turn}),
            Pending::Interrupt(turn.clone()),
        )?;
        self.interrupted_turn = Some(turn);
        Ok(())
    }

    /// Whether the conversation is currently stopping work: either a Stop is
    /// held waiting for its turn ID, or `turn/interrupt` has been sent for the
    /// active turn and that turn has not yet ended.
    pub(super) fn stopping_turn(&self) -> bool {
        if self.held_stop == HeldStop::Waiting {
            return true;
        }
        let Some(interrupted) = self.interrupted_turn.as_deref() else {
            return false;
        };
        self.turn() == Some(interrupted)
            || self.turn().is_none()
                && matches!(&self.interrupted, InterruptedTurn::Named(turn) if turn == interrupted)
    }

    /// Builds an `Event::Status` while preserving `TURN_STOPPING` for the
    /// parent conversation whenever a Stop is held or in flight.
    pub(super) fn status_event(&self, busy: bool, detail: String) -> Event {
        if !self.is_child && self.stopping_turn() {
            Event::Status {
                busy: true,
                detail: chat::TURN_STOPPING.into(),
            }
        } else {
            Event::Status { busy, detail }
        }
    }

    pub(super) fn publish_stopping(&self, step: &mut Step) {
        if !self.is_child {
            step.events.push(Event::Status {
                busy: true,
                detail: chat::TURN_STOPPING.into(),
            });
        }
    }

    pub(super) fn hold_stop(&mut self, target: HeldStopTarget, step: &mut Step) {
        self.held_stop = HeldStop::Waiting;
        self.held_stop_target = Some(target);
        self.publish_stopping(step);
    }

    pub(super) fn clear_held_stop(&mut self) {
        self.held_stop = HeldStop::None;
        self.held_stop_target = None;
    }

    /// Drops a startup-held Stop silently (caller emits the replacement status).
    pub(super) fn drop_startup_stop_quietly(&mut self) {
        if matches!(self.held_stop_target, Some(HeldStopTarget::Startup)) {
            self.held_stop = HeldStop::Dropped;
            self.held_stop_target = None;
            self.interrupted = InterruptedTurn::Ended;
        }
    }

    pub(super) fn restored_status_detail(&self) -> String {
        if !self.subagent_detail.is_empty() {
            self.subagent_detail.clone()
        } else if self.activity.is_busy() {
            String::new()
        } else {
            "Ready".into()
        }
    }

    pub(super) fn publish_stop_cleared(&self, step: &mut Step) {
        if self.is_child || self.stopping_turn() {
            return;
        }
        let busy = self.activity.is_busy();
        let detail = self.restored_status_detail();
        if !busy && step.suppress_current_notification {
            step.released_reservation
                .get_or_insert_with(|| detail.clone());
        }
        step.events.push(Event::Status { busy, detail });
    }

    /// Drops a held Stop because its target ended or failed first, and clears
    /// the `"Stopping"` status immediately.
    pub(super) fn drop_held_stop(&mut self, ended: bool, step: &mut Step) -> bool {
        if self.held_stop != HeldStop::Waiting {
            return false;
        }
        self.held_stop = HeldStop::Dropped;
        self.held_stop_target = None;
        if ended {
            self.interrupted = InterruptedTurn::Ended;
        }
        self.publish_stop_cleared(step);
        true
    }

    /// Dispatches `turn/interrupt` once for a held Stop now that its turn ID is
    /// known.
    pub(super) fn send_held_stop(&mut self, turn: String, step: &mut Step) -> Result<bool, String> {
        if self.held_stop != HeldStop::Waiting {
            return Ok(false);
        }
        self.send_interrupt(turn.clone(), step)?;
        self.held_stop = HeldStop::Sent;
        self.held_stop_target = None;
        self.interrupted = InterruptedTurn::Named(turn);
        self.publish_stopping(step);
        Ok(true)
    }

    /// Keeps a paired current-page `Pending::History` bound across a scalar
    /// `active` update that bumped `lifecycle_revision` without any turn
    /// boundary changing (e.g., `reread()`'s `thread/read` answering before
    /// `thread/turns/list`, or an `activeFlags` change on the same active turn).
    pub(super) fn advance_history_binding(&mut self, previous: (u64, u64)) {
        if !self.activity.is_busy()
            || self.turn_boundary.current().is_some()
            || self.starting_turn()
        {
            return;
        }
        let next = (self.lifecycle_revision, self.notification_revision);
        if next.1 != previous.1 || next == previous {
            return;
        }
        for pending in self.pending.values_mut() {
            if let Pending::History {
                earlier: false,
                initial_notification_binding,
                adoption_binding,
                ..
            } = pending
            {
                if *adoption_binding == Some(previous) {
                    *adoption_binding = Some(next);
                }
                if *initial_notification_binding == Some(previous) {
                    *initial_notification_binding = Some(next);
                }
            }
        }
    }

    pub(super) fn pending_current_history(&self) -> bool {
        let current = (self.lifecycle_revision, self.notification_revision);
        self.pending.values().any(|pending| {
            matches!(
                pending,
                Pending::History {
                    earlier: false,
                    adoption_binding: Some(binding),
                    ..
                } if *binding == current
            )
        })
    }

    pub(super) fn history_can_name_turn(&self) -> bool {
        self.activity.is_busy()
            && (self.pending_current_history() || (self.history_loading && self.history_refresh))
    }

    pub(super) fn pending_queue_start(&self) -> Option<String> {
        self.pending
            .iter()
            .filter_map(|(id, pending)| matches!(pending, Pending::QueueStart { .. }).then_some(id))
            .max_by_key(|id| (id.len(), *id))
            .cloned()
    }

    pub(super) fn confirmed_turn(&self) -> Option<&str> {
        self.turn_boundary
            .current()
            .filter(|id| self.activity.is_busy() && self.turn_boundary.last_started() == Some(*id))
    }

    pub(super) fn stop_active_items(&mut self, step: &mut Step) {
        self.compaction.clear_running();
        for mut item in std::mem::take(&mut self.active_items).into_values() {
            if let Some(status @ ToolStatus::Running) = item.content.status_mut() {
                *status = ToolStatus::Stopped;
                step.events.push(Event::Item(item));
            }
        }
        self.output_streams.clear();
        self.output_windows.clear();
    }

    /// Announces `id`'s start once, whichever of its notification or RPC
    /// reply arrives first. Returns whether this step announced it.
    pub(super) fn observe_turn_start(&mut self, id: &str, step: &mut Step) -> bool {
        self.history_turn = None;
        if self.is_child {
            self.observe_scalar_busy(true);
        } else {
            self.activity.start_turn();
        }
        if !self.turn_boundary.confirm_start(id) {
            return false;
        }
        TurnBoundary::Started.publish(&mut step.events);
        TurnBoundary::StartConfirmed.publish(&mut step.events);
        true
    }

    /// The diff state of `turn`, kept for the few turns still running.
    pub(super) fn turn_diff(&mut self, turn: &str) -> &mut TurnDiff {
        if !self.turn_diffs.contains_key(turn) && self.turn_diffs.len() >= 16 {
            self.turn_diffs.pop_first();
        }
        self.turn_diffs.entry(turn.into()).or_default()
    }

    /// Note the lines a completed file-change item changed, so the turn's
    /// diff shows only what no item did, and show the diff again.
    pub(super) fn note_file_change(&mut self, turn: &str, value: &Value, step: &mut Step) {
        if value["type"] != "fileChange" || value["status"] != "completed" {
            return;
        }
        let Some(item) = value["id"].as_str() else {
            return;
        };
        let mut noted = Vec::new();
        for change in value["changes"].as_array().into_iter().flatten() {
            let lines = changed_lines(
                change["diff"].as_str().unwrap_or_default(),
                change["kind"]["type"].as_str(),
            );
            for path in [&change["path"], &change["kind"]["move_path"]] {
                if let Some(path) = path.as_str() {
                    noted.push((
                        self.cwd.join(path).to_string_lossy().into_owned(),
                        lines.clone(),
                    ));
                }
            }
        }
        self.turn_diff(turn).edited.insert(item.into(), noted);
        self.show_turn_diff(turn, step);
    }

    /// Show the changes the turn's diff holds that none of its file-change
    /// items made, such as a file a shell command rewrote, as one change row
    /// for the turn, or retract that row once items account for all of them.
    pub(super) fn show_turn_diff(&mut self, turn: &str, step: &mut Step) {
        if !self.turn_diffs.contains_key(turn) {
            return;
        }
        let root = self
            .repo_root
            .get_or_insert_with(|| {
                self.cwd
                    .ancestors()
                    .find(|dir| crate::git_marker::present(&dir.join(".git")).unwrap_or(false))
                    .map(std::path::Path::to_path_buf)
            })
            .clone()
            .unwrap_or_else(|| self.cwd.clone());
        let state = self.turn_diffs.get_mut(turn).expect("checked above");
        let absolute = |path: &str| root.join(path).to_string_lossy().into_owned();
        let changes = turn_diff_changes(&state.diff)
            .into_iter()
            .map(|mut change| {
                change.path = absolute(&change.path);
                if let ChangeKind::Renamed { from } = &mut change.kind {
                    *from = absolute(from);
                }
                change
            })
            .filter(|change| {
                let mut paths = vec![change.path.as_str()];
                if let ChangeKind::Renamed { from } = &change.kind {
                    paths.push(from);
                }
                let edits = state
                    .edited
                    .values()
                    .flatten()
                    .filter(|(path, _)| paths.contains(&path.as_str()))
                    .flat_map(|(_, lines)| lines)
                    .collect::<Vec<_>>();
                // Explained when the items edited the file and made every
                // line of the turn's change to it, as often as it appears.
                // No item changes a file's mode, so a mode change is never.
                edits.is_empty() || change.diff.starts_with("old mode ") || {
                    let mut made = BTreeMap::<&str, usize>::new();
                    for line in edits {
                        *made.entry(line).or_default() += 1;
                    }
                    !changed_lines(&change.diff, None).iter().all(|line| {
                        made.get_mut(line.as_str())
                            .filter(|count| **count > 0)
                            .map(|count| *count -= 1)
                            .is_some()
                    })
                }
            })
            .collect::<Vec<_>>();
        let mut changes = changes;
        bound_edit_patches(&mut changes, MAX_ITEM_BYTES);
        let id = format!("{turn}/diff");
        if changes.is_empty() {
            if std::mem::take(&mut state.shown) {
                step.events.push(Event::ItemsRemoved { ids: vec![id] });
            }
            return;
        }
        state.shown = true;
        step.events.push(Event::Item(Item {
            id,
            role: Role::Assistant,
            content: ItemContent::Changes {
                changes,
                status: ToolStatus::Succeeded,
            },
            started_at: None,
            at: None,
        }));
    }

    /// Discover or refresh a child from live metadata, whose nickname is
    /// the child's current one.
    pub(super) fn discover_child(
        &mut self,
        id: &str,
        metadata: &Value,
        step: &mut Step,
    ) -> Result<(), String> {
        self.discover_child_named(id, metadata, ChildName::Current, false, step)
            .map(drop)
    }

    pub(super) fn discover_collab_children(
        &mut self,
        item: &Value,
        parent: &str,
        step: &mut Step,
    ) -> Result<(), String> {
        for id in item["receiverThreadIds"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(Value::as_str)
            .take(32)
        {
            let mut metadata = item["agentsStates"][id].clone();
            if !metadata.is_object() {
                metadata = json!({});
            }
            // Only a spawn says the calling thread started the receiver.
            if matches!(item["tool"].as_str(), Some("spawnAgent" | "spawn_agent"))
                && parent_thread(&metadata).is_none()
            {
                metadata["parentThreadId"] = parent.into();
            }
            self.discover_child(id, &metadata, step)?;
        }
        Ok(())
    }

    /// Discover the child a `subAgentActivity` item of thread `parent`
    /// reports. Codex's second multi-agent version announces a spawn with
    /// this item alone: no collaboration call names the child and no
    /// `thread/started` reaches the connection. Every kind names the child,
    /// so one whose start is on a page not read yet is still found, but
    /// only `started` carries its model. The kind is a sparse hint, taken
    /// only while nothing else has said how a live child stands: the child's
    /// own thread reports that, and an old record of it, read from history,
    /// says nothing about now. Returns whether a nickname was published.
    pub(super) fn discover_activity_child(
        &mut self,
        value: &Value,
        parent: &str,
        origin: ChildName,
        advance: bool,
        step: &mut Step,
    ) -> Result<bool, String> {
        let Some(id) = value["agentThreadId"].as_str() else {
            return Ok(false);
        };
        let known = self.children.get(id);
        let mut metadata = json!({
            "parentThreadId": parent,
            "agentNickname": value["agentNickname"],
            "agentPath": value["agentPath"],
        });
        if origin == ChildName::Current || known.is_none() {
            metadata["model"] = value["model"].clone();
        }
        let hint = match value["kind"].as_str() {
            Some("started" | "interacted") => Some("running"),
            Some(kind @ ("completed" | "interrupted")) => Some(kind),
            _ => None,
        };
        if origin == ChildName::Current
            && known.is_none_or(|child| {
                child.subagent_status.is_none()
                    || child.subagent_detail == chat::UNLOADED_CHILD_RUNNING
            })
            && let Some(hint) = hint
        {
            metadata["status"] = hint.into();
        }
        self.discover_child_named(id, &metadata, origin, advance, step)
    }

    /// Discover or refresh a child, publishing the nickname in `metadata`
    /// only where its `origin` may replace what is already known: a newer
    /// source replaces an older one, and a recorded call replaces another
    /// only when `advance` says the same history page set it. Returns
    /// whether a nickname was published.
    pub(super) fn discover_child_named(
        &mut self,
        id: &str,
        metadata: &Value,
        origin: ChildName,
        advance: bool,
        step: &mut Step,
    ) -> Result<bool, String> {
        self.discover_child_as(id, metadata, origin, advance, true, step)
    }
    /// Discover or refresh a child as [`Self::discover_child_named`] does.
    /// A child it doesn't `load` is published by name and status alone,
    /// with a notice in place of its transcript: it is not read, subscribed
    /// or routed, and makes no room among the live children.
    pub(super) fn discover_child_as(
        &mut self,
        id: &str,
        metadata: &Value,
        origin: ChildName,
        advance: bool,
        load: bool,
        step: &mut Step,
    ) -> Result<bool, String> {
        if self.is_child
            || !valid_child_id(id)
            || self.thread.as_deref() == Some(id)
            || self.is_deleted_child(id)
            || !self.remember_child_parent(id, parent_thread(metadata), step)
        {
            return Ok(false);
        }
        let parent = self
            .child_lineage
            .get(id)
            .and_then(|known| known.parent.as_deref())
            .or_else(|| {
                parent_thread(metadata).filter(|parent| *parent != id && valid_child_id(parent))
            })
            .map(str::to_owned);
        let reported = agent_status(&metadata["status"]);
        let discovered = !self.children.contains_key(id);
        let retired = discovered && self.retired_children.iter().any(|child| child == id);
        if retired && !(origin == ChildName::Current && reported == Some(ToolStatus::Running)) {
            return Ok(false);
        }
        // A live activity or collaboration item can name a running child
        // before the listing does, even if its read fails synchronously.
        if origin == ChildName::Current && reported == Some(ToolStatus::Running) {
            self.child_reported_running(id);
        }
        let unloaded = self.listed_unloaded.get(id);
        // A list page can predate a notification or a child's own read.
        let mut status = match origin {
            ChildName::Listed if !discovered => None,
            ChildName::Listed | ChildName::Recorded
                if unloaded.is_some_and(|child| child.observed) =>
            {
                None
            }
            _ => reported,
        };
        let only_listed_running =
            origin == ChildName::Listed && status == Some(ToolStatus::Running);
        let observed_settlement = unloaded.is_some()
            && origin == ChildName::Current
            && status.is_some_and(|status| !status.is_live());
        let unsubscribing = discovered && self.child_unsubscribe_pending(id);
        // Once the chat's own thread is loaded, they are listed again.
        let loaded = self.attached && !self.unloaded;
        let mut load = load && loaded && !observed_settlement && !unsubscribing;
        let mut new_notice = false;
        let mut newly_loaded = false;
        let mut awaiting_observation = only_listed_running;
        if discovered && load {
            load = self.make_child_room(parent.as_deref(), step)?;
        }
        if discovered && load {
            let mut child = Codex::default();
            child.thread = Some(id.into());
            child.cwd = self.cwd.clone();
            child.expected_home = self.expected_home.clone();
            child.is_child = true;
            child.opening_warnings = true;
            child.parent_child = parent;
            // One the server has loaded isn't compared to what it is given.
            let not_loaded = match origin {
                ChildName::Recorded => true,
                ChildName::Listed => metadata["status"]["type"] == "notLoaded",
                ChildName::Current => false,
            };
            if not_loaded {
                child.opening = self.confirmed_policy.limit();
            }
            let previous = self.listed_unloaded.remove(id);
            child.began_here = origin == ChildName::Current && !retired && previous.is_none();
            awaiting_observation |= status.is_none()
                && previous
                    .as_ref()
                    .is_some_and(|child| child.detail() == chat::UNLOADED_CHILD_RUNNING);
            status = status.or_else(|| previous.as_ref().map(|child| child.status));
            if let Some(turn) = previous
                .as_ref()
                .filter(|child| child.active())
                .and_then(|child| child.turn.clone())
            {
                child.observe_scalar_busy(true);
                child.adopt_turn(turn, step);
            }
            if awaiting_observation {
                child.subagent_detail = chat::UNLOADED_CHILD_RUNNING.into();
            }
            child.unloaded_notice_pending = previous.is_some();
            newly_loaded = previous.is_some() && !awaiting_observation;
            self.children.insert(id.into(), Box::new(child));
            self.child_buffer
                .insert(id.into(), ChildFrameBuffer::default());
            // Codex resumes a nested child only through its loaded parent and
            // refuses it while that parent's own read is still outstanding,
            // as it is when one listing discovers both.
            match self.children[id]
                .parent_child
                .as_deref()
                .filter(|parent| self.child_resume_pending(parent))
            {
                Some(parent) => self
                    .waiting_child_resumes
                    .entry(parent.into())
                    .or_default()
                    .push(id.into()),
                None => self.resume_child(id, step)?,
            }
        } else if discovered {
            new_notice = !self.listed_unloaded.contains_key(id);
            if new_notice
                && (self.listed_unloaded.len() >= MAX_CHILD_NAMES
                    || origin != ChildName::Listed
                        && !(origin == ChildName::Current && status == Some(ToolStatus::Running)))
            {
                return Ok(false);
            }
            let entry = self
                .listed_unloaded
                .entry(id.into())
                .or_insert_with(|| UnloadedChild::listed(parent.as_deref(), ToolStatus::Ended));
            if let Some(status) = status
                && origin != ChildName::Recorded
            {
                if origin == ChildName::Current {
                    if status == ToolStatus::Running && !entry.active() {
                        entry.turn = None;
                    }
                    entry.observed = true;
                    if entry.parent.is_none() {
                        entry.parent = parent;
                    }
                }
                entry.status = status;
            }
            status = Some(entry.status);
        }
        if retired {
            self.retired_children.retain(|child| child != id);
        }
        let model = metadata["model"]
            .as_str()
            .filter(|model| !model.is_empty())
            .map(str::to_owned);
        if let Some(model) = &model
            && let Some(child) = self.children.get_mut(id)
        {
            child.selected = Some(model.clone());
        }
        if let Some(status) = status
            && let Some(child) = self.children.get_mut(id)
        {
            // Sparse collab metadata must not reset a known terminal outcome.
            child.subagent_status = Some(status);
            if child.subagent_detail == chat::UNLOADED_CHILD_RUNNING && !awaiting_observation {
                child.subagent_detail.clear();
                newly_loaded = true;
            }
        }
        if let Some(child) = self.children.get_mut(id) {
            child.remove_unloaded_notice(id, step);
        }
        let projecting_unloaded = self
            .children
            .get(id)
            .is_some_and(|child| child.subagent_detail == chat::UNLOADED_CHILD_RUNNING);
        let detail = if let Some(unloaded) = self.listed_unloaded.get(id) {
            Some(unloaded.detail().into())
        } else if projecting_unloaded {
            Some(chat::UNLOADED_CHILD_RUNNING.into())
        } else {
            newly_loaded.then(String::new)
        };
        let nickname = agent_nickname(metadata).filter(|_| {
            self.child_names.get(id).is_none_or(|(known, _)| {
                origin > *known || origin == *known && (advance || origin != ChildName::Recorded)
            })
        });
        if let Some(nickname) = nickname {
            self.note_child_name(id, origin, nickname);
        }
        step.events.push(Event::Subagent {
            model,
            waiting: None,
            detail,
            id: id.into(),
            // A role says what an agent can do, not who it is. Sparse,
            // role-only or superseded metadata publishes no name, so the
            // runtime keeps the nickname it already has; an unnamed child is
            // left to the tab's own fallback.
            kind: nickname
                .or_else(|| {
                    self.child_names
                        .get(id)
                        .filter(|_| retired)
                        .map(|(_, name)| name.as_str())
                })
                .unwrap_or_default()
                .into(),
            description: metadata["message"]
                .as_str()
                .or_else(|| metadata["preview"].as_str())
                .filter(|text| !text.is_empty())
                .map(str::to_owned)
                .or_else(|| agent_task(metadata))
                .unwrap_or_default(),
            status: status.or_else(|| {
                (discovered && load && !projecting_unloaded && !newly_loaded)
                    .then_some(ToolStatus::Ended)
            }),
            // A child is a thread of its own, not work inside the parent's turn.
            background: Some(true),
        });
        if new_notice {
            Self::publish_unloaded_notice(id, step);
        }
        Ok(nickname.is_some())
    }
    pub(super) fn make_child_room(
        &mut self,
        parent: Option<&str>,
        step: &mut Step,
    ) -> Result<bool, String> {
        let waiting = self
            .waiting_child_resumes
            .values()
            .map(Vec::len)
            .sum::<usize>();
        let pending = self.pending.len() + waiting;
        if self.children.len() < MAX_LIVE_CHILDREN {
            return Ok(pending < MAX_PENDING);
        }
        // Reserve both RPCs before retiring the existing row.
        if pending + 1 < MAX_PENDING
            && let Some(completed) = self.child_to_retire(parent)
        {
            self.retire_child(&completed, step)?;
            return Ok(true);
        }
        Ok(false)
    }

    pub(super) fn child_to_retire(&self, parent: Option<&str>) -> Option<String> {
        // A child's thread read needs its parent to remain loaded.
        let mut ancestors = std::collections::BTreeSet::new();
        let waiting_parents = self
            .listed_unloaded
            .values()
            .filter(|child| child.active())
            .filter_map(|child| child.parent.as_deref());
        for parent in parent.into_iter().chain(waiting_parents) {
            let mut ancestor = Some(parent);
            while let Some(parent) = ancestor
                && ancestors.insert(parent)
            {
                ancestor = self
                    .children
                    .get(parent)
                    .and_then(|child| child.parent_child.as_deref());
            }
        }
        self.children
            .iter()
            .find(|(id, child)| {
                !ancestors.contains(id.as_str())
                && !child.activity.is_busy()
                && (child.ready || child.subagent_status.is_some())
                // Keep the lineage of the children still loaded.
                && !self.children.values().any(|nested| {
                    nested.parent_child.as_deref() == Some(id.as_str())
                })
                && (child.subagent_status.is_none_or(|status| !status.is_live())
                    || child.subagent_detail == chat::UNLOADED_CHILD_RUNNING)
                && !self.child_buffer.contains_key(*id)
                && !self.child_resume_pending(id)
                && !self.pending.values().any(|pending| {
                    matches!(pending, Pending::ChildRpc { child, .. } if child == *id)
                })
                && !self.requests.values().any(|request| {
                    request.frame["params"]["threadId"].as_str() == Some(id.as_str())
                })
            })
            .map(|(id, _)| id.clone())
    }

    pub(super) fn retire_child(&mut self, id: &str, step: &mut Step) -> Result<(), String> {
        let child = &self.children[id];
        let last_seen_running = child.subagent_detail == chat::UNLOADED_CHILD_RUNNING;
        if child.ready {
            self.call(
                step,
                "thread/unsubscribe",
                json!({"threadId":id}),
                Pending::ChildUnsubscribe(id.into()),
            )?;
        }
        let child = self
            .children
            .remove(id)
            .expect("the selected child is followed");
        if last_seen_running && !child.materialized && self.listed_unloaded.len() < MAX_CHILD_NAMES
        {
            self.listed_unloaded.insert(
                id.into(),
                UnloadedChild::listed(child.parent_child.as_deref(), ToolStatus::Running),
            );
            if !child.unloaded_notice_pending {
                Self::publish_unloaded_notice(id, step);
            }
        } else {
            if self.retired_children.len() == MAX_CHILD_NAMES {
                self.retired_children.pop_front();
            }
            self.retired_children.push_back(id.into());
            step.events.push(Event::SubagentRetired { id: id.into() });
        }
        Ok(())
    }

    pub(super) fn publish_unloaded_notice(id: &str, step: &mut Step) {
        step.events.push(Event::SubagentItem {
            id: id.into(),
            item: Item {
                id: unloaded_notice_id(id),
                role: Role::System,
                content: ItemContent::Text {
                    text: format!(
                        "This subagent's transcript isn't loaded: a conversation follows up to {MAX_LIVE_CHILDREN} subagent transcripts at a time."
                    ),
                    thinking: false,
                    phase: Phase::Commentary,
                },
                started_at: None,
                at: None,
            },
        });
    }

    pub(super) fn resume_active_unloaded(&mut self, step: &mut Step) -> Result<(), String> {
        let candidates = self
            .listed_unloaded
            .iter()
            .filter(|(id, child)| {
                child.active()
                    && !self.child_unsubscribe_pending(id)
                    && child.parent.as_deref().is_none_or(|parent| {
                        self.thread.as_deref() == Some(parent) || self.children.contains_key(parent)
                    })
            })
            .map(|(id, child)| (id.clone(), child.parent.clone()))
            .collect::<Vec<_>>();
        for (id, parent) in candidates {
            // Without room, discovery would only republish the unread row.
            if self.children.len() >= MAX_LIVE_CHILDREN
                && self.child_to_retire(parent.as_deref()).is_none()
            {
                break;
            }
            let metadata = json!({"parentThreadId":parent,"status":"running"});
            self.discover_child(&id, &metadata, step)?;
            if !self.children.contains_key(&id) {
                break;
            }
        }
        Ok(())
    }

    /// Learn the exact turn for selective Stop and settle activity even if
    /// no parser was available when the child started.
    pub(super) fn observe_unloaded_activity(
        &mut self,
        id: &str,
        method: &str,
        params: &Value,
        step: &mut Step,
    ) {
        let Some(child) = self.listed_unloaded.get_mut(id) else {
            return;
        };
        let status = match method {
            "turn/started" => {
                let Some(turn) = params["turn"]["id"]
                    .as_str()
                    .filter(|turn| !turn.is_empty())
                else {
                    return;
                };
                if child.turn.as_deref() == Some(turn) {
                    return;
                }
                child.turn = Some(turn.into());
                Some(ToolStatus::Running)
            }
            "turn/completed"
                if child
                    .turn
                    .as_deref()
                    .is_some_and(|turn| params["turn"]["id"] == turn) =>
            {
                agent_status(&params["turn"]["status"])
            }
            "thread/status/changed" => match agent_status(&params["status"]) {
                Some(ToolStatus::Running) => {
                    if !child.active() {
                        child.turn = None;
                    }
                    Some(ToolStatus::Running)
                }
                Some(ToolStatus::Succeeded) if child.observed && !child.status.is_live() => None,
                status => status,
            },
            // An idle thread the server unloads was not interrupted.
            "thread/closed" if child.status.is_live() => Some(ToolStatus::Stopped),
            _ => None,
        };
        if let Some(status) = status
            && (status != child.status || !child.observed)
        {
            child.status = status;
            child.observed = true;
            step.events.push(Event::Subagent {
                id: id.into(),
                kind: String::new(),
                description: String::new(),
                status: Some(status),
                background: None,
                model: None,
                waiting: Some(false),
                detail: Some(chat::UNLOADED_CHILD.into()),
            });
        }
    }

    pub(super) fn resume_child(&mut self, id: &str, step: &mut Step) -> Result<(), String> {
        let mut params = json!({"threadId":id,"excludeTurns":true,"initialTurnsPage":{"limit":4,"sortDirection":"desc","itemsView":"full"}});
        let unloaded = self
            .children
            .get(id)
            .is_some_and(|child| child.opening.is_some());
        let began_here = self.children.get(id).is_some_and(|child| child.began_here);
        // Its chat's mode may have changed since it was found.
        let limit = self.confirmed_policy.limit();
        let limit = limit.map(|limit| self.within_limits(limit));
        // What is named is within the project's limits already.
        let named = limit.is_some();
        match limit {
            // It began while this connection was there, which it told of it. So
            // it keeps what it runs with, whatever is named.
            Some(limit) if began_here => limit.nameable().name_in(&mut params),
            // One the server has loaded keeps what it runs with only while some
            // connection still follows it. This one leaves those it has no room
            // for, and others leave a server that goes on. It is given what is
            // named then, so that is no more than it had.
            Some(limit) => match self.child_settings(id, limit, !unloaded) {
                Ok(settings) => {
                    settings.name_in(&mut params);
                    if unloaded && let Some(child) = self.children.get_mut(id) {
                        child.opening = Some(settings);
                    }
                }
                Err(why) => return self.child_read_failed(id, why, step),
            },
            // Nothing of its chat is known before that is attached.
            None => {}
        }
        self.settle_project(&mut params, !named && !self.chose_permissions);
        self.call(
            step,
            "thread/resume",
            params,
            Pending::ChildResume(id.into()),
        )
    }
    pub(super) fn is_deleted_child(&self, id: &str) -> bool {
        self.child_lineage
            .get(id)
            .is_some_and(|known| known.deleted)
            || self.deleted_children.iter().any(|deleted| deleted == id)
    }

    pub(super) fn remember_deletion(ids: &mut VecDeque<String>, id: &str) {
        if let Some(index) = ids.iter().position(|previous| previous == id) {
            ids.remove(index);
        } else if ids.len() == MAX_DELETED_CHILDREN {
            ids.pop_front();
        }
        ids.push_back(id.into());
    }

    /// Metadata can establish a child's lineage after an ancestor is gone.
    pub(super) fn remember_child_parent(
        &mut self,
        id: &str,
        parent: Option<&str>,
        step: &mut Step,
    ) -> bool {
        let parent = parent.filter(|parent| *parent != id && valid_child_id(parent));
        if self.child_lineage.len() < MAX_CHILD_LINEAGE || self.child_lineage.contains_key(id) {
            let known = self.child_lineage.entry(id.into()).or_default();
            if known.parent.is_none() {
                known.parent = parent.map(str::to_owned);
            }
        }
        let parent = self
            .child_lineage
            .get(id)
            .and_then(|known| known.parent.as_deref())
            .or(parent);
        if let Some(parent) = parent
            && let Some(child) = self.children.get_mut(id)
        {
            child.parent_child.get_or_insert_with(|| parent.into());
        }
        let parent = self
            .children
            .get(id)
            .and_then(|child| child.parent_child.as_deref())
            .or(parent);
        let observed_deletion = self
            .unconfirmed_child_deletions
            .iter()
            .position(|deleted| deleted == id);
        if let Some(index) = observed_deletion {
            self.unconfirmed_child_deletions.remove(index);
            self.retire_child_tree(id, "thread/deleted", step);
            return false;
        }
        if parent.is_some_and(|parent| self.is_deleted_child(parent)) {
            self.retire_child_tree(id, "thread/closed", step);
            return false;
        }
        true
    }
    /// Request a page of the conversation's subagent threads.
    pub(super) fn list_children(
        &mut self,
        step: &mut Step,
        cursor: Option<String>,
        listed: usize,
        deferred: Vec<Value>,
    ) -> Result<(), String> {
        let mut params = json!({"ancestorThreadId":self.thread,"sourceKinds":["subAgentThreadSpawn"],"limit":32});
        if let Some(cursor) = cursor {
            params["cursor"] = cursor.into();
        }
        let generation = self.listing_generation;
        self.call(
            step,
            "thread/list",
            params,
            Pending::ChildList {
                listed,
                deferred,
                generation,
            },
        )
    }
    pub(super) fn child_resume_pending(&self, id: &str) -> bool {
        self.pending
            .values()
            .any(|pending| matches!(pending, Pending::ChildResume(child) if child == id))
            || self
                .waiting_child_resumes
                .values()
                .any(|waiting| waiting.iter().any(|child| child == id))
    }
    pub(super) fn child_unsubscribe_pending(&self, id: &str) -> bool {
        self.pending
            .values()
            .any(|pending| matches!(pending, Pending::ChildUnsubscribe(child) if child == id))
    }
    /// Read the children that waited for `parent`'s read, now answered. A
    /// failed parent read is still the earliest a child's read can succeed,
    /// and its own failure is reported like any other.
    pub(super) fn resume_waiting_children(
        &mut self,
        parent: &str,
        step: &mut Step,
    ) -> Result<(), String> {
        for child in self
            .waiting_child_resumes
            .remove(parent)
            .unwrap_or_default()
        {
            if self.pending.len() >= MAX_PENDING {
                self.child_read_failed(&child, "Too many outstanding Codex requests", step)?;
            } else {
                self.resume_child(&child, step)?;
            }
        }
        Ok(())
    }
    /// Hydration failed, not execution. Keep the live parser and replay the
    /// events observed while the read was pending. A child that showed no
    /// sign of life meanwhile isn't running here: whatever said it was, an
    /// old call's record or no status at all, predates this server, which
    /// has nothing loaded that a stop could reach.
    pub(super) fn child_read_failed(
        &mut self,
        id: &str,
        message: &str,
        step: &mut Step,
    ) -> Result<(), String> {
        step.events.extend(chat::child_events(
            id,
            vec![session_notice(format!(
                "Child history unavailable: {message}. Live activity is still shown."
            ))],
        ));
        if let Some(child) = self.children.get_mut(id) {
            child.ready = true;
        }
        let buffered = self.child_buffer.remove(id).unwrap_or_default().frames;
        let quiet = buffered.is_empty();
        for frame in buffered {
            if let Some(child) = self.children.get_mut(id) {
                let content = child.receive(frame)?;
                self.child_step(id, content, step)?;
            }
        }
        if quiet
            && let Some(child) = self.children.get_mut(id)
            && !child.activity.is_busy()
            && child.subagent_detail != chat::UNLOADED_CHILD_RUNNING
        {
            child.settle_idle_child(id, step);
        }
        self.resume_waiting_children(id, step)
    }
    /// Publish a child with no turn as settled: the outcome it already has,
    /// or stopped where it was only ever thought to be running.
    pub(super) fn settle_idle_child(&mut self, id: &str, step: &mut Step) {
        let status = self
            .subagent_status
            .filter(|status| *status != ToolStatus::Running)
            .unwrap_or(ToolStatus::Stopped);
        self.subagent_status = Some(status);
        self.subagent_waiting = false;
        step.events.push(Event::Subagent {
            id: id.into(),
            kind: String::new(),
            description: String::new(),
            status: Some(status),
            background: None,
            model: None,
            waiting: Some(false),
            detail: None,
        });
    }
    /// Publish the nickname a child's own thread read reports, which can name
    /// a child discovered without one. A name already current, such as the
    /// one in the live notification that requested the read, stands: Codex
    /// names a child once, when it spawns it, so a read never corrects one.
    pub(super) fn read_child_name(&mut self, id: &str, thread: &Value, step: &mut Step) {
        let Some(nickname) = agent_nickname(thread) else {
            return;
        };
        if self
            .child_names
            .get(id)
            .is_some_and(|(origin, _)| *origin == ChildName::Current)
        {
            return;
        }
        self.note_child_name(id, ChildName::Current, nickname);
        step.events.push(Event::Subagent {
            id: id.into(),
            kind: nickname.into(),
            description: String::new(),
            status: None,
            background: None,
            model: None,
            waiting: None,
            detail: None,
        });
    }
    pub(super) fn note_child_name(&mut self, id: &str, origin: ChildName, nickname: &str) {
        if self.child_names.len() < MAX_CHILD_NAMES || self.child_names.contains_key(id) {
            self.child_names
                .insert(id.into(), (origin, nickname.into()));
        }
    }
    /// Whether item `value` of `turn` repeats a spawn the turn already
    /// shows. A turn shows one spawn row per subagent: Codex's first
    /// multi-agent version names a spawned child in its spawnAgent call, the
    /// second reports the start only as a subAgentActivity item. Neither
    /// version sends both, but were a turn to, the activity would repeat the
    /// call's row. The call names its children only as it completes, so an
    /// activity reported before it keeps its row.
    pub(super) fn repeats_spawn(&mut self, turn: &str, value: &Value) -> bool {
        match (value["type"].as_str(), value["tool"].as_str()) {
            (Some("collabAgentToolCall"), Some("spawnAgent" | "spawn_agent")) => {
                for child in value["receiverThreadIds"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .filter_map(Value::as_str)
                    .take(32)
                {
                    if self.spawn_calls.len() >= MAX_CHILD_NAMES {
                        // Codex's turn IDs are UUIDv7, which sort by time:
                        // the first is the oldest turn's.
                        self.spawn_calls.pop_first();
                    }
                    self.spawn_calls.insert((turn.into(), child.into()));
                }
                false
            }
            (Some("subAgentActivity"), _) => value["agentThreadId"]
                .as_str()
                .is_some_and(|child| self.spawn_calls.contains(&(turn.into(), child.into()))),
            _ => false,
        }
    }
    // Child parsers share a server connection, so their local RPC IDs must
    // never escape into the parent's ID space. Keep the original correlation
    // inside the child and allocate every wire request through the parent.
    pub(super) fn child_step(
        &mut self,
        id: &str,
        content: Step,
        step: &mut Step,
    ) -> Result<(), String> {
        self.publish_child_events(id, content.events, step);
        for frame in content.writes {
            if let (Some(method), Some(original_id)) = (frame["method"].as_str(), frame.get("id")) {
                self.call(
                    step,
                    method,
                    frame["params"].clone(),
                    Pending::ChildRpc {
                        child: id.into(),
                        original_id: original_id.clone(),
                    },
                )?;
            } else {
                step.writes.push(frame);
            }
        }
        Ok(())
    }

    pub(super) fn publish_child_events(
        &mut self,
        id: &str,
        mut events: Vec<Event>,
        step: &mut Step,
    ) {
        if events.iter().any(|event| {
            matches!(
                event,
                Event::Status { .. }
                    | Event::Waiting(_)
                    | Event::Models { .. }
                    | Event::TurnFinished { .. }
                    | Event::Ready(false)
            )
        }) && let Some(child) = self.children.get_mut(id)
        {
            child.remove_unloaded_notice(id, step);
            step.events.push(Event::Subagent {
                model: child.selected.clone(),
                waiting: Some(child.subagent_waiting),
                detail: Some(child.subagent_detail.clone()),
                id: id.into(),
                kind: String::new(),
                description: String::new(),
                status: child.subagent_status,
                background: None,
            });
        }
        // Client/RPC errors belong to the child too, but do not prove a
        // provider-marked failure. Genuine provider errors already carry
        // their provenance from the notification decoder. Preserve other
        // diagnostics as plain notices without changing lifecycle state.
        for event in &mut events {
            if let Event::Error { message, .. } = event {
                *event = session_notice(std::mem::take(message));
            }
        }
        // A block is the conversation's to show, whoever it stopped.
        step.events.extend(
            events
                .iter()
                .filter(|event| matches!(event, Event::PermissionDenied(_)))
                .cloned(),
        );
        step.events.extend(chat::child_events(id, events));
    }
    pub(super) fn remove_unloaded_notice(&mut self, id: &str, step: &mut Step) {
        if self.subagent_detail != chat::UNLOADED_CHILD_RUNNING
            && std::mem::take(&mut self.unloaded_notice_pending)
        {
            step.events.push(Event::SubagentItemsRemoved {
                id: id.into(),
                ids: vec![unloaded_notice_id(id)],
            });
        }
    }
    pub(super) fn finish_execution(
        &mut self,
        turn: &Value,
        step: &mut Step,
        publish_content: bool,
    ) -> Result<(), String> {
        let Some(execution) = self.execution.meta_mut() else {
            return Ok(());
        };
        let id = string(turn, "id")?;
        if execution.turn.is_none() {
            let limit_error = "Codex completed turns exceeded pending request correlation capacity";
            if !execution.early.contains_key(id) && execution.early.len() >= MAX_EARLY_TURNS {
                return Err(limit_error.into());
            }
            let retained_bytes: usize = execution
                .early
                .iter()
                .filter(|(other, _)| other.as_str() != id)
                .map(|(_, completed)| completed.encoded_bytes)
                .sum();
            let available = crate::agent_execution::MAX_RESULT_BYTES - retained_bytes;
            let encoded_bytes = encoded_len(turn, available).map_err(|_| limit_error.to_owned())?;
            execution.early.insert(
                id.to_owned(),
                EarlyCompletion {
                    turn: turn.clone(),
                    encoded_bytes,
                },
            );
            return Ok(());
        }
        if execution.turn.as_deref() != Some(id) {
            return Ok(());
        }
        let outcome = match turn["status"].as_str() {
            Some("completed") => crate::notifications::Kind::Succeeded,
            Some("failed") => crate::notifications::Kind::Failed,
            Some("interrupted") => crate::notifications::Kind::Cancelled,
            _ => return Err("Codex completed an accepted run with an unknown outcome".into()),
        };
        let execution = self.execution.take().unwrap();
        // An ACK can recover a completion whose content arrived before exact
        // execution binding. Ordinary completed frames already publish it.
        if publish_content {
            for value in array(turn, "items")? {
                if self.repeats_spawn(id, value) {
                    continue;
                }
                step.events
                    .extend(parse_item(value, true, id)?.into_iter().map(Event::Item));
            }
            if turn["error"]["message"].is_string() {
                step.events.push(Event::Error {
                    message: errors::error_report(&turn["error"]),
                    fatal: false,
                });
            }
        }
        execution_end(execution.run, outcome, step);
        Ok(())
    }

    /// Says which mode the thread has under this account, where the one it had
    /// before allowed more.
    fn tell_mode_left(&mut self, step: &mut Step) {
        let provider = crate::agent::Provider::Codex;
        let Some(left) = self.mode_left.take() else {
            return;
        };
        let now = self.reported_mode();
        if now.is_some_and(|now| allows_no_more(provider, now, &left)) {
            return;
        }
        let now = now.map_or_else(
            || chat::permission_mode::own(provider),
            |now| chat::permission_mode::label(provider, now).to_owned(),
        );
        let left = chat::permission_mode::label(provider, &left);
        step.events.push(session_notice(format!(
            "This chat changed accounts, and its permission mode is now {now}. Before that it was {left}. To go back, choose {left} as its permission mode."
        )));
    }

    /// The first queued prompt needs the catalog to resolve skill mentions
    /// into typed inputs. Attachment and catalog responses can arrive in
    /// either order; subsequent catalog refreshes leave the session usable.
    pub(super) fn finish_setup(&mut self, step: &mut Step) {
        if self.attached
            && !self.ready
            && !self
                .pending
                .values()
                .any(|pending| matches!(pending, Pending::Skills | Pending::Limits))
        {
            self.initializing = false;
            self.ready = true;
            if matches!(self.held_stop_target, Some(HeldStopTarget::Startup)) {
                if let Some(turn) = self.turn().map(str::to_owned) {
                    if let Err(message) = self.send_held_stop(turn, step) {
                        self.drop_held_stop(false, step);
                        step.events.push(Event::Error {
                            message,
                            fatal: false,
                        });
                    }
                } else if self.history_can_name_turn() {
                    self.held_stop_target = Some(HeldStopTarget::History);
                } else {
                    self.drop_held_stop(true, step);
                }
            }
            self.stop_goal_once_known(false, step);
            self.model_events(step);
            step.events.push(Event::Ready(true));
            self.goal_waits(step);
            self.tell_mode_left(step);
            if self.direct_input
                && let Err(message) = self.read_queue(step)
            {
                step.events.push(Event::Error {
                    message,
                    fatal: false,
                });
            }
        }
    }

    pub(super) fn read_queue(&mut self, step: &mut Step) -> Result<(), String> {
        if !self.queue_available || self.thread.is_none() {
            return Ok(());
        }
        if self
            .pending
            .values()
            .any(|pending| matches!(pending, Pending::QueueList(_)))
        {
            self.queue_stale = true;
            return Ok(());
        }
        self.queue_listing.clear();
        self.queue_inputs.clear();
        self.queue_cursors.clear();
        self.queue_stale = false;
        self.queue_empty = false;
        self.call(
            step,
            "thread/queue/list",
            json!({"threadId":self.thread, "limit":64}),
            Pending::QueueList(std::time::Instant::now()),
        )
    }

    /// Whether a message has nothing to wait for: no work, and no queue that
    /// it would go ahead of.
    pub(super) fn nothing_ahead(&self) -> bool {
        !self.activity.is_busy()
            && !self.compaction_pending()
            && self.submissions.next_queued().is_none()
            && !self.pending.values().any(|pending| {
                matches!(
                    pending,
                    Pending::QueueAdd(_) | Pending::QueueStart { .. } | Pending::QueueList(_)
                )
            })
    }

    pub(super) fn stop_queue(&mut self) {
        self.stopped = Some(Stopped {
            after: self.next_id,
            written: Vec::new(),
        });
    }

    /// Codex took up `request`, which starts a turn, and goes on to its queue
    /// after that one, unless a stop has been asked for since.
    pub(super) fn turn_taken_up(&mut self, request: &Value) {
        let number = request
            .as_str()
            .and_then(|id| id.strip_prefix("cagents-")?.parse::<u64>().ok());
        if let Some(stopped) = &self.stopped
            && number.is_some_and(|number| number > stopped.after)
        {
            self.stopped = None;
        }
    }

    pub(super) fn queue_after_turn(&mut self, interrupted: bool, step: &mut Step) {
        if interrupted {
            if self.stopped.is_none() {
                self.stop_queue();
            }
            self.read_stopped_queue(step);
        } else if !self.stop_unconfirmed() && !self.goals.may_have_begun() {
            // A goal can have begun another turn, which such a stop is for.
            self.stopped = None;
        }
    }

    /// Reads the queue, to start it if a message was written since the stop.
    pub(super) fn read_stopped_queue(&mut self, step: &mut Step) {
        if self
            .stopped
            .as_ref()
            .is_some_and(|stopped| !stopped.written.is_empty())
            && let Err(error) = self.read_queue(step)
        {
            tracing::debug!(%error, "Could not read the queue to start after a stop");
        }
    }

    /// Starts the queue if it holds a message written since the stop, now
    /// that all of it is listed. Codex goes on to the rest after that turn.
    fn start_stopped_queue(&mut self, step: &mut Step) -> Result<(), String> {
        let Some(stopped) = &self.stopped else {
            return Ok(());
        };
        if self.activity.is_busy()
            || !self.submissions.queued_any(&stopped.written)
            // Once answered, the queue is read again or a turn is stopped.
            || self.pending.values().any(|pending| {
                matches!(
                    pending,
                    Pending::QueueStart { .. }
                        | Pending::QueueDelete { .. }
                        | Pending::GoalStop { until: Some(_), .. }
                )
            })
        {
            return Ok(());
        }
        let id = self.submissions.next_queued().map(str::to_owned);
        self.call(
            step,
            "thread/queue/start",
            json!({"threadId":self.thread,"queuedSubmissionId":id}),
            Pending::QueueStart {
                since: std::time::Instant::now(),
                auto_id: id,
                early_completed: BTreeSet::new(),
                terminal_ids_overflowed: false,
                saw_start: false,
                saw_completion: false,
            },
        )
    }

    pub(super) fn queue_page(&mut self, result: &Value, step: &mut Step) -> Result<(), String> {
        for entry in array(result, "data")? {
            if self.queue_listing.len() >= chat::QueuedMessage::LIMIT {
                break;
            }
            let id = string(entry, "id")?.to_owned();
            let inputs = array(entry, "input")?;
            self.queue_inputs.push(hooks::Queued::read(entry)?);
            let mut parts = Vec::new();
            let mut attachments = Vec::new();
            let mut has_unnamed_image = false;
            let mut synthetic = std::collections::HashSet::new();
            let mut references = std::collections::HashMap::new();
            let mut unverified = std::collections::HashSet::new();
            for (index, pair) in inputs.windows(2).enumerate() {
                if pair[0]["type"] == "text"
                    && pair[1]["type"] != "image"
                    && let (Some(marker), Some(path)) =
                        (pair[0]["text"].as_str(), input_source(&pair[1]))
                    && super::super::image_references::claims(marker, &path)
                {
                    let path = path.as_str();
                    if let Some(reference) = super::super::image_references::restore(marker, path) {
                        synthetic.insert(index);
                        references.insert(index + 1, reference);
                    } else {
                        // A canonical owned-image claim is not a legacy local
                        // file. On another device the same path can mean
                        // different pixels; never offer it for edit/replay.
                        unverified.insert(index + 1);
                    }
                }
            }
            for (index, input) in inputs.iter().enumerate() {
                if synthetic.contains(&index) {
                    continue;
                }
                let file = (input["type"] == "text")
                    .then(|| {
                        input["text"]
                            .as_str()
                            .and_then(super::super::file_references::path)
                    })
                    .flatten();
                parts.push(match input["type"].as_str() {
                    Some("text") if file.is_none() => string(input, "text")?.to_owned(),
                    Some("localImage" | "text") => {
                        attachments.push(chat::Attachment {
                            path: if unverified.contains(&index) {
                                std::path::PathBuf::new()
                            } else if let Some(file) = file {
                                file.into()
                            } else {
                                string(input, "path")?.into()
                            },
                            reference: references.remove(&index),
                        });
                        continue;
                    }
                    Some("image") => {
                        let Some(name) = input["url"].as_str().and_then(image_url_file_name) else {
                            has_unnamed_image = true;
                            continue;
                        };
                        name
                    }
                    // A skill is named in the text it was queued with.
                    Some("skill") if inputs.iter().any(|input| input["type"] == "text") => continue,
                    Some("skill" | "mention") => format!(
                        "{}: {}",
                        input["type"].as_str().unwrap(),
                        input["name"].as_str().unwrap_or_default()
                    ),
                    _ => "Attachment".to_owned(),
                });
            }
            let preview = if has_unnamed_image
                && attachments.is_empty()
                && parts.iter().all(|part| part.trim().is_empty())
            {
                "Image".into()
            } else {
                parts.join("\n")
            };
            let mut message = chat::QueuedMessage::new(id, preview);
            // Only what the composer can hold again counts as the whole
            // message: one text, the skills that text names again when it is
            // sent, and local images.
            let texts = inputs
                .iter()
                .enumerate()
                .filter(|(index, input)| {
                    input["type"] == "text"
                        && !synthetic.contains(index)
                        && input["text"]
                            .as_str()
                            .and_then(super::super::file_references::path)
                            .is_none()
                })
                .map(|(_, input)| input)
                .collect::<Vec<_>>();
            let named = texts
                .first()
                .and_then(|input| input["text"].as_str())
                .map(|text| self.named_skills(text))
                .unwrap_or_default();
            message.editable &= unverified.is_empty()
                && texts.len() <= 1
                && inputs.iter().all(|input| match input["type"].as_str() {
                    Some("text" | "localImage") => true,
                    Some("skill") => named.iter().any(|(name, path)| {
                        input["name"].as_str() == Some(name) && input["path"].as_str() == Some(path)
                    }),
                    _ => false,
                });
            message.attachments = attachments;
            self.queue_listing.push(message);
        }
        if let Some(cursor) = result["nextCursor"].as_str() {
            if cursor.len() > 4096
                || !self.queue_cursors.insert(cursor.to_owned())
                || self.queue_cursors.len() > chat::QueuedMessage::LIMIT
            {
                return Err("Codex returned an invalid queue pagination cursor".into());
            }
            self.call(
                step,
                "thread/queue/list",
                json!({"threadId":self.thread, "limit":64, "cursor":cursor}),
                Pending::QueueList(std::time::Instant::now()),
            )?;
        } else if self.queue_stale {
            self.read_queue(step)?;
        } else {
            self.queue_empty = self.queue_listing.is_empty();
            self.submissions
                .listed(std::mem::take(&mut self.queue_inputs));
            step.events
                .push(Event::QueueChanged(std::mem::take(&mut self.queue_listing)));
            self.tell_blocked_messages(step)?;
            self.start_stopped_queue(step)?;
        }
        Ok(())
    }

    /// What a fork of this thread is told, but for where it ends. Codex would
    /// start it on the account's default model, effort and speed, and without
    /// word of the project's trust and modes. Its permission mode is set once it
    /// is made, by [`Self::fork_made`].
    pub(super) fn fork_params(&self) -> Value {
        let mut params = json!({
            "threadId": self.thread,
            "excludeTurns": true,
            "model": self.selected,
            "serviceTier": self.service_tier.as_deref().filter(|tier| *tier != "default"),
        });
        // The branch has the modes of its source, as a resumed one has.
        self.settle_project(&mut params, false);
        // Codex before 0.149 gives it the account's reviewer instead, which can
        // be Codex itself where the person answers here.
        if let Some(reviewer) = self.confirmed_policy.reviewer() {
            params["approvalsReviewer"] = reviewer.clone();
        }
        if let Some(effort) = &self.reasoning {
            params["config"][REASONING_EFFORT_KEY] = json!(effort);
        }
        params
    }

    /// Start or resume the thread, and ask for what goes with it.
    pub(super) fn attach_thread(&mut self, step: &mut Step) -> Result<(), String> {
        self.find_settings();
        // Only the configuration tells of a permission profile, so with these
        // it goes on once that was read.
        if self.opening.is_none() {
            self.attach(None, step)?;
        }
        self.call(step, "model/list", json!({"limit":100}), Pending::Models)?;
        self.read_config(step)?;
        self.skills(step)
    }

    pub(super) fn read_config(&mut self, step: &mut Step) -> Result<(), String> {
        self.confirmed_policy.config_asked();
        // Configuration layers - the home's, the project's,
        // profiles and overrides - are Codex's to resolve.
        self.call(
            step,
            "config/read",
            json!({"includeLayers":self.trusts_project(),"cwd":self.cwd}),
            Pending::Config,
        )
    }

    pub(super) fn call(
        &mut self,
        step: &mut Step,
        method: &str,
        params: Value,
        pending: Pending,
    ) -> Result<(), String> {
        if self.pending.len() >= MAX_PENDING {
            return Err("Too many outstanding Codex requests".into());
        }
        self.next_id = self
            .next_id
            .checked_add(1)
            .ok_or("Codex request ID overflow")?;
        let id = format!("cagents-{}", self.next_id);
        self.pending.insert(json!(id).to_string(), pending);
        step.writes
            .push(json!({"id":id,"method":method,"params":params}));
        Ok(())
    }
    pub(super) fn capabilities(&self) -> Capabilities {
        let model = self
            .selected
            .as_ref()
            .and_then(|id| self.models.iter().find(|model| &model.id == id));
        Capabilities {
            steer: self.ready && self.direct_input,
            queue: self.ready && self.direct_input && self.queue_available,
            // Any file can go by its path; whether an image goes as pixels
            // is up to the model (see `reads_images`).
            attachments: self.direct_input,
            compact: self.ready && self.direct_input,
            model_selection: self.direct_input && !self.models.is_empty(),
            fast_mode: self.ready
                && self.direct_input
                && (self.service_tier.as_deref() == Some("fast")
                    || self
                        .selected
                        .as_ref()
                        .is_some_and(|model| self.fast_models.contains(model))),
            reasoning_selection: self.direct_input
                && model.is_some_and(|m| !m.reasoning.is_empty()),
            // The thread's own pair stays offered beside the named modes, so
            // that it reads as chosen and can be chosen again.
            permission_modes: if self.direct_input {
                let mut modes: Vec<String> = NAMED_MODES
                    .iter()
                    .map(|(name, _, _)| (*name).to_owned())
                    .collect();
                for mode in self.modes_in_use() {
                    if !modes.contains(mode) {
                        modes.push(mode.clone());
                    }
                }
                chat::permission_mode::in_order(crate::agent::Provider::Codex, modes)
            } else {
                Vec::new()
            },
            skill_reach: SkillReach::Anywhere,
            branch: self.direct_input,
            queue_remove: self.queue_available
                && !self.queue_delete_unsupported
                && self.direct_input,
            queue_start: self.queue_available && self.direct_input,
            stop_subagent: self.ready,
            side_questions: self.ready
                && self.direct_input
                && !self.is_child
                && !self.samples_unsupported,
            ..Capabilities::default()
        }
    }
    /// Ask `/btw` with Codex's own side sample: the model reads the thread as
    /// it stands, even mid-turn, and answers without the reply entering it.
    pub(super) fn side_question(
        &mut self,
        question: chat::SideQuestion,
        step: &mut Step,
    ) -> Result<(), String> {
        if !self.capabilities().side_questions {
            return Err(if self.samples_unsupported {
                CODEX_SAMPLES_UNSUPPORTED.to_owned()
            } else {
                chat::SideQuestion::unavailable(crate::agent::Provider::Codex)
            });
        }
        question.validate()?;
        let Some(turn) = self.latest_turn.clone() else {
            return Err("Codex can answer side questions once the conversation has started. Send a message first.".into());
        };
        let id = question.id.clone();
        self.call(
            step,
            "thread/sample",
            json!({
                "threadId": self.thread,
                "expectedTurnId": turn,
                "prompt": side_prompt(&question),
                "allowInProgressTurn": true,
            }),
            Pending::SideQuestion { id, turn },
        )
    }

    pub(super) fn reread_side_source(&mut self, turn: &str, step: &mut Step) -> Result<(), String> {
        if self.latest_turn.as_deref() != Some(turn)
            || self.pending.values().any(|pending| {
                matches!(pending, Pending::SideSource { stale_evidence, .. }
                    if *stale_evidence == self.latest_turn_evidence)
            })
        {
            return Ok(());
        }
        self.call(
            step,
            "thread/turns/list",
            json!({"threadId": self.thread, "limit": 1, "sortDirection": "desc", "itemsView": "notLoaded"}),
            Pending::SideSource {
                source_order: self.next_id.saturating_add(1),
                stale_evidence: self.latest_turn_evidence,
            },
        )
    }

    pub(super) fn observe_latest_turn_page(&mut self, page: &Value, source_order: u64) {
        if source_order > self.latest_turn_evidence
            && let Some(id) = page["data"].get(0).and_then(|turn| turn["id"].as_str())
            && !id.is_empty()
        {
            self.latest_turn = Some(id.into());
            self.latest_turn_evidence = source_order;
            self.goals.turn_began();
            for item in page["data"][0]["items"].as_array().into_iter().flatten() {
                self.goals.turn_item(item);
            }
        }
    }
    /// Ask the account's server which skills apply to this conversation's
    /// directory.
    ///
    /// The catalog is per directory, not per account, so it is requested with
    /// the thread's own working directory and requested again whenever the
    /// server reports that the watched skill files changed.
    pub(super) fn skills(&mut self, step: &mut Step) -> Result<(), String> {
        // One catalog request at a time. A watcher over a churning skills
        // directory sends a burst of invalidations, and a request per
        // invalidation would fill the pending map and fail the conversation
        // over a completion list.
        if self
            .pending
            .values()
            .any(|pending| matches!(pending, Pending::Skills))
        {
            self.skills_stale = true;
            return Ok(());
        }
        self.skills_stale = false;
        let cwd = self.cwd.clone();
        self.call(step, "skills/list", json!({"cwds":[cwd]}), Pending::Skills)
    }
    /// The effort chosen with `model`, or the one its catalog entry names.
    pub(super) fn chosen_reasoning(&self, model: &str) -> Option<String> {
        self.reasoning
            .clone()
            .or_else(|| self.default_reasoning.get(model).cloned())
    }
    /// Says that the chosen model waits for a turn the reader starts.
    pub(super) fn choice_waits(&self) -> Event {
        self.status_event(
            self.activity.is_busy(),
            "Model/reasoning selection will apply to your next new turn, not the running turn"
                .into(),
        )
    }
    /// Asks for the chosen model and effort in the running turn as well.
    ///
    /// The choice is staged for the next turn whatever comes of this: Codex
    /// takes it into a turn only where its `step_model_switching` feature is
    /// on and the turn allows it. Until it says so, the running turn is shown
    /// with the model it started with.
    pub(super) fn change_running_model(&mut self, step: &mut Step) {
        let (Some(turn), Some(model)) = (
            self.confirmed_turn().map(str::to_owned),
            self.selected.clone(),
        ) else {
            return;
        };
        let reasoning = self.chosen_reasoning(&model);
        // Codex reads no effort as the one the turn has, so a default it
        // hasn't named can't be asked for.
        if reasoning.is_none()
            && self
                .models
                .iter()
                .any(|known| known.id == model && !known.reasoning.is_empty())
        {
            return;
        }
        let asked = self
            .pending
            .values()
            .any(|pending| matches!(pending, Pending::TurnModel { .. }));
        if !asked
            && self.running_model.as_ref() == Some(&model)
            && self.running_reasoning == reasoning
        {
            return;
        }
        let mut params = json!({"threadId":self.thread,"turnId":turn,"model":model});
        if let Some(effort) = &reasoning {
            params["effort"] = json!(effort);
        }
        if let Err(error) = self.call(
            step,
            "turn/settings/update",
            params,
            Pending::TurnModel {
                turn,
                model,
                reasoning,
            },
        ) {
            tracing::debug!(error, "Could not ask for the model in the running turn");
        }
    }
    /// Codex took `model` into the rest of `turn`.
    pub(super) fn running_model_changed(
        &mut self,
        turn: &str,
        model: String,
        reasoning: Option<String>,
        step: &mut Step,
    ) {
        if let Some((_, priced, _)) = self.turn_pricing.iter_mut().find(|(id, _, _)| id == turn) {
            *priced = Some(model.clone());
        }
        if self.confirmed_turn() != Some(turn) || self.model_turn.as_deref() != Some(turn) {
            return;
        }
        self.running_model = Some(model);
        self.running_reasoning = reasoning;
        self.active_model_event(step);
        step.events.push(self.status_event(
            true,
            "The chosen model applies to the rest of this turn".into(),
        ));
    }
    /// What the model picker calls the model `id`.
    pub(super) fn model_label<'a>(&'a self, id: &'a str) -> &'a str {
        self.models
            .iter()
            .find(|model| model.id == id)
            .map_or(id, |model| model.label.as_str())
    }
    pub(super) fn active_model_event(&self, step: &mut Step) {
        step.events
            .push(Event::ActiveModel(self.running_model.as_ref().map(|id| {
                chat::ActiveModel {
                    id: id.clone(),
                    label: self.model_label(id).to_owned(),
                    reasoning: self.running_reasoning.clone(),
                    default_reasoning: self.default_reasoning.get(id).cloned(),
                    aliases: Vec::new(),
                }
            })));
    }
    /// Report the thread's permission mode, and the modes it offers, which
    /// include a pair that isn't one of the named modes.
    pub(super) fn report_permission_mode(&mut self, mode: Option<String>, step: &mut Step) {
        let offered = self.capabilities();
        self.permission_mode.clone_from(&mode);
        if self
            .mode_unreported
            .as_ref()
            .is_some_and(|(taken, _)| Some(taken) == mode.as_ref())
        {
            self.mode_unreported = None;
        }
        // A turn under way can have less than the thread has by now.
        let shown = self.mode_shown().map(str::to_owned);
        step.events.push(Event::PermissionMode(shown));
        self.tell_let_go(step);
        let offers = self.capabilities();
        if offers != offered {
            step.events.push(Event::Capabilities(offers));
        }
    }
    pub(super) fn model_events(&self, step: &mut Step) {
        step.events.push(Event::Models {
            acp_reasoning_observed: None,
            models: self.models.clone(),
            selected: self.selected.clone(),
            reasoning: self.reasoning.clone(),
        });
        self.active_model_event(step);
        step.events.push(Event::Capabilities(self.capabilities()));
        self.fast_mode_event(step);
    }
    pub(super) fn fast_mode_event(&self, step: &mut Step) {
        step.events.push(Event::FastMode(chat::FastMode {
            state: if self.service_tier.as_deref() == Some("fast") {
                chat::FastModeState::On
            } else {
                chat::FastModeState::Off
            },
            disabled_reason: None,
        }));
    }
    pub(super) fn remember_turn_pricing(
        &mut self,
        id: &str,
        model: Option<String>,
        tier: Option<String>,
    ) {
        if self.turn_pricing.iter().any(|(turn, _, _)| turn == id) {
            return;
        }
        if self.turn_pricing.len() >= 32 {
            self.turn_pricing.pop_front();
        }
        self.turn_pricing.push_back((id.into(), model, tier));
    }
    pub(super) fn remember_model_turn(&mut self, id: &str) {
        if self.recent_model_turns.iter().any(|turn| turn == id) {
            return;
        }
        if self.recent_model_turns.len() >= 32 {
            self.recent_model_turns.pop_front();
        }
        self.recent_model_turns.push_back(id.to_owned());
    }
    /// Whether the turn `id` is one this conversation knew before whatever it
    /// has asked for and not yet seen begin. It can still end after that.
    pub(super) fn knew_turn(&self, id: &str) -> bool {
        self.turn_boundary.current() == Some(id)
            || self.latest_turn.as_deref() == Some(id)
            || self.recent_model_turns.iter().any(|turn| turn == id)
    }
    pub(super) fn bind_model_turn(&mut self, id: &str) {
        self.remember_model_turn(id);
        if self.model_turn.as_deref() != Some(id) {
            self.model_turn_settled = false;
        }
        self.model_turn = Some(id.to_owned());
    }
    pub(super) fn history(
        &mut self,
        step: &mut Step,
        cursor: Option<String>,
    ) -> Result<(), String> {
        if !self.materialized {
            return Ok(());
        }
        if self.history_loading {
            return Err("Codex history is already loading".into());
        }
        let earlier = cursor.is_some();
        let initial_notification_binding = (!self.history_initialized
            && self.turn_boundary.current().is_none())
        .then_some((self.lifecycle_revision, self.notification_revision));
        let adoption_binding =
            (!earlier).then_some((self.lifecycle_revision, self.notification_revision));
        self.call(step, "thread/turns/list", json!({"threadId":self.thread,"cursor":cursor,"limit":20,"sortDirection":"desc","itemsView":"full"}), Pending::History { earlier, source_order: self.next_id.saturating_add(1), initial_notification_binding, adoption_binding })?;
        self.history_loading = true;
        step.events.push(if earlier {
            Event::HistoryLoading(true)
        } else {
            Event::LatestHistoryStarted
        });
        Ok(())
    }
    /// Re-reads the thread's metadata and its history.
    ///
    /// An outstanding page finishes first, followed by one newest-page reread.
    /// Repeated refreshes coalesce instead of issuing competing requests. This
    /// also lets a compaction acknowledgement refresh history without failing
    /// merely because the reader was loading an older page.
    pub(super) fn reread(&mut self, step: &mut Step) -> Result<(), String> {
        if self.history_loading {
            self.history_refresh = true;
            return Ok(());
        }
        // Reading a thread that isn't loaded would tell only that.
        if !self.unloaded {
            self.call(
                step,
                "thread/read",
                json!({"threadId":self.thread,"includeTurns":false}),
                Pending::ReadThread {
                    name_revision: self.name_revision,
                    activity_revision: (self.lifecycle_revision, self.notification_revision),
                },
            )?;
        }
        self.history(step, None)
    }
    pub(super) fn finish_history(&mut self, step: &mut Step) -> Result<(), String> {
        self.history_loading = false;
        if std::mem::take(&mut self.history_refresh) {
            self.reread(step)
        } else {
            step.events.push(Event::HistoryLoading(false));
            Ok(())
        }
    }
    /// Whether to hold `item`, parsed from `value`, for the deltas Codex may
    /// still write into it. Past the bound a running item goes unheld instead
    /// of failing the session: it loses only its streamed output, which its
    /// completion then supplies whole.
    pub(super) fn tracks(&self, value: &Value, item: &Item) -> bool {
        streams_updates(value, &item.content)
            && (self.active_items.len() < MAX_ACTIVE_ITEMS
                || self.active_items.contains_key(&item.id))
    }
    /// A native snapshot and its clipping/terminal decoder state have the same
    /// owner. Replacement starts a new decoder and installs the window produced
    /// by parsing THAT snapshot. History only seeds an absent active item.
    pub(super) fn track_snapshot_item(
        &mut self,
        value: &Value,
        item: &Item,
        window: Option<OutputWindow>,
        replace: bool,
    ) {
        if self.tracks(value, item) {
            if replace || !self.active_items.contains_key(&item.id) {
                self.output_streams.remove(&item.id);
                self.output_windows.remove(&item.id);
                if value["type"] == "commandExecution" {
                    let raw = value["aggregatedOutput"].as_str().unwrap_or_default();
                    self.output_streams.insert(
                        item.id.clone(),
                        super::super::terminal_output::Stream::from_snapshot(raw),
                    );
                }
                if let Some(window) = window {
                    self.output_windows.insert(item.id.clone(), window);
                }
                self.active_items.insert(item.id.clone(), item.clone());
                self.unknown_kinds
                    .retain(|id, _| self.active_items.contains_key(id));
                self.unknown_kinds
                    .insert(item.id.clone(), unknown_kinds(value));
            }
        } else {
            self.active_items.remove(&item.id);
            self.output_streams.remove(&item.id);
            self.output_windows.remove(&item.id);
        }
    }
    /// An idle thread says nothing about whether its last turn succeeded.
    /// Recover that outcome from the latest page, never an older page or while
    /// live work is running. Buffered live notifications are replayed afterward.
    pub(super) fn child_history_outcome(&mut self, turn: Option<&Value>, step: &mut Step) {
        if !self.is_child
            || self.activity.is_busy()
            || self.subagent_detail == chat::UNLOADED_CHILD_RUNNING
        {
            return;
        }
        let Some(turn) = turn else {
            return;
        };
        let (status, detail) = match agent_status(&turn["status"]) {
            // A turn a thread at rest never ended: the server running it
            // went away first.
            Some(ToolStatus::Running) if self.subagent_status == Some(ToolStatus::Failed) => return,
            Some(ToolStatus::Running) => (ToolStatus::Stopped, String::new()),
            Some(status) => (status, turn_detail(&turn["status"])),
            None => return,
        };
        if self.subagent_status == Some(status) {
            return;
        }
        self.subagent_status = Some(status);
        self.subagent_waiting = false;
        self.subagent_detail = detail.clone();
        step.events.push(Event::Status {
            busy: false,
            detail,
        });
    }

    pub(super) fn page(
        &mut self,
        page: &Value,
        step: &mut Step,
        earlier: bool,
    ) -> Result<Option<String>, String> {
        let mut items = Vec::new();
        let turns = array(page, "data")?;
        // Children whose nickname this page set. The page is read oldest
        // first, so a later call on it may advance that name. A name known
        // before the page stands: it came from a listing, a live
        // notification or a newer page, or, when the latest page is read
        // again, from that page's earlier reading.
        let mut named = std::collections::BTreeSet::new();
        for turn in turns.iter().rev() {
            let turn_id = string(turn, "id")?;
            let active = turn["status"] == "inProgress";
            // The transcript holds this turn's messages under their live IDs,
            // by which these copies can't be matched. A turn known only from
            // pages is numbered alike each time, so its rows still merge.
            let seen = self.live_turns.contains(turn_id);
            let shown = self.renumbers_items && seen;
            let first = items.len();
            // Codex keeps a message steered into a turn among that turn's
            // items, after what the agent had done by then.
            let mut placing = crate::chat::turn_work::TurnWork::default();
            placing.begin();
            if turn["itemsView"]
                .as_str()
                .is_some_and(|view| view != "full")
            {
                return Err("Codex did not return full turn items as requested; history cannot be hydrated safely".into());
            }
            for value in array(turn, "items")? {
                if !active
                    && value["type"] == "userMessage"
                    && let Some(label) = value["content"]
                        .as_array()
                        .into_iter()
                        .flatten()
                        .find_map(|input| input["text"].as_str())
                        .and_then(crate::account::clean_label)
                    && !self.branch_points.iter().any(|point| point.id == turn_id)
                    && self.branch_points.len() < 128
                {
                    self.branch_points.push(chat::BranchPoint {
                        id: turn_id.into(),
                        label,
                    });
                }
                if value["type"] == "collabAgentToolCall" {
                    for id in value["receiverThreadIds"]
                        .as_array()
                        .into_iter()
                        .flatten()
                        .filter_map(Value::as_str)
                        .take(32)
                    {
                        let mut metadata = value["agentsStates"][id].clone();
                        // History describes the child at the time of this call.
                        // A live subscription or prior hydration owns its current
                        // outcome; paging an old spawn must not restart it.
                        if (self.children.contains_key(id) || self.listed_unloaded.contains_key(id))
                            && let Some(metadata) = metadata.as_object_mut()
                        {
                            metadata.remove("status");
                            metadata.remove("model");
                        }
                        if self.discover_child_named(
                            id,
                            &metadata,
                            ChildName::Recorded,
                            named.contains(id),
                            step,
                        )? {
                            named.insert(id.to_owned());
                        }
                    }
                }
                if value["type"] == "subAgentActivity"
                    && let Some(parent) = self.thread.clone()
                {
                    let child = value["agentThreadId"].as_str().unwrap_or_default();
                    if self.discover_activity_child(
                        value,
                        &parent,
                        ChildName::Recorded,
                        named.contains(child),
                        step,
                    )? {
                        named.insert(child.to_owned());
                    }
                }
                if active {
                    // A turn still running when this conversation attached:
                    // its later diffs must not show again what these did.
                    self.note_file_change(turn_id, value, step);
                }
                let mut windows = BTreeMap::new();
                let parsed = if (shown && is_numbered(value)) || self.repeats_spawn(turn_id, value)
                {
                    Vec::new()
                } else {
                    parse_item_with_windows(value, !active, turn_id, |id, window| {
                        windows.insert(id.to_owned(), window);
                    })?
                };
                for mut item in parsed {
                    placing.place_item(&mut item, false);
                    self.show_stopped(&mut item);
                    // Its turn ended, which is all history knows of it.
                    if self.terminals.holds(&item.id)
                        && let Some(running) = self.active_items.get(&item.id)
                    {
                        item.content.clone_from(&running.content);
                    }
                    if active && self.activity.is_busy() {
                        // Completed history releases an unseen completion;
                        // live history cannot replace a more recent stream.
                        self.track_snapshot_item(value, &item, windows.remove(&item.id), false);
                    }
                    items.push(item);
                }
            }
            if turn["status"] == "interrupted" {
                let mut marker = stopped_marker(turn_id);
                if self.stopped_by_updates.contains(turn_id) {
                    chat::explain_stop(&mut marker, chat::STOPPED_BY_UPDATE_NOTICE);
                } else if let Some(cause) = self.stop_causes().get(&marker.id) {
                    chat::attribute_stop(&mut marker, cause);
                }
                items.push(marker);
            }
            // A failure this child was seen to end on is in its transcript
            // already, with details its history doesn't keep.
            if turn["status"] == "failed"
                && turn["error"].is_object()
                && !self
                    .child_failure
                    .as_ref()
                    .is_some_and(|(turn, _)| turn == turn_id)
            {
                items.push(failed_marker(turn_id, errors::error_report(&turn["error"])));
            }
            // What this process saw of a turn has better times already.
            if !active && !seen {
                date_turn(&mut items[first..], turn);
            }
        }
        // Only now is the page known to be valid. One refused above shows
        // nothing, and is read again.
        self.live_turns.extend(
            turns
                .iter()
                .filter(|turn| turn["status"] == "inProgress")
                .filter_map(|turn| turn["id"].as_str())
                .map(str::to_owned),
        );
        if !earlier {
            self.child_history_outcome(turns.first(), step);
        }
        // Refreshing the live end must not rewind the older-history traversal
        // through pages already cached. Commit only after validating the page;
        // a failed decode must preserve the cursor the reader can retry.
        if !earlier
            && !self.history_initialized
            && !self.is_child
            && page["nextCursor"].is_string()
            && let Some(id) = &self.thread
            && let Some(title) = rollout::opening_title(&self.expected_home, id)
        {
            step.events.push(Event::OpeningTitle(title));
        }
        if !earlier
            && !self.history_initialized
            && !self.is_child
            && !self.received_live_plan
            && let Some(id) = &self.thread
            && let Some(steps) = rollout::last_turn_plan(&self.expected_home, id)
        {
            step.events.push(Event::Plan { steps });
        }
        if earlier || !self.history_initialized {
            self.cursor = page["nextCursor"].as_str().map(str::to_owned);
            self.history_initialized = true;
        }
        // Codex pages its turns by cursor alone and never says how many are
        // left, so the reader is shown that earlier history exists, not how
        // much of it.
        step.events.push(if earlier {
            Event::History {
                items,
                has_earlier: self.cursor.is_some(),
                unfetched: None,
            }
        } else {
            Event::LatestHistory {
                items,
                has_earlier: self.cursor.is_some(),
                unfetched: None,
            }
        });
        step.events
            .push(Event::BranchPoints(self.branch_points.clone()));
        turns
            .first()
            .filter(|turn| turn["status"] == "inProgress")
            .map(|turn| string(turn, "id").map(str::to_owned))
            .transpose()
    }
    /// Whether the selected model takes images as input.
    pub(super) fn reads_images(&self) -> bool {
        self.selected
            .as_ref()
            .and_then(|id| self.modalities.get(id))
            .is_some_and(|m| m.iter().any(|m| m == "image"))
    }
    /// The turn input for `text` and its attachments. An image goes as a
    /// `localImage`, which Codex reads itself, when the model takes images;
    /// any other file, and an image for a model that takes none, goes by its
    /// absolute path, which the agent opens with its own tools. Codex's
    /// read-only and workspace-write sandboxes both read the whole disk, so
    /// a file outside the workspace is still within reach.
    pub(super) fn input(
        &self,
        text: String,
        attachments: Vec<Attachment>,
    ) -> Result<Vec<Value>, String> {
        let mut input = Vec::with_capacity(1 + attachments.len());
        // Each skill the text names goes with it as an input of its own, as
        // Codex's own composer sends one: the text names a skill only by its
        // name, which loads nothing when two skills share it.
        let attachments = super::super::image_references::ordered(&text, &attachments)?;
        let skills = self.named_skills(&text);
        if !text.is_empty() {
            input.push(json!({"type":"text","text":text}));
        }
        input.extend(
            skills
                .into_iter()
                .map(|(name, path)| json!({"type":"skill","name":name,"path":path})),
        );
        for attachment in attachments {
            let attachment = crate::chat::attachment_assets::resolve(attachment)?;
            let path = super::super::file_references::absolute(&self.cwd, &attachment.path);
            if !path.is_file() {
                return Err(format!("Attachment is not a file: {}", path.display()));
            }
            // Codex wraps the pixels in its own tag naming the path; a stored
            // image sent by its path keeps its label beside the path.
            if let Some(reference) = &attachment.reference {
                input.push(
                    json!({"type":"text","text":super::super::image_references::caption(reference)?}),
                );
            }
            // Codex reads the image itself; one whose header doesn't read
            // goes by its path rather than failing the turn.
            if crate::chat::is_image_path(&path)
                && self.reads_images()
                && super::super::file_references::image_file_type(&path, u32::MAX).is_some()
            {
                input.push(json!({"type":"localImage","path":path.to_str().ok_or("Attachment path is not UTF-8")?}));
            } else {
                input.push(
                    json!({"type":"text","text":super::super::file_references::caption(&path)?}),
                );
            }
        }
        if input.is_empty() {
            return Err("Enter a message or attach a file".into());
        }
        Ok(input)
    }
    /// The catalog's skills `text` names, each once, the way Codex reads
    /// them: a `[$name](path)` link names the skill at that path, and a bare
    /// `$name` the one skill of that name, if only one has it.
    pub(super) fn named_skills(&self, text: &str) -> Vec<(&str, &str)> {
        let mut named: Vec<(&str, &str)> = Vec::new();
        for mention in skill_mentions(text) {
            let skill = match mention {
                Mention::Linked(path) => self
                    .skill_paths
                    .iter()
                    .find(|(_, known)| known == path)
                    .or_else(|| {
                        let resolved = std::fs::canonicalize(path).ok()?;
                        self.skill_paths.iter().find(|(_, known)| {
                            std::fs::canonicalize(known).is_ok_and(|known| known == resolved)
                        })
                    }),
                Mention::Named(name) => {
                    let mut matching = self.skill_paths.iter().filter(|(known, _)| known == name);
                    match (matching.next(), matching.next()) {
                        (Some(skill), None) => Some(skill),
                        _ => None,
                    }
                }
            };
            if let Some((name, path)) = skill
                && !named.iter().any(|(_, known)| known == path)
            {
                named.push((name, path));
            }
        }
        named
    }
    pub(super) fn disconnect_thread(&mut self, method: &str, scoped: bool, step: &mut Step) {
        // Close revokes current notification ownership. Pending exact
        // managed outcomes may still settle independently at their ACK.
        self.notification_revision = self.notification_revision.wrapping_add(1);
        let turn = self.turn().unwrap_or("closed").to_owned();
        self.turn_boundary.retire();
        self.history_turn = None;
        self.named_turn = None;
        self.interrupted_turn = None;
        self.queue_starting = false;
        self.disconnected = true;
        let dropped_stop = self.held_stop == HeldStop::Waiting;
        if dropped_stop {
            self.held_stop = HeldStop::Dropped;
            self.held_stop_target = None;
            self.interrupted = InterruptedTurn::Ended;
        }
        self.ready = false;
        self.attached = false;
        // Nothing of its queue is started any more.
        self.stopped = None;
        self.subagent_waiting = false;
        self.subagent_detail = if method == "thread/deleted" {
            "Removed by Codex"
        } else {
            "Agent disconnected"
        }
        .into();
        step.events.push(Event::Ready(false));
        let interrupted = self.activity.is_busy();
        self.activity.end_turn();
        self.activity.set_reserved(false);
        if dropped_stop && !self.is_child {
            step.events.push(Event::Status {
                busy: false,
                detail: self.subagent_detail.clone(),
            });
        }
        // Nothing more comes of what it had under way.
        if let Err(error) = self.messages_abandoned(&turn, step) {
            tracing::debug!(%error, "Could not show a message Codex didn't record");
        }
        self.stop_active_items(step);
        self.outage_unanswered(None, step);
        self.compaction.reset();
        if scoped
            && self
                .tracked_compaction
                .take()
                .is_some_and(|compaction| compaction.report)
        {
            step.compaction = Some(crate::agent_execution::CompactionOutcome::Failed(
                "Codex closed the thread before confirming compaction".into(),
            ));
        }
        self.subagent_status = Some(
            self.subagent_status
                .filter(|status| *status != ToolStatus::Running)
                .unwrap_or(ToolStatus::Stopped),
        );
        self.lifecycle_revision = self.lifecycle_revision.saturating_add(1);
        self.invalidate(step);
        if !self.is_child {
            step.events.push(Event::Error {
                message: if method == "thread/deleted" {
                    "Codex deleted this conversation."
                } else {
                    "Codex closed this conversation. Reconnect to go on with it."
                }
                .into(),
                fatal: true,
            });
        } else if interrupted {
            // Codex also closes a child's thread once its work is
            // done; only a close that cut work short is news, and the
            // child has no reconnect of its own to point at.
            step.events.push(session_notice(
                if method == "thread/deleted" {
                    "Codex removed this agent before it finished"
                } else {
                    "Codex closed this agent before it finished"
                }
                .into(),
            ));
        }
    }

    pub(super) fn invalidate(&mut self, step: &mut Step) {
        for id in std::mem::take(&mut self.requests).into_keys() {
            step.events.push(Event::RequestResolved { id });
        }
    }
    pub(super) fn retire_child_tree(&mut self, root: &str, method: &str, step: &mut Step) {
        let threads = {
            // Include catalog-only descendants and live children beyond the
            // lineage cache. A visited set also handles cyclic metadata.
            let mut descendants = BTreeMap::<&str, Vec<&str>>::new();
            for (id, known) in &self.child_lineage {
                if let Some(parent) = known.parent.as_deref() {
                    descendants.entry(parent).or_default().push(id);
                }
            }
            for (id, child) in &self.children {
                if let Some(parent) = child.parent_child.as_deref()
                    && !self.child_lineage.contains_key(id)
                {
                    descendants.entry(parent).or_default().push(id);
                }
            }
            let mut threads = BTreeSet::new();
            let mut visit = vec![root];
            while let Some(id) = visit.pop() {
                if threads.insert(id.to_owned())
                    && let Some(children) = descendants.get(id)
                {
                    visit.extend(children);
                }
            }
            threads
        };
        self.clear_child_requests(|thread| threads.contains(thread), step);
        self.waiting_child_resumes.retain(|parent, waiting| {
            waiting.retain(|id| !threads.contains(id));
            !threads.contains(parent) && !waiting.is_empty()
        });
        for pending in self.pending.values_mut() {
            match pending {
                Pending::ChildResume(child)
                | Pending::ChildRpc { child, .. }
                | Pending::StopChild(child)
                    if threads.contains(child) =>
                {
                    *pending = Pending::RetiredChild;
                }
                _ => {}
            }
        }
        for id in threads {
            let last_seen_running = self
                .listed_unloaded
                .remove(&id)
                .is_some_and(|child| child.status == ToolStatus::Running);
            let buffered = self.child_buffer.remove(&id).unwrap_or_default();
            if let Some(child) = self.children.get_mut(&id) {
                // Preserve activity received before the deletion, even if
                // history hydration had not caught up. Its follow-up RPCs
                // have no thread left to read.
                let mut content = Step::default();
                for frame in buffered.frames {
                    match child.receive_frame(frame) {
                        Ok(observed) => content.events.extend(observed.events),
                        Err(error) => {
                            tracing::debug!(%error, "Could not replay deleted Codex child's activity")
                        }
                    }
                }
                let method = if id == root { method } else { "thread/closed" };
                child.disconnect_thread(method, true, &mut content);
                self.publish_child_events(&id, content.events, step);
                self.children.remove(&id);
            } else if last_seen_running {
                step.events.push(Event::Subagent {
                    id: id.clone(),
                    status: Some(ToolStatus::Stopped),
                    waiting: Some(false),
                    detail: Some(chat::UNLOADED_CHILD.into()),
                    kind: String::new(),
                    description: String::new(),
                    background: None,
                    model: None,
                });
            }
            if id != root && !self.is_deleted_child(&id) {
                Self::remember_deletion(&mut self.deleted_children, &id);
            }
            if let Some(known) = self.child_lineage.get_mut(&id) {
                known.deleted = true;
            }
        }
        Self::remember_deletion(&mut self.deleted_children, root);
    }

    pub(super) fn clear_child_requests(
        &mut self,
        matches_thread: impl Fn(&str) -> bool,
        step: &mut Step,
    ) {
        // The parent owns all routed requests, even during child hydration.
        self.requests.retain(|id, request| {
            if request.frame["params"]["threadId"]
                .as_str()
                .is_some_and(&matches_thread)
            {
                step.events.push(Event::RequestResolved { id: id.clone() });
                false
            } else {
                true
            }
        });
    }
    /// What the item a file change approval names would change. The request
    /// itself says only which item it asks about, and Codex starts the item
    /// before it asks. A child's items are its own, and while its history
    /// loads they wait beside it. Beside them are the places of those whose
    /// kind this version doesn't know, with the kind as Codex gave it.
    pub(super) fn asked_changes(
        &self,
        params: &Value,
    ) -> Option<(Vec<FileChange>, Vec<(usize, String)>)> {
        let turn = params["turnId"].as_str()?;
        let item = params["itemId"].as_str()?;
        let thread = params["threadId"].as_str()?;
        let owner = self.children.get(thread).map_or(self, |child| child);
        let key = item_key(turn, item);
        let (changes, kinds) = match owner.active_items.get(&key) {
            Some(Item {
                content: ItemContent::Changes { changes, .. },
                ..
            }) => (
                changes.clone(),
                owner.unknown_kinds.get(&key).cloned().unwrap_or_default(),
            ),
            _ => self
                .child_buffer
                .get(thread)?
                .frames
                .iter()
                .rev()
                .map(|frame| (&frame["method"], &frame["params"]))
                .find(|(method, params)| {
                    **method == "item/started"
                        && params["turnId"] == turn
                        && params["item"]["id"] == item
                        && params["item"]["type"] == "fileChange"
                })
                .and_then(|(_, params)| {
                    let item = &params["item"];
                    Some((file_changes(item).ok()?, unknown_kinds(item)))
                })?,
        };
        (!changes.is_empty()).then_some((changes, kinds))
    }
    pub(super) fn request(&mut self, frame: Value, step: &mut Step) -> Result<(), String> {
        let id = rpc_id(&frame["id"])?;
        let method = string(&frame, "method")?;
        let params = &frame["params"];
        let thread = params["threadId"].as_str();
        if thread.is_some_and(|id| self.is_deleted_child(id)) {
            step.writes.push(json!({"id":frame["id"],"error":{
                "code":-32602,"message":"This Codex subagent is no longer available"
            }}));
            return Ok(());
        }
        let child = thread.is_some_and(|id| self.children.contains_key(id));
        if !child && (thread.is_none() || thread != self.thread.as_deref()) {
            // A scoped request can belong to another conversation or a
            // retired child whose ID aged out. Neither is this turn's error.
            if thread.is_some() {
                tracing::debug!(method, "Ignoring a request for an unowned Codex thread");
            } else {
                // Non-thread-scoped auth requests still need a diagnostic.
                step.events.push(Event::Error { message: format!("Codex request {method} is not scoped to this thread and cannot be answered here"), fatal: false });
            }
            return Ok(());
        }
        if self.requests.is_empty() {
            self.request_limit_notified = false;
        }
        if self.requests.len() >= MAX_PENDING && !self.requests.contains_key(&id) {
            step.writes.push(json!({"id":frame["id"],"error":{
                "code":SERVER_OVERLOADED,"message":"Too many pending Codex requests"
            }}));
            if !std::mem::replace(&mut self.request_limit_notified, true) {
                step.events.push(session_notice(
                    "Codex asked for more than can wait at once, so its newest requests were \
                     declined. Answer the ones here to make room."
                        .into(),
                ));
            }
            return Ok(());
        }
        let mut actions = BTreeMap::new();
        let mut fields: Vec<Field> = Vec::new();
        let mut description = params["reason"].as_str().unwrap_or("").to_owned();
        let agent = if child { "A Codex subagent" } else { "Codex" };
        let mut subject = chat::Subject {
            reason: description.trim().to_owned(),
            ..chat::Subject::default()
        };
        let mut asked = match method {
            "item/tool/requestUserInput" | "mcpServer/elicitation/request" => terms::Asked::Form,
            _ => terms::Asked::Other,
        };
        // The title of a form that asks to approve an MCP tool's call.
        let mut tool_call = None;
        let (title, kind) = match method {
            "item/commandExecution/requestApproval" => {
                description = format!(
                    "{}\n{}\nWorking directory: {}",
                    description,
                    params["command"]
                        .as_str()
                        .unwrap_or("(command not supplied)"),
                    params["cwd"].as_str().unwrap_or("(not supplied)")
                );
                // Everything else the request carries is shown after where
                // the command would run.
                let details = command_approval_details(params);
                let network = details.contains_key("networkApprovalContext");
                let kind = details.get("kind");
                let runs = kind.is_none_or(|kind| kind == "humanCommand");
                let continues = kind.is_some_and(|kind| kind == "writeStdin");
                if runs && !network {
                    asked = terms::Asked::Command;
                }
                subject.heading = if network {
                    format!("{agent} wants to use the network")
                } else if runs {
                    format!("{agent} wants to run a command")
                } else if continues {
                    format!("{agent} wants to continue a command")
                } else {
                    format!("{agent} asks to continue")
                };
                // A kind of request a later Codex adds is not known to be
                // about what its command says.
                let known = runs || continues;
                if !known {
                    subject.unshown = chat::subject::UNKNOWN_KIND.into();
                }
                subject.literal = params["command"].as_str().unwrap_or_default().to_owned();
                if subject.literal.trim().is_empty() && !network && known {
                    subject.unshown =
                        "Codex didn\u{2019}t say which command it wants to run.".into();
                }
                subject.detail(
                    chat::subject::FOLDER,
                    params["cwd"].as_str().unwrap_or("Not stated"),
                );
                terms::subject_details(details.clone(), &mut subject);
                if !details.is_empty() {
                    description.push('\n');
                    description.push_str(&terms::approval_details(details));
                }
                if let Some(decisions) = params["availableDecisions"].as_array() {
                    for (index, decision) in decisions.iter().enumerate() {
                        actions.insert(format!("decision-{index}"), decision.clone());
                    }
                } else {
                    for decision in ["accept", "acceptForSession", "decline", "cancel"] {
                        actions.insert(decision.into(), json!(decision));
                    }
                }
                ("Command approval", RequestKind::Decision)
            }
            "item/fileChange/requestApproval" => {
                let root = params["grantRoot"].as_str();
                let (mut changes, kinds) = self.asked_changes(params).unwrap_or_default();
                asked = if params["grantRoot"].is_null() {
                    terms::Asked::Files(changes.len())
                } else {
                    terms::Asked::Folder
                };
                subject.heading = match changes.len() {
                    1 if !kinds.is_empty() => format!("{agent} wants to change a file"),
                    _ => chat::Subject::wants_changes(agent, &changes),
                };
                // What the card can't state in parts, a sentence each. The
                // description says the same, for the surfaces that show it.
                let mut unshown: Vec<String> = Vec::new();
                if changes.is_empty() {
                    unshown.push("Codex didn\u{2019}t say what it wants to change.".into());
                }
                let mut beyond_parts = String::new();
                if !kinds.is_empty() {
                    unshown.push(chat::subject::UNKNOWN_CHANGE.into());
                    let (named, patches) = take_unknown(&mut changes, &kinds);
                    beyond_parts = format!("\nUnknown kind of change:\n{named}\n{patches}");
                    subject.detail("Unknown kind", named);
                    subject.literal = patches;
                }
                if root.is_none() && !params["grantRoot"].is_null() {
                    unshown.push(
                        "Codex also asks for a folder in a form this version of cagents \
                         can\u{2019}t read."
                            .into(),
                    );
                    let folder = crate::chat::readable::value(&params["grantRoot"]);
                    beyond_parts.push_str(&format!("\nAsks to write in:\n{folder}"));
                    subject.detail(chat::subject::WRITES_IN, folder);
                }
                subject.unshown = unshown.join(" ");
                for said in unshown.iter().chain([&beyond_parts]) {
                    if !said.trim().is_empty() {
                        description = format!("{}\n{}", description.trim_end(), said.trim());
                    }
                }
                // An agent it started can have a mode of its own.
                if !child
                    && self
                        .mode_of_turn()
                        .is_some_and(chat::permission_mode::codex_reads_only)
                {
                    let why = "This chat is read-only, so Codex asks before it changes a file.";
                    description = format!("{}\n{why}", description.trim_end());
                    subject.notes.push(why.into());
                }
                if let Some(root) = root {
                    let beyond = "Codex also asks to write anywhere in the folder it names, \
                                  until this chat closes.";
                    description = format!("{description}\n{beyond}");
                    subject.notes.push(beyond.into());
                    subject.detail(chat::subject::WRITES_IN, root);
                }
                if let Some(note) = may_replace(&changes) {
                    description = format!("{description}\n{note}");
                    subject.notes.push(note.into());
                }
                let details = details_beyond(&FILE_APPROVAL_CONVEYED, params);
                terms::subject_details(details.clone(), &mut subject);
                if !details.is_empty() {
                    description = format!("{description}\n{}", terms::approval_details(details));
                }
                description = file_change_description(&description, root, &changes);
                subject.changes = changes;
                for decision in ["accept", "acceptForSession", "decline", "cancel"] {
                    actions.insert(decision.into(), json!(decision));
                }
                ("File change approval", RequestKind::Decision)
            }
            "item/permissions/requestApproval" => {
                description.push_str(&format!(
                    "\nRequested permissions:\n{}",
                    terms::permissions_in_words(&params["permissions"])
                ));
                subject.heading = format!("{agent} wants more access");
                subject.detail(
                    chat::subject::ACCESS,
                    terms::permissions_in_words(&params["permissions"]),
                );
                let details = details_beyond(&ACCESS_APPROVAL_CONVEYED, params);
                terms::subject_details(details.clone(), &mut subject);
                if !details.is_empty() {
                    description = format!("{description}\n{}", terms::approval_details(details));
                }
                actions.insert(
                    "grant-turn".into(),
                    json!({"permissions":params["permissions"],"scope":"turn"}),
                );
                actions.insert(
                    "grant-session".into(),
                    json!({"permissions":params["permissions"],"scope":"session"}),
                );
                actions.insert("deny".into(), json!({"permissions":{},"scope":"turn"}));
                ("Additional permissions", RequestKind::Permissions)
            }
            "item/tool/requestUserInput" => {
                // A question whose blocking flag never arrived is described as
                // the blocking kind, because overstating a question's urgency
                // costs less than ending the session it was asked in.
                description = if params["isBlocking"].as_bool().unwrap_or(true) {
                    crate::chat::CODEX_QUESTION_WAITING
                } else {
                    crate::chat::CODEX_OPTIONAL_QUESTION
                }
                .into();
                for question in array(params, "questions")? {
                    // Answers go back by question id, so two with one id can't
                    // both be answered. Refusing them keeps the session.
                    let id = string(question, "id")?;
                    if fields.iter().any(|field| field.id == id) {
                        step.writes.push(json!({"id":frame["id"],"error":{
                            "code":-32602,"message":"Two questions have the same id"
                        }}));
                        step.events.push(Event::Error {
                            message: "Codex asked two questions under one name, so they can't be answered.".into(),
                            fatal: false,
                        });
                        return Ok(());
                    }
                    fields.push(Field {
                        id: string(question, "id")?.into(),
                        label: string(question, "header")?.into(),
                        description: string(question, "question")?.into(),
                        choices: question["options"]
                            .as_array()
                            .map(|options| {
                                options
                                    .iter()
                                    .map(|option| Choice {
                                        id: option["label"].as_str().unwrap_or("").into(),
                                        label: option["label"].as_str().unwrap_or("").into(),
                                        description: option["description"]
                                            .as_str()
                                            .unwrap_or("")
                                            .into(),
                                    })
                                    .collect()
                            })
                            .unwrap_or_default(),
                        multiple: false,
                        secret: question["isSecret"].as_bool().unwrap_or(false),
                        initial: String::new(),
                        // Codex takes a typed answer beside the options only
                        // when the question says so.
                        choices_only: !question["isOther"].as_bool().unwrap_or(false),
                    });
                }
                actions.insert("submit".into(), Value::Null);
                ("Codex questions", RequestKind::Questions)
            }
            "mcpServer/elicitation/request" => {
                description = params["message"].as_str().unwrap_or("").into();
                actions.insert("decline".into(), json!("decline"));
                actions.insert("cancel".into(), json!("cancel"));
                match params["mode"].as_str() {
                    // Accepting says the page is done with, as Codex's own
                    // client does once the person confirms it.
                    Some("url") => {
                        asked = terms::Asked::Page;
                        match params["url"].as_str().filter(|url| {
                            url::Url::parse(url)
                                .is_ok_and(|url| matches!(url.scheme(), "http" | "https"))
                        }) {
                            Some(url) => {
                                step.events.push(Event::OpenUrl {
                                    url: url.into(),
                                    instructions: description.clone(),
                                });
                                actions.insert("accept".into(), json!("accept"));
                            }
                            None => description.push_str(
                                "\nThe server gave no web address cagents can open. Decline/cancel remain available.",
                            ),
                        }
                    }
                    Some("form") => {
                        match super::super::elicitation::form(&params["requestedSchema"], super::super::elicitation::Dialect::Mcp) {
                            Ok((_, value)) => {
                                fields = value;
                                actions.insert("accept".into(), json!("accept"));
                                if fields.is_empty() {
                                    actions.extend(terms::lasting_tool_approvals(&params["_meta"]));
                                    if terms::asks_for_tool(&params["_meta"]) {
                                        tool_call = Some(terms::tool_title(params));
                                        description = terms::tool_call(params, agent, &mut subject);
                                    }
                                }
                            }
                            Err(error) => description.push_str(&format!("\nCannot safely render this form: {error}. Decline/cancel remain available.")),
                        }
                    }
                    _ => description.push_str("\nThis elicitation mode is not supported; decline/cancel remain available."),
                }
                ("MCP server request", RequestKind::Elicitation)
            }
            _ => {
                // An explicit RPC error is fail-closed, unlike a fabricated
                // successful tool result or a permissive default decision.
                step.writes.push(json!({"id":frame["id"],"error":{"code":-32601,"message":format!("Native cagents does not implement {method}")}}));
                step.events.push(Event::Error {
                    message: format!("Unsupported Codex server request: {method}"),
                    fatal: false,
                });
                return Ok(());
            }
        };
        let choices = terms::choices(asked, &actions);
        (subject.allows, subject.refuses) = terms::plain_answers(&actions);
        if asked == terms::Asked::Folder {
            // Accepting may cover more than these changes, so it is no main
            // answer; see its terms.
            subject.allows = None;
        }
        let for_a_person = subject.is_for_a_person();
        step.events.push(Event::Request(Request {
            kind: match &kind {
                RequestKind::Decision | RequestKind::Permissions => chat::RequestKind::Approval,
                // A form with nothing to fill in: it asks for permission.
                RequestKind::Elicitation if tool_call.is_some() => chat::RequestKind::Approval,
                RequestKind::Questions => chat::RequestKind::Question,
                RequestKind::Elicitation => chat::RequestKind::Consent,
            },
            id: id.clone(),
            title: {
                let title = tool_call.as_deref().unwrap_or(title);
                if child {
                    format!("Child agent · {title}")
                } else {
                    title.into()
                }
            },
            description,
            fields,
            actions: choices,
            subject: (tool_call.is_some()
                || matches!(kind, RequestKind::Decision | RequestKind::Permissions))
            .then(|| Box::new(subject)),
        }));
        self.requests.insert(
            id,
            PendingRequest {
                frame,
                actions,
                kind,
                for_a_person,
            },
        );
        Ok(())
    }
    pub(super) fn answer(
        &mut self,
        id: String,
        action: String,
        answers: Vec<Answer>,
        step: &mut Step,
    ) -> Result<(), String> {
        // The UI can submit an answer while a resolution is on its way.
        let Some(request) = self.requests.get(&id) else {
            return Ok(());
        };
        let choice = request
            .actions
            .get(&action)
            .ok_or("This decision is not offered by the Codex request")?;
        let result = match request.kind {
            RequestKind::Decision => json!({"decision":choice}),
            RequestKind::Permissions => choice.clone(),
            RequestKind::Questions => {
                let questions = array(&request.frame["params"], "questions")?;
                let mut response = serde_json::Map::new();
                for question in questions {
                    let field = string(question, "id")?;
                    let answer = unique_answer(&answers, field)?;
                    if answer.values.len() != 1 || answer.values[0].trim().is_empty() {
                        return Err(format!("Provide one answer for {field}"));
                    }
                    let options = question["options"].as_array();
                    if !question["isOther"].as_bool().unwrap_or(false)
                        && options.is_some_and(|options| {
                            !options.is_empty()
                                && !options
                                    .iter()
                                    .any(|o| o["label"].as_str() == Some(&answer.values[0]))
                        })
                    {
                        return Err(format!("Choose an offered answer for {field}"));
                    }
                    response.insert(field.into(), json!({"answers":answer.values}));
                }
                if answers.len() != questions.len() {
                    return Err("Answers contain unknown or duplicate question IDs".into());
                }
                json!({"answers":response})
            }
            RequestKind::Elicitation => {
                if action == "accept" && request.frame["params"]["mode"] == "url" {
                    if !answers.is_empty() {
                        return Err("A web page's request takes no form fields".into());
                    }
                    json!({"action":"accept"})
                } else if action == "accept" {
                    let (form, _) = super::super::elicitation::form(
                        &request.frame["params"]["requestedSchema"],
                        super::super::elicitation::Dialect::Mcp,
                    )?;
                    let content = form.content(&answers)?;
                    json!({"action":"accept","content":content})
                } else if let Some(persist) = terms::persistence(&action) {
                    json!({"action":"accept","content":{},"_meta":{"persist":persist}})
                } else {
                    json!({"action":choice})
                }
            }
        };
        self.idle_retirement.changed_settings |= result["scope"] == "session"
            || result["decision"] == "acceptForSession"
            || result["_meta"]["persist"] == "session"
            || result["decision"].get("acceptSettings").is_some()
            || result["decision"]
                .get("acceptWithExecpolicyAmendment")
                .is_some();
        // Codex stops the turn that asked for it, as for a Stop.
        let params = &request.frame["params"];
        let stopped = (result["decision"] == "cancel"
            && params["threadId"].as_str() == self.thread.as_deref())
        .then(|| params["turnId"].as_str().map(str::to_owned));
        step.writes
            .push(json!({"id":request.frame["id"],"result":result}));
        self.requests.remove(&id);
        if let Some(turn) = stopped {
            self.stopped_by_answer(turn, step);
        }
        step.events.push(Event::RequestResolved { id });
        Ok(())
    }
}
