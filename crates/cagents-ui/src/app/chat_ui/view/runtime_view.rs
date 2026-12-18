use super::*;

impl Runtime {
    /// The space standing for the main transcript's history outside the
    /// loaded window, so its scrollbar spans the whole conversation.
    ///
    /// That includes the history the provider has not handed over, when it
    /// says how much there is, so the scrollbar stands for the conversation
    /// from when it is opened.
    pub(in crate::app::chat_ui) fn unloaded_history(&self) -> Unloaded {
        let history = self.snapshot.history;
        let (before, after) = (history.earlier(), later_history(&self.snapshot));
        if before == 0 && after == 0 {
            return Unloaded::default();
        }
        let estimate = self.history_estimate.get().update(
            (history.before, self.window_items().count()),
            self.parent_scroll().loaded(),
        );
        self.history_estimate.set(estimate);
        Unloaded {
            before: super::super::unloaded::height(before, estimate.per_item()),
            after: super::super::unloaded::height(after, estimate.per_item()),
        }
    }

    pub(in crate::app::chat_ui) fn history_layout(&self) -> HistoryLayout {
        use std::hash::{Hash, Hasher};
        // Projection joins byte ranges of one answer under a single row ID.
        // The page still belongs to the actual parts the daemon loaded.
        let items = self
            .logical_prose
            .raw_items()
            .unwrap_or(&self.snapshot.items);
        let mut boundary = crate::fingerprint::hasher();
        (
            items.first().map(|item| item.id.as_str()),
            items.last().map(|item| item.id.as_str()),
            items.len(),
        )
            .hash(&mut boundary);
        HistoryLayout {
            presentation: self.presentation_revision,
            extent: self.snapshot.history,
            pages: scroll::Pages {
                earlier: self.snapshot.has_earlier,
                later: self.snapshot.has_later,
            },
            boundaries: boundary.finish(),
        }
    }

    /// Where `scroll` has the reader in history outside the loaded window.
    ///
    /// At either end of the conversation that is its first or newest item,
    /// where the reader reads on from it, rather than the item an estimate
    /// puts beside the middle of the viewport. That holds however little
    /// history the space at that end stands for, even when the middle of
    /// the viewport is past it among the loaded rows.
    pub(in crate::app::chat_ui) fn history_index(&self, scroll: Scroll) -> Option<Sought> {
        let history = self.snapshot.history;
        let unfetched = history.unfetched.unwrap_or(0);
        if scroll.unloaded.before > 0.0 && history.earlier() > 0 && scroll.at_top() {
            return Some(Sought::Start);
        }
        let after = later_history(&self.snapshot);
        if scroll.unloaded.after > 0.0 && after > 0 && scroll.at_bottom() {
            return Some(Sought::Latest);
        }
        let unseen = scroll.unseen()?;
        let window_items = self.window_items().count();
        let (first, count, fraction) = match unseen {
            Unseen::Before(fraction) => (0, history.earlier(), fraction),
            Unseen::After(fraction) => (
                unfetched + history.before + window_items as u64,
                after,
                fraction,
            ),
        };
        if count == 0 {
            return None;
        }
        let position = f64::from(fraction) * count as f64;
        let offset = (position.floor() as u64).min(count - 1);
        // The oldest history is the provider's, before what is cached.
        let Some(index) = (first + offset).checked_sub(unfetched) else {
            return Some(Sought::Unfetched);
        };
        // Past the newest cached item is the rest of the newest message,
        // which the window ends inside of, and which the newest window shows.
        if index >= history.total(window_items) {
            return Some(Sought::Latest);
        }
        let within = (position - offset as f64) as f32 * self.history_estimate.get().per_item();
        Some(Sought::Cached {
            index,
            at: scroll.window_height() * 0.5 - within,
        })
    }

    /// The conversation's first item, which is the provider's when it has
    /// history still to hand over.
    pub(in crate::app::chat_ui) fn history_start(&self) -> Sought {
        if self.snapshot.history.unfetched.unwrap_or(0) > 0 {
            Sought::Unfetched
        } else {
            Sought::Cached { index: 0, at: 0.0 }
        }
    }

    pub(in crate::app::chat_ui) fn failed_history_seek(&self) -> Option<Sought> {
        if !self.earlier_page_failed
            || self.selected_subagent.is_some()
            || !self.snapshot.has_earlier
        {
            return None;
        }
        self.parent_scroll().unfetched_target(self.snapshot.history)
    }

    pub(in crate::app::chat_ui) fn can_retry_history_seek(&self) -> bool {
        !self.disconnected
            && self.queued.is_none()
            && self.commands.is_idle()
            && self.paging().is_none()
    }

    /// The loaded item the reader asked to land on in history that was not
    /// loaded, once the window holds it.
    pub(in crate::app::chat_ui) fn landing_item(&self) -> Option<&str> {
        let index = self.scroll_memory.landing()?;
        let offset = index.checked_sub(self.snapshot.history.before)?;
        let row = self.window_items().nth(usize::try_from(offset).ok()?)?;
        Some(self.snapshot.items[row].id.as_str())
    }

    /// The row each of the window's items starts at. History counts a long
    /// message once, where the window has a row for each of its parts; the
    /// first row stands for its item even when it is a later part.
    pub(in crate::app::chat_ui) fn window_items(&self) -> impl Iterator<Item = usize> + '_ {
        // The item the rows so far belong to; a part of it continues it.
        let mut current = None;
        self.snapshot
            .items
            .iter()
            .enumerate()
            .filter_map(move |(row, item)| {
                let part = chat::TranscriptPart::parse(&item.id);
                if part.as_ref().is_some_and(|part| current == Some(part.item)) {
                    return None;
                }
                current = Some(part.map_or(item.id.as_str(), |part| part.item));
                Some(row)
            })
    }

    pub(in crate::app::chat_ui) fn document_link_origin(&self) -> Option<PathBuf> {
        self.selected_subagent
            .is_none()
            .then(|| self.session.launch.recipe.working_directory.join(".chat"))
    }

    // Provider descriptions can contain a whole prompt. Keep status controls
    // compact while the full transcript remains available on selection.
    pub(in crate::app::chat_ui) fn short_description(raw: &str, limit: usize) -> String {
        let mut chars = raw.chars();
        let text: String = chars.by_ref().take(limit).collect();
        if chars.next().is_some() {
            format!("{}…", text.trim_end())
        } else {
            text
        }
    }

    /// What the agent goes by: the name its provider reports for it, else
    /// the first line of the task it was given, which tells apart agents of
    /// one type better than the type does. Claude and OMP report a name, then
    /// a short description, then the type; Codex reports only a nickname.
    pub(in crate::app::chat_ui) fn native_child_name_source(agent: &chat::Subagent) -> &str {
        Some(agent.kind.trim())
            .filter(|name| !name.is_empty())
            .or_else(|| Self::native_child_task_source(agent))
            .unwrap_or("Subagent")
    }

    /// How `agent` stands now, in the words every row, tab and notice about
    /// it uses, so that none of them contradicts another. What a waiting
    /// agent waits on was named when its publication was installed.
    pub(in crate::app::chat_ui) fn native_child_status<'a>(
        &'a self,
        agent: &chat::Subagent,
    ) -> &'a str {
        self.agent_work.caption(agent)
    }

    /// What an agent left waiting on its own background work is waiting on,
    /// where its transcript shows it: the command still running, as its row
    /// names it, or how many are. Its turn has ended, so any command of its
    /// own still running is one it left in the background.
    ///
    /// This walks the agent's transcript, so it runs once per installed
    /// publication, through [`AgentWork::observe`], and never while drawing.
    pub(super) fn background_work(agent: &chat::Subagent) -> Option<String> {
        if agent.status != chat::ToolStatus::Waiting {
            return None;
        }
        let mut running = agent.items.iter().filter_map(|item| match &item.content {
            content @ ItemContent::Command {
                action: chat::CommandAction::Run,
                status: chat::ToolStatus::Running,
                ..
            } => Some(super::super::turn::step_label(content)),
            _ => None,
        });
        let first = running.next()?;
        // Several are counted: a list would be cut where the row runs short,
        // and the count is what the reader needs from it.
        Some(match running.count() {
            0 => format!(
                "{WAITING_ON}{}",
                Self::short_description(first.trim(), BACKGROUND_WORK_CHARS)
            ),
            more => format!("Waiting on {} commands", more + 1),
        })
    }

    /// The provider error a running child reported last, while nothing newer
    /// from it has arrived. Its run may still recover, so this is the child's
    /// own state, said on its row, not a question for the person.
    pub(in crate::app::chat_ui) fn child_error<'a>(
        &self,
        agent: &'a chat::Subagent,
    ) -> Option<&'a str> {
        let detail = agent.detail.trim();
        (agent.is_running()
            && !detail.is_empty()
            && agent.items.last().is_some_and(|item| {
                chat::failure::provider_error_text(self.session.launch.provider, item).is_some()
            }))
        .then_some(detail)
    }

    /// How a child that is no longer going ended, for the stamp closing its
    /// transcript: `Finished after 3m 12s`, or its state alone.
    ///
    /// A child's transcript times its own steps, not when it was ended, so a
    /// duration is given only where its last step is its end: its report, or
    /// the error it failed on. One stopped, or failed from outside, after a
    /// quiet spell would otherwise read as having lasted only until its last
    /// step.
    pub(in crate::app::chat_ui) fn child_outcome(&self, agent: &chat::Subagent) -> String {
        let status = self.native_child_status(agent);
        let ended_by_its_last_step = match agent.status {
            chat::ToolStatus::Succeeded => true,
            chat::ToolStatus::Failed => agent.items.last().is_some_and(|item| {
                chat::failure::provider_error_text(self.session.launch.provider, item).is_some()
            }),
            _ => false,
        };
        let elapsed = ended_by_its_last_step
            .then(|| agent_elapsed_ms(agent, None))
            .flatten()
            .and_then(disclosure::shown_duration);
        match elapsed {
            Some(time) => format!("{status} after {time}"),
            None => status.to_owned(),
        }
    }

    /// The model a child runs on, as its provider reports it. An unreported
    /// model is left out rather than said to be missing; the provider is the
    /// conversation's own, so it goes unsaid.
    pub(super) fn child_model(agent: &chat::Subagent) -> Option<String> {
        agent
            .model
            .as_deref()
            .map(str::trim)
            .filter(|model| !model.is_empty())
            .map(|model| format!("Model: {}", Self::short_description(model, 80)))
    }

    /// What a child's tab says beyond its name, as its tooltip and its
    /// accessible name: its state, its model and the task it was given.
    /// `label` is its name as listed, already cut short and numbered by
    /// [`Self::child_label`], so it is used whole: cutting it again would drop
    /// the number that tells two tabs of one name apart.
    pub(in crate::app::chat_ui) fn child_description(
        &self,
        agent: &chat::Subagent,
        label: &str,
    ) -> String {
        let mut identity = format!("{label} · {}", self.native_child_status(agent));
        if let Some(model) = Self::child_model(agent) {
            identity.push_str(" · ");
            identity.push_str(&model);
        }
        // A blocked or failed child's provider error keeps its raw diagnostic
        // for copying; the tab says what it means. A finished child's detail
        // is its own report, whose prose may merely mention such words.
        let detail = agent.detail.trim();
        if !detail.is_empty() && agent.unloaded().is_none() {
            identity.push_str(" · ");
            let failure = (agent.waiting
                || agent.status == chat::ToolStatus::Failed
                || self.child_error(agent).is_some())
            .then(|| chat::failure::Failure::parse(self.session.launch.provider, detail))
            .flatten();
            match failure {
                Some(failure) => identity.push_str(&failure.summary),
                None => identity.push_str(&Self::short_description(detail, 120)),
            }
        }
        // A child named by its task says it whole here only where its name
        // was cut.
        if let Some(task) = Self::native_child_task(agent).filter(|task| {
            self.child_name(agent) != *task || task.chars().nth(CHILD_LABEL_CHARS).is_some()
        }) {
            identity.push_str(" · Task: ");
            identity.push_str(&Self::short_description(&task, TASK_CHARS));
        }
        identity
    }

    /// The first line of the task a child was given, which can be a whole
    /// prompt, in plain words: it is shown on one line, where the markdown
    /// it is written in would show its markers. It describes a child's tab,
    /// and names one only that its provider gave no name.
    pub(in crate::app::chat_ui) fn native_child_task(
        agent: &chat::Subagent,
    ) -> Option<Cow<'_, str>> {
        Self::native_child_task_source(agent).map(reasoning::one_line)
    }

    /// The first line of the task a child was given, as its provider gave
    /// it. Search reads it whole; anything shown reads
    /// [`Self::native_child_task`].
    pub(in crate::app::chat_ui) fn native_child_task_source(
        agent: &chat::Subagent,
    ) -> Option<&str> {
        agent
            .description
            .lines()
            .map(str::trim)
            .find(|line| !line.is_empty())
    }

    /// What a one-line notice of a failed child calls it, as its provider
    /// gave it: its task's first line, else its name. Show it through
    /// [`reasoning::one_line`].
    pub(in crate::app::chat_ui) fn agent_failure_source(agent: &chat::Subagent) -> &str {
        Self::native_child_task_source(agent)
            .unwrap_or_else(|| Self::native_child_name_source(agent))
    }

    pub(in crate::app::chat_ui) fn agent_failure_task(agent: &chat::Subagent) -> Cow<'_, str> {
        reasoning::one_line(Self::agent_failure_source(agent))
    }

    pub(super) fn agent_failure_label(failed: &[&chat::Subagent]) -> String {
        match failed {
            [agent] => format!("1 failed: {}", Self::agent_failure_task(agent)),
            _ => format!("{} failed", failed.len()),
        }
    }

    /// The failed-subagents control's ID, which names the failures it
    /// counts so that a new set of them is a new control.
    pub(in crate::app::chat_ui) fn agent_failures_id(
        target: Target,
        failed: &[&chat::Subagent],
    ) -> widget::Id {
        use std::hash::{Hash, Hasher};
        let mut identity = crate::fingerprint::hasher();
        for agent in failed {
            agent.id.hash(&mut identity);
        }
        card_control_id(
            target.card,
            &format!("chat-agent-failures-{:x}", identity.finish()),
        )
    }

    pub(super) fn agent_failure_control(&self) -> Option<Element<'static, Message>> {
        let failed = self.snapshot.subagent_activity().failed;
        if failed.is_empty() {
            return None;
        }
        let (name, on_press) = match failed.as_slice() {
            [agent] => (
                format!("Open failed subagent: {}", Self::agent_failure_task(agent)),
                Action::SelectSubagent(self.target, Some(agent.id.clone())),
            ),
            _ => (
                format!("Show {} failed subagents in the inspector", failed.len()),
                Action::ShowInInspector(self.target, crate::app::context_sections::Section::Agents),
            ),
        };
        let tooltip = failed
            .iter()
            .map(|agent| {
                let task = Self::agent_failure_task(agent);
                if agent.detail.trim().is_empty() {
                    task.into_owned()
                } else {
                    format!("{task}: {}", agent.detail.trim())
                }
            })
            .collect::<Vec<_>>()
            .join("\n");
        let button = widget::button::custom(
            design::caption(Self::agent_failure_label(&failed))
                .wrapping(iced::widget::text::Wrapping::None),
        )
        .name(name)
        .id(Self::agent_failures_id(self.target, &failed))
        .padding(0)
        .class(crate::ui_controls::control_style(false, None))
        .on_press(action(on_press));
        Some(crate::interaction::tooltip_above(button, tooltip))
    }

    /// What the agent is doing now, for the row that closes the transcript:
    /// the parent's work and its subagents', or the selected subagent's own.
    /// `None` once nothing runs, so the row settles into the finished stamp,
    /// and wherever the transcript already says what is happening: a first
    /// message starting shows it on the message, and switching, closing, a
    /// lost connection or a stopped agent each say so with their controls.
    pub(in crate::app) fn timeline_activity(
        &self,
        transitioning: bool,
        selected: Option<&chat::Subagent>,
    ) -> Option<(Icon, String)> {
        self.activity_beside(transitioning, selected, false)
    }

    /// [`Self::timeline_activity`], saying nothing of the subagents where
    /// `helpers_shown`, as rows or a list beside it already do.
    pub(super) fn activity_beside(
        &self,
        transitioning: bool,
        selected: Option<&chat::Subagent>,
        helpers_shown: bool,
    ) -> Option<(Icon, String)> {
        let snapshot = &self.snapshot;
        // A message drawn in the transcript as on its way says so itself.
        if self.closed_elsewhere
            || transitioning
            || self.queued.is_some()
            || self
                .commands
                .outgoing()
                .any(|outgoing| outgoing.in_transcript())
            || self.choosing_attachments()
            || self.disconnected
            || self.provider_stopped()
        {
            return None;
        }
        if let Some(agent) = selected {
            if agent.status == chat::ToolStatus::Waiting {
                return Some((
                    Icon::AgentBackground,
                    self.native_child_status(agent).to_owned(),
                ));
            }
            return (agent.is_running()).then(|| {
                if agent.waiting {
                    (Icon::AgentWaiting, "Waiting".to_owned())
                } else if let Some(error) = self.child_error(agent) {
                    (
                        Icon::AgentWorking,
                        chat::failure::summary(self.session.launch.provider, error).into_owned(),
                    )
                } else {
                    let activity = items_activity(&agent.items);
                    let label = if activity == "Working" && !agent.detail.trim().is_empty() {
                        agent.detail.trim().to_owned()
                    } else {
                        activity.to_owned()
                    };
                    (Icon::AgentWorking, label)
                }
            });
        }
        // Newer turns are not shown, so the end of this page is not now.
        if snapshot.has_later {
            return None;
        }
        let (glyph, label) = if helpers_shown {
            self.lead_status(transitioning)
        } else {
            self.conversation_status(transitioning)
        };
        let children = if helpers_shown {
            status::Children::default()
        } else {
            self.status_children()
        };
        match glyph {
            Some(glyph)
                if glyph == Icon::AgentWorking
                    || crate::sidebar::AttentionState::of_glyph(glyph)
                        .is_some_and(crate::sidebar::AttentionState::waits_on_user) =>
            {
                Some((glyph, label))
            }
            // The turn stays open on its background commands alone.
            Some(Icon::AgentBackground) if snapshot.busy => Some((Icon::AgentBackground, label)),
            // A recent failed task stays actionable even after the lead finishes.
            Some(Icon::Error) if children.failed > 0 => Some((Icon::Error, label)),
            // Nothing is asked of the reader, but the finished stamp alone
            // would read as everything being done.
            _ if children.on_background_work > 0 => Some((Icon::AgentBackground, label)),
            _ => None,
        }
    }

    /// Whether the newest row of the shown transcript shows, with a spinner
    /// of its own, the work under way: a thought still streaming, or a step
    /// still running. The transcript shows one activity indicator, and it
    /// belongs there; otherwise the closing line carries it. A coordination
    /// card states its own runs in words, so the closing line spins for it.
    pub(super) fn work_shown(&self, selected: Option<&chat::Subagent>) -> bool {
        match selected {
            Some(agent) => agent
                .items
                .last()
                .is_some_and(|item| Self::row_live(&self.child_cache, item, agent.is_running())),
            None => {
                let snapshot = &self.snapshot;
                snapshot.busy
                    && !snapshot.has_later
                    && !self.says_sending()
                    && snapshot
                        .items
                        .last()
                        .is_some_and(|item| Self::row_live(&self.cache, item, true))
            }
        }
    }

    /// Whether `item` shows, with a spinner of its own, work still under
    /// way: a running step, or a thought still streaming while its agent
    /// works. Callers pass the newest item, the only one whose thought can be
    /// live, and the cache its transcript is drawn from.
    pub(super) fn row_live(
        cache: &HashMap<String, CachedItem>,
        item: &chat::Item,
        working: bool,
    ) -> bool {
        let card = cache
            .get(&item.id)
            .and_then(|cached| cached.coordination.as_deref())
            .is_some_and(Coordinated::is_card);
        !card
            && (item.content.status() == Some(chat::ToolStatus::Running)
                || working
                    && matches!(item.content, ItemContent::Text { thinking: true, .. })
                    && !reasoning::contentless(&item.content))
    }

    /// The jump to the latest activity, floating centred over the foot of
    /// the conversation's own transcript while something new arrived below
    /// where the reader is. A subagent's transcript has none.
    pub(super) fn latest_jump<'a>(&self, child_shown: bool) -> Option<Element<'a, Message>> {
        if child_shown || !self.unseen_activity || !self.active_scroll().leaves_room_for_jump() {
            return None;
        }
        let target = self.target;
        Some(
            widget::container(
                widget::button::custom(
                    widget::container(design::caption("↓ New activity")).center_y(Length::Fill),
                )
                .id(card_control_id(target.card, LATEST_JUMP))
                .name("New activity: jump to the latest")
                .height(LATEST_JUMP_HEIGHT)
                .padding([0.0, space::M])
                .class(crate::ui_controls::floating_control_style())
                .on_press_maybe((!self.disconnected).then(|| action(Action::Latest(target)))),
            )
            .width(Length::Fill)
            .height(Length::Fill)
            .padding(iced::Padding::ZERO.bottom(LATEST_JUMP_GAP))
            .align_x(iced::alignment::Horizontal::Center)
            .align_y(iced::alignment::Vertical::Bottom)
            .into(),
        )
    }

    /// The row that closes the transcript above the composer: what
    /// [`Self::timeline_activity`] says, except a message the queue docked
    /// on the composer already says is on its way, which is said there once.
    pub(in crate::app::chat_ui) fn closing_activity(
        &self,
        transitioning: bool,
        selected: Option<&chat::Subagent>,
    ) -> Option<(Icon, String)> {
        if selected.is_none() && self.queue_sending() && !self.status_is_working() {
            return None;
        }
        self.activity_beside(
            transitioning,
            selected,
            selected.is_none() && self.helpers_shown(),
        )
    }

    /// Whether the subagents the closing line would count are shown already:
    /// listed by the inspector beside the transcript, or each by the row in
    /// it that started it, which says how it stands and opens it. One the
    /// transcript holds no row for, such as one started before its loaded
    /// pages, leaves the closing line to count them.
    pub(in crate::app::chat_ui) fn helpers_shown(&self) -> bool {
        if self.agents_beside.get() {
            return true;
        }
        let stamp = self.turns.stamp();
        let mut memo = self.helper_rows.borrow_mut();
        if let Some((source, at, shown)) = memo.as_ref()
            && *at == stamp
            && source.as_ptr() == Arc::as_ptr(&self.snapshot)
        {
            return *shown;
        }
        let rows: HashSet<&str> = self
            .turns
            .iter()
            .flat_map(|turn| &turn.helpers)
            .map(String::as_str)
            .collect();
        let shown = self
            .snapshot
            .subagents
            .iter()
            .filter(|agent| super::super::status::counted(agent))
            .all(|agent| rows.contains(agent.id.as_str()));
        *memo = Some((Arc::downgrade(&self.snapshot), stamp, shown));
        shown
    }

    /// Whether the lead's closing line spins, as it does while subagents
    /// work after the lead has finished, or while a message is sent.
    pub(super) fn closing_spins(&self) -> bool {
        self.closing_activity(false, None)
            .is_some_and(|(glyph, _)| glyph == Icon::AgentWorking)
    }

    /// What a step strip draws for its status. While the lead works, a
    /// running strip carries the activity indicator only when it holds the
    /// newest row; otherwise a newer row or the closing line does. When the
    /// lead is idle, the group with the newest running step, such as a
    /// background command, carries it unless the closing line already
    /// spins. A strip that does not is marked as working by a still dot,
    /// beside its counting time.
    pub(in crate::app::chat_ui) fn strip_status(
        &self,
        turn: &turn::Turn,
    ) -> Option<disclosure::Status> {
        let status = turn.glyph();
        if status != Some(chat::ToolStatus::Running.into()) {
            return status;
        }
        let snapshot = &self.snapshot;
        let carries = if snapshot.busy && !snapshot.has_later {
            // A thought listed last among the steps spins on its own row
            // where the strip is open, and on the strip where it is not.
            self.work_shown(None)
                && turn.steps.last().is_some_and(|step| {
                    step.index + 1 == snapshot.items.len()
                        && (step.slot != turn::Slot::Thinking || !self.steps_shown(turn))
                })
        } else {
            turn.newest_running && !self.closing_spins()
        };
        Some(if carries {
            chat::ToolStatus::Running.into()
        } else {
            disclosure::Status::Working
        })
    }

    /// The glyph and words of the line that closes a working transcript.
    ///
    /// Where the newest row already shows the live work with a spinner, the
    /// closing row drops redundant generic working words (including generic
    /// provider details such as `"Claude is working"`). If nothing distinct
    /// remains — no subagents working, no compaction/stopping state, no
    /// failure — returns `None` so no phantom blank row or awkward gap
    /// appears above the composer. When distinct state remains, it keeps a
    /// calm working dot in the 14px leading slot so it aligns with every
    /// other turn-state row.
    pub(super) fn closing_line(
        &self,
        glyph: Icon,
        label: String,
        failure: bool,
        selected: Option<&chat::Subagent>,
    ) -> Option<(TurnStateGlyph, String)> {
        if glyph != Icon::AgentWorking || !self.work_shown(selected) {
            let lead = if glyph == Icon::AgentWorking {
                TurnStateGlyph::Spinner
            } else {
                TurnStateGlyph::Icon(glyph)
            };
            return Some((lead, label));
        }
        let plain = match selected {
            Some(agent) => items_activity(&agent.items),
            None => activity_label(&self.snapshot),
        };
        // A generic provider detail like "Claude is working" (or a child's
        // generic detail) is redundant while a running step row directly above
        // already carries the spinner. Meaningful states like Compacting,
        // Stopping, or Waiting on background work stay visible.
        let generic_detail = match selected {
            Some(agent) if plain == "Working" && !agent.detail.trim().is_empty() => {
                Some(agent.detail.trim())
            }
            None if plain == "Working"
                && !self.snapshot.compacting
                && !self.snapshot.stopping()
                && self.snapshot.detail != chat::WAITING_ON_BACKGROUND_WORK
                && !self.snapshot.detail.is_empty() =>
            {
                Some(self.snapshot.detail.as_str())
            }
            _ => None,
        };
        let strip = |prefix: &str| -> Option<&str> {
            if label == prefix {
                Some("")
            } else {
                label
                    .strip_prefix(prefix)
                    .and_then(|rest| rest.strip_prefix(" · "))
            }
        };
        let rest = strip(plain)
            .or_else(|| generic_detail.and_then(strip))
            .unwrap_or(&label);
        if rest.is_empty() && !failure {
            return None;
        }
        Some((TurnStateGlyph::WorkingDot, rest.to_owned()))
    }

    /// The line that closes a working transcript, as [`Self::closing_line`]
    /// words it. Returns `None` when a running step row already carries the
    /// live state and nothing extra needs to be said.
    pub(super) fn closing_row<'a>(
        &self,
        glyph: Icon,
        label: String,
        failure: Option<Element<'a, Message>>,
        selected: Option<&chat::Subagent>,
    ) -> Option<Element<'a, Message>> {
        let (shown, words) =
            self.closing_line(glyph, label.clone(), failure.is_some(), selected)?;
        let named = failure.is_none() && words != label;
        let row = activity_row(shown, words, failure);
        Some(if named {
            crate::ui_controls::labelled(row, label)
        } else {
            row
        })
    }

    /// The settled turn-state row closing an idle transcript (e.g.
    /// `"Finished 10 min ago"`), rendered one row below the final message at
    /// normal transcript font size with its outcome icon in the 14px leading
    /// slot. Hovering the row reveals its quiet controls without showing them
    /// at rest: Copy, when the turn ended on an assistant answer, and, while
    /// the chat runs again by itself, one that opens the inspector's
    /// Scheduled section, the way to what the caption's "runs again" means.
    pub(in crate::app::chat_ui) fn settled_turn_row(
        &self,
        caption: String,
        full: String,
        scheduled: bool,
    ) -> Element<'static, Message> {
        let outcome = self.finished_outcome();
        let base = turn_state_row(
            TurnStateGlyph::Icon(outcome.icon()),
            caption,
            Some(full),
            None,
        );
        let mut controls: Vec<_> = scheduled
            .then(|| self.closing_schedule_control())
            .into_iter()
            .collect();
        let mut telling = false;
        if let Some(item) = self.closing_answer().and_then(|answer_id| {
            self.snapshot
                .items
                .iter()
                .rev()
                .find(|item| item.id == answer_id)
        }) {
            let state = self.row_copy_state(item, None);
            let copy_action = if item.logical_copy_body().is_some()
                && !self
                    .coordination_for(item)
                    .is_some_and(|card| card.is_card())
            {
                Action::CopyMessage(
                    self.target,
                    self.row_target(item),
                    self.message_copy_source(item),
                )
            } else if let Some(source) = self.excerpted_output_source(item) {
                Action::CopyStep(self.target, self.row_target(item), CopyPart::Text, source)
            } else {
                Action::Copy(self.target, self.row_target(item), CopyPart::Text)
            };
            if let Some(said) = state.said() {
                controls.push(said);
            }
            controls.push(small_icon(
                state.icon(),
                state.label("Copy this message"),
                copy_action,
            ));
            telling = state.is_telling();
        }
        if controls.is_empty() {
            return base;
        }
        let trailing = widget::container(
            widget::row::with_children(controls)
                .spacing(step::GAP_XS)
                .align_y(Alignment::Center),
        )
        .width(Length::Fill)
        .height(Length::Fill)
        .padding(iced::Padding::ZERO.right(step::TIMELINE_EDGE))
        .align_x(Alignment::End)
        .align_y(Alignment::Center);
        super::super::hover::over_pinned(base, trailing, telling)
    }

    /// Whether the queue docked on the composer says a message is on its way:
    /// one joining the provider's queue or steering the turn, or held
    /// follow-ups being sent. The conversation's status then says what the
    /// agent is doing rather than saying "Sending" a second time.
    pub(in crate::app::chat_ui) fn queue_sending(&self) -> bool {
        self.followups_sending()
            || self
                .commands
                .unsent()
                .any(|outgoing| !outgoing.in_transcript())
    }

    /// How many waiting messages Send now would hand to the running turn:
    /// those the provider holds, where it can take them early, and not on
    /// their way back to the composer. Messages this app still holds, such
    /// as follow-ups for a provider without a queue, cannot go early.
    pub(in crate::app::chat_ui) fn send_now_count(&self) -> usize {
        if !self.snapshot.queue_can_go_early() {
            return 0;
        }
        self.snapshot
            .queued_messages
            .iter()
            .filter(|queued| {
                !self.queue_taken_back(&queued.id)
                    && !self.is_recalling(&queued.id)
                    && queued.delivery != chat::QueueDelivery::WithAgent
            })
            .count()
    }

    /// Whether the provider holds what is queued for the reader, as a stop
    /// or a refusal leaves it: no turn is running to send it when it ends.
    pub(in crate::app::chat_ui) fn queue_held(&self) -> bool {
        self.snapshot.capabilities.queue_holds && !self.snapshot.busy && self.send_now_count() > 0
    }

    /// Whether Send now can be asked for this moment: one already on its way
    /// is not asked for twice, one Claude declined is not asked again until
    /// the queue changes, and a turn being stopped takes nothing until it
    /// has.
    pub(in crate::app::chat_ui) fn can_send_now(&self) -> bool {
        self.send_now_offered() && self.snapshot.send_now_askable()
    }

    /// Whether the conversation can take what is queued at all: it is
    /// connected, running and writable, and has something to send.
    pub(super) fn send_now_offered(&self) -> bool {
        self.send_now_count() > 0
            && !self.disconnected
            && !self.provider_stopped()
            && self.snapshot.read_only_reason.is_none()
    }

    pub(in crate::app::chat_ui) fn provider_compacting(&self) -> bool {
        self.snapshot.compacting && self.connected() && !self.provider_stopped()
    }

    pub(super) fn waiting_for_compaction(&self) -> bool {
        self.provider_compacting() && !self.snapshot.stopping()
    }

    /// How a Send now asked for stands, while something is left for it to
    /// send.
    pub(super) fn send_now_standing(&self) -> Option<chat::SendNow> {
        self.snapshot.send_now.filter(|_| self.send_now_count() > 0)
    }

    /// The queue's heading: how many wait, and how a Send now stands.
    ///
    /// Send now is disabled while one is under way, so the heading says when
    /// the messages go. Once the provider has said that the turn takes them
    /// in without being stopped, they go at its next step, which may be a
    /// while: a turn compacting the conversation takes nothing until it has
    /// finished, which the heading says when the provider reports it. A stop
    /// under way comes first, since it decides what happens to them.
    pub(in crate::app::chat_ui) fn queue_title(&self, count: usize) -> String {
        match self.queue_heading(count) {
            (label, Some(status)) => format!("{label} · {count} · {status}"),
            (label, None) => format!("{label} · {count}"),
        }
    }

    /// [`Self::queue_title`] in its parts: whether the messages are queued or
    /// sent, and what is happening to them, if anything.
    pub(in crate::app::chat_ui) fn queue_heading(
        &self,
        count: usize,
    ) -> (&'static str, Option<String>) {
        let send_now = self.send_now_count();
        let provider = self.session.launch.provider.label();
        let queued = |status: &str| ("Queued", Some(status.to_owned()));
        match self.snapshot.send_now {
            _ if self.snapshot.stopping() && send_now > 0 => queued("waiting for the turn to stop"),
            Some(standing)
                if standing.in_flight() && self.waiting_for_compaction() && send_now > 0 =>
            {
                queued("waiting for compaction")
            }
            Some(chat::SendNow::Requested) if send_now > 0 => queued("sending now…"),
            Some(chat::SendNow::Delivering) if send_now > 0 => {
                ("Queued", Some(format!("goes in at {provider}'s next step")))
            }
            Some(chat::SendNow::Stopped) if send_now > 0 => queued("reply cut short, sending now…"),
            Some(chat::SendNow::Declined) if send_now > 0 => queued("couldn't send early"),
            _ if self.update_holds && !self.followups.is_empty() => queued("held for the update"),
            _ if self.queue_held() => queued("waiting for you"),
            // Everything listed has gone to the agent, which has yet to read it.
            _ if self
                .snapshot
                .queued_messages
                .iter()
                .filter(|queued| queued.delivery == chat::QueueDelivery::WithAgent)
                .count()
                == count =>
            {
                (
                    "Sent",
                    Some(format!(
                        "{provider} reads {} at its next step",
                        if count == 1 { "it" } else { "them" }
                    )),
                )
            }
            _ => ("Queued", None),
        }
    }

    /// Send now, beside the queue's heading while the turn could take what
    /// the provider holds. It names how many go, since it sends them all.
    pub(super) fn send_now_control(&self, transitioning: bool) -> Option<Element<'_, Message>> {
        let count = self.send_now_count();
        // Nothing to send, or a conversation that can take nothing now
        // (disconnected, ended or read-only), offers no Send now; one asked
        // for or declined, or waiting for a stop to finish, stays, saying how
        // it stands.
        if count == 0 || (self.snapshot.send_now.is_none() && !self.send_now_offered()) {
            return None;
        }
        let (label, name): (Cow<'_, str>, Cow<'_, str>) = if count == 1 {
            ("Send now".into(), "Send the queued message now".into())
        } else {
            (
                format!("Send {count} now").into(),
                format!("Send the {count} queued messages now").into(),
            )
        };
        // Enabled, it says how it differs from Stop, the other way to reach
        // a working turn; disabled, it says why, as the heading does: the
        // turn is still stopping, a request is on its way, or the provider
        // found nothing it could take early, which holds until the queue
        // changes.
        let (it, they) = if count == 1 {
            ("it", "it waits")
        } else {
            ("them", "they wait")
        };
        let provider = self.session.launch.provider.label();
        let tooltip: Cow<'_, str> = match self.snapshot.send_now {
            _ if transitioning => {
                "Wait for the conversation to finish changing before sending queued messages."
                    .into()
            }
            _ if self.snapshot.stopping() => {
                format!("{provider} is stopping this turn; send {it} once it has stopped.").into()
            }
            Some(standing) if standing.in_flight() && self.waiting_for_compaction() => format!(
                "{} for {provider} to finish compacting the conversation.",
                if count == 1 { "It waits" } else { "They wait" }
            )
            .into(),
            Some(chat::SendNow::Declined) => format!(
                "{provider} couldn't take {it} early, so {they} in the queue. You can try again \
                 once the queue changes."
            )
            .into(),
            Some(chat::SendNow::Requested) => format!("Asking {provider} to take {it} now…").into(),
            Some(chat::SendNow::Delivering) => format!(
                "{} in at {provider}'s next step, which can wait for work already under way, \
                 such as compacting the conversation.",
                if count == 1 { "It goes" } else { "They go" }
            )
            .into(),
            Some(chat::SendNow::Stopped) => format!(
                "{provider} cut its reply short; {} the next turn.",
                if count == 1 {
                    "it starts"
                } else {
                    "they start"
                }
            )
            .into(),
            None if self.queue_held() => format!(
                "Send {it} to {provider} now, starting the next turn. A message you send goes \
                 after {it}."
            )
            .into(),
            None => {
                // Where Stop also ends background work, say so: that
                // is the difference that makes Send now worth choosing.
                let stop = if self.snapshot.capabilities.interrupt_stops_background {
                    " Stop cancels the turn and its background work."
                } else {
                    ""
                };
                format!(
                    "Send {it} to {provider} now. Subagents and background work keep running; the \
                     reply being written may be cut short.{stop}"
                )
                .into()
            }
        };
        let enabled = self.can_send_now() && !transitioning;
        let control = crate::ui_controls::button::soft(label)
            .icon(Icon::Send)
            .id(card_control_id(self.target.card, "chat-send-now"))
            .name(name)
            .description(tooltip.clone())
            .on_press_maybe(enabled.then(|| action(Action::SendQueuedNow(self.target))));
        // Disabled, it still says why on hover, as the heading does.
        Some(if enabled {
            crate::interaction::tooltip(control, tooltip)
        } else {
            crate::interaction::disabled_tooltip(control, tooltip)
        })
    }

    /// Whether the conversation's status reads "Sending": a message is on
    /// its way, and the queue is not already saying so above a working agent.
    pub(super) fn says_sending(&self) -> bool {
        self.on_its_way() && !(self.queue_sending() && self.status_is_working())
    }

    /// Whether a message has yet to be taken by the provider. One it took
    /// is sent, whatever the conversation has shown of it so far.
    pub(in crate::app::chat_ui) fn on_its_way(&self) -> bool {
        self.commands.unsent().next().is_some()
            || self
                .commands
                .iter()
                .any(|pending| pending.sent.is_some() || !pending.sent_attachments.is_empty())
    }

    /// Whether a message is on its way to the provider. Other commands -
    /// choosing a model or permissions, paging history, answering, stopping -
    /// leave what the conversation is doing as it was until it says otherwise.
    pub(in crate::app::chat_ui) fn sending(&self) -> bool {
        self.commands.outgoing().next().is_some()
            || self
                .commands
                .iter()
                .any(|pending| pending.sent.is_some() || !pending.sent_attachments.is_empty())
    }

    /// The caption that closes a settled transcript, as "Finished 5 min
    /// ago" (and "· runs again at 01:30" while work is scheduled), and the
    /// full time for its tooltip.
    pub(in crate::app::chat_ui) fn closing_caption(&self) -> Option<(String, String)> {
        self.closing().map(|(caption, full, _)| (caption, full))
    }

    /// The closing caption and its full time, as `closing_caption`, and
    /// whether it says the chat runs again, from one reading of the clock.
    pub(in crate::app::chat_ui) fn closing(&self) -> Option<(String, String, bool)> {
        let snapshot = &self.snapshot;
        let idle = snapshot.activity() == crate::agent::ActivityState::Idle
            || (self.silently_parked()
                && !snapshot.busy
                && !snapshot.waiting
                && snapshot.requests.is_empty()
                && !snapshot.is_working());
        if snapshot.has_later
            || !idle
            || !snapshot.queued_messages.is_empty()
            || self.queued.is_some()
            || !self.followups.is_empty()
            || self.sending()
        {
            return None;
        }
        let stamp = self.finished_stamp.as_ref()?;
        let mut caption = self.finished_outcome().caption(&stamp.when);
        // A chat the provider will run again by itself is not done.
        let again = schedule::again(&snapshot.schedule, chat::now_ms().unwrap_or_default());
        if let Some(again) = &again {
            caption = format!("{caption} · {again}");
        }
        Some((caption, stamp.full.clone(), again.is_some()))
    }

    /// The answer the transcript ends on, when it is the agent's own text
    /// and is shown with its footer, so the closing caption can stand in
    /// that footer instead of on a line of its own.
    pub(in crate::app::chat_ui) fn closing_answer(&self) -> Option<&str> {
        if self.selected_subagent.is_some() {
            return None;
        }
        // The last row drawn, not the last item: an answer stopped before
        // its first word draws nothing, and nor does empty reasoning.
        let last = self
            .snapshot
            .items
            .iter()
            .rev()
            .find(|item| turn::renders(&item.content))?;
        // A notice about the last turn is drawn after it, and the close
        // follows that notice on a line of its own.
        let noticed = self
            .turns
            .iter()
            .last()
            .is_some_and(|turn| self.turn_notices(turn).next().is_some());
        (!noticed
            && last.role == chat::Role::Assistant
            && matches!(
                last.content,
                ItemContent::Text {
                    thinking: false,
                    ..
                }
            ))
        .then_some(last.id.as_str())
    }

    /// What closes a settled transcript whose last turn ended without its
    /// provider saying how: when it ended, that its work may or may not be
    /// done, and a way to have the agent look before it goes on. Sending its
    /// own words from the composer is the reader's other way on, so the
    /// action is offered only while there is no draft it would set aside.
    pub(super) fn unknown_outcome_notice(&self) -> Option<Element<'static, Message>> {
        if self.finished_outcome() != TurnOutcome::Unknown {
            return None;
        }
        let (_, full) = self.closing_caption()?;
        let when = &self.finished_stamp.as_ref()?.when;
        let severity = crate::app::NoticeSeverity::Warning;
        let own_stop = self.snapshot.unknown_turn_stopped_by_reader;
        let body = widget::tooltip(
            crate::app::notice_body(self.unknown_outcome_text(when)),
            design::caption(full),
            widget::tooltip::Position::Top,
        );
        let check = self.composer_is_untouched().then(|| {
            let id = card_control_id(self.target.card, "check-and-continue");
            let message = action(Action::CheckAndContinue(self.target));
            let name = "Ask the agent to check its work, then carry on";
            // After the reader's own Stop, carrying on is the lesser choice.
            if own_stop {
                crate::app::notice_surface_quiet_action(
                    severity,
                    CHECK_AND_CONTINUE_LABEL,
                    name,
                    id,
                    message,
                )
            } else {
                crate::app::notice_surface_action(
                    severity,
                    CHECK_AND_CONTINUE_LABEL,
                    name,
                    id,
                    message,
                )
            }
        });
        Some(
            widget::container(crate::app::notice_surface(
                severity,
                body.into(),
                check,
                false,
            ))
            .max_width(super::super::layout::READING_COLUMN)
            .into(),
        )
    }

    /// What the unknown-outcome notice says. After the reader's own Stop it
    /// says so first, and the way on is offered as the lesser choice, so it
    /// doesn't read as a push to resume what they just stopped.
    pub(in crate::app::chat_ui) fn unknown_outcome_text(&self, when: &str) -> String {
        let mut text = if self.snapshot.unknown_turn_stopped_by_reader {
            format!(
                "Stopped {when}. Some of its work may have finished first, so check what it did before relying on it."
            )
        } else {
            format!(
                "This turn ended {when} without reporting whether its work finished. Check what it did before relying on it."
            )
        };
        // A chat the provider will run again by itself is not done, and may
        // find out for itself.
        if let Some(again) =
            schedule::again(&self.snapshot.schedule, chat::now_ms().unwrap_or_default())
        {
            text = format!("{text} This chat {again}.");
        }
        text
    }

    /// How the last turn ended, for the stamp that closes a settled
    /// transcript. The turn's own outcome is kept from when it finished, so a
    /// later notice does not rewrite it; an error standing now is still said,
    /// since a reader may have nowhere else to learn of it.
    pub(in crate::app::chat_ui) fn finished_outcome(&self) -> TurnOutcome {
        self.finished_stamp
            .as_ref()
            .filter(|stamp| Some(stamp.at) == self.snapshot.finished_at)
            .map_or_else(|| TurnOutcome::of(&self.snapshot), |stamp| stamp.outcome)
            // The closing of a card moved elsewhere is not the agent's error;
            // the closed card says what happened.
            .with_error(
                self.reported_errors()
                    .any(|error| !self.expected_remote_close_error(error)),
            )
    }

    /// The errors this conversation reports as its state: its own and its
    /// provider's, leaving out notices of things the agent carried on past.
    pub(in crate::app::chat_ui) fn reported_errors(&self) -> impl Iterator<Item = &str> {
        self.own_error()
            .into_iter()
            .chain(self.snapshot.error.as_deref())
            .filter(|message| !chat::failure::is_notice(message))
    }

    /// What the logical copy/selection catalog is built from, as revisions
    /// compared by value. Building it costs a lookup of the selected child
    /// and never reads a transcript, a disclosure set or a diagnostic's text.
    ///
    /// Cache preparation advances `presentation_revision` for every presented
    /// text or ordering edit, including the item list of the selected child,
    /// and only for those: metadata-only heartbeats and hidden-child streams
    /// leave it alone. The parent's grouping into turns is stamped on its own,
    /// because a regroup with unchanged items does not advance that epoch.
    /// Which failure incidents exist and where they anchor is their content
    /// revision. Together with the selected scope these cover everything an
    /// incident's exposure reads.
    pub(in crate::app::chat_ui) fn selection_key(&self) -> SelectionKey {
        let selected = self
            .selected_subagent
            .as_ref()
            .and_then(|id| self.snapshot.subagents.iter().find(|agent| &agent.id == id));
        SelectionKey {
            scope: self.selected_subagent.clone(),
            presentation: self.presentation_revision,
            turns: self.turns.stamp(),
            busy: selected.map_or(self.snapshot.busy, |agent| agent.is_running()),
            expanded: match &self.selected_subagent {
                Some(child) => self.child_expanded.get(child).map(Revised::stamp),
                None => Some(self.expanded.stamp()),
            },
            opened: self.opened.stamp(),
            tool_groups_expanded: self.tool_groups_expanded,
            failures: self.failure_ui.exposure(),
            queued: self
                .local_prompt()
                .map(|local| (local.source.id, local.presentation.revision)),
        }
    }

    pub(super) fn scroll_aliases(
        &self,
        child: Option<&chat::Subagent>,
    ) -> std::rc::Rc<scroll::Aliases> {
        let scope = child.map(|agent| agent.id.as_str());
        let items = &self.snapshot.items;
        let presented = child.map_or(items.as_slice(), |child| child.items.as_slice());
        let turns = self.turns.stamp();
        let mut memo = self.scroll_aliases.borrow_mut();
        let parent_ids_unchanged = scope.is_none()
            && self.snapshot_synced.borrow().as_ptr() == Arc::as_ptr(&self.snapshot);
        // The visible transcript's IDs and the parent's step grouping name
        // the anchors. A streamed edit to a row's text changes neither.
        if let Some(memo) = memo.as_ref().filter(|memo| {
            memo.scope.as_deref() == scope
                && memo.turns == turns
                && memo.item_count == presented.len()
                && (memo.snapshot.as_ptr() == Arc::as_ptr(&self.snapshot)
                    || (parent_ids_unchanged && memo.item_ids == Some(self.parent_item_ids_stamp))
                    || memo
                        .aliases
                        .item_names()
                        .take(memo.item_count)
                        .eq(presented.iter().map(|item| item.id.as_str())))
        }) {
            return memo.aliases.clone();
        }
        let aliases = std::rc::Rc::new(scroll::Aliases::new(
            presented
                .iter()
                .map(|item| (scroll::item_id(&item.id), item.id.as_str()))
                .chain(self.turns.iter().flat_map(|turn| {
                    let key = turn
                        .steps
                        .iter()
                        .filter_map(|step| items.get(step.index))
                        .find(|item| !turn::is_carded_edit(item));
                    turn.steps.iter().filter_map(move |step| {
                        let key = key?;
                        let item = items.get(step.index)?;
                        (!turn::is_carded_edit(item))
                            .then(|| (scroll::steps_id(&key.id), item.id.as_str()))
                    })
                })),
        ));
        *memo = Some(ScrollAliases {
            scope: scope.map(str::to_owned),
            item_count: presented.len(),
            turns,
            snapshot: Arc::downgrade(&self.snapshot),
            item_ids: scope.is_none().then_some(self.parent_item_ids_stamp),
            aliases: aliases.clone(),
        });
        aliases
    }

    /// Note the inputs the transcript presents now. When they changed, the
    /// selection document changed, though its catalog is built only once
    /// something reads it.
    pub(in crate::app::chat_ui) fn observe_selection_document(&self) {
        let key = self.selection_key();
        self.observe_selection_key(&mut self.selection_document.borrow_mut(), key);
    }

    pub(super) fn observe_selection_key(
        &self,
        document: &mut SelectionDocument,
        key: SelectionKey,
    ) {
        if document.presented.as_ref() != Some(&key) {
            document.presented = Some(key);
            self.find_navigation.changed_document();
        }
    }

    /// The selected scope's selection, kept across views and scopes.
    pub(in crate::app::chat_ui) fn selection_bookmark(
        &self,
    ) -> std::rc::Rc<std::cell::RefCell<selection::Bookmark>> {
        self.selection_bookmarks
            .borrow_mut()
            .entry(self.selected_subagent.clone())
            .or_default()
            .clone()
    }

    pub(in crate::app::chat_ui) fn ready_selection_catalog(
        &self,
    ) -> Option<Arc<selection::Catalog>> {
        let key = self.selection_key();
        let mut document = self.selection_document.borrow_mut();
        self.observe_selection_key(&mut document, key);
        document
            .built
            .as_ref()
            .filter(|(key, _)| document.presented.as_ref() == Some(key))
            .map(|(_, catalog)| Arc::clone(catalog))
    }

    pub(in crate::app::chat_ui) fn start_selection_catalog(&self) -> Task<Message> {
        let mut document = self.selection_document.borrow_mut();
        let key = self.selection_key();
        self.observe_selection_key(&mut document, key.clone());
        if document.building.is_some()
            || document
                .built
                .as_ref()
                .is_some_and(|(built, _)| *built == key)
        {
            return Task::none();
        }

        static NEXT_JOB: AtomicU64 = AtomicU64::new(0);
        let job = NEXT_JOB.fetch_add(1, Ordering::Relaxed);
        document.building = Some(SelectionBuild {
            job,
            key,
            copy: None,
        });
        let previous = document.built.as_ref().map(|(_, catalog)| catalog.clone());
        let source = self.selection_source();
        let target = self.target;
        cosmic::task::future(async move {
            let catalog = tokio::task::spawn_blocking(move || source.build(previous.as_deref()))
                .await
                .ok();
            action(Action::SelectionPrepared(
                target,
                selection::Prepared { job, catalog },
            ))
        })
    }

    pub(in crate::app::chat_ui) fn request_selection_copy(
        &self,
        request: selection::CopyRequest,
    ) -> Task<Message> {
        let catalog = self.ready_selection_catalog();
        if request.document != self.find_navigation.document_epoch() || !request.intent.is_current()
        {
            return Task::none();
        }
        if let Some(catalog) = catalog {
            return request.copy(move || catalog);
        }

        let key = self.selection_key();
        let task = self.start_selection_catalog();
        let mut document = self.selection_document.borrow_mut();
        let build = document.building.as_mut().expect("cold catalog worker");
        if build.key == key {
            build.copy = Some(request);
            return task;
        }

        // A previous revision is still being built. This explicit copy owns
        // the current immutable source, even if the view changes again while
        // it waits for the clipboard.
        let source = self.selection_source();
        request.copy(move || source.build(None))
    }

    pub(in crate::app::chat_ui) fn accept_selection_catalog(
        &self,
        ready: selection::Prepared,
    ) -> Option<Task<Message>> {
        let mut document = self.selection_document.borrow_mut();
        if document.building.as_ref()?.job != ready.job {
            return None;
        }
        let build = document.building.take().expect("matching catalog worker");
        let key = self.selection_key();
        self.observe_selection_key(&mut document, key.clone());
        let Some(catalog) = ready.catalog else {
            return Some(Task::none());
        };
        if self.visible.load(Ordering::Relaxed) && build.key == key {
            document.built = Some((build.key, catalog.clone()));
        }
        Some(
            build
                .copy
                .map_or_else(Task::none, |request| request.copy(move || catalog)),
        )
    }

    #[cfg(test)]
    pub(in crate::app::chat_ui) fn selection_document(
        &self,
    ) -> (
        Arc<selection::Catalog>,
        std::rc::Rc<std::cell::RefCell<selection::Bookmark>>,
    ) {
        let catalog = self.ready_selection_catalog().unwrap_or_else(|| {
            let mut document = self.selection_document.borrow_mut();
            let catalog = self
                .selection_source()
                .build(document.built.as_ref().map(|(_, catalog)| catalog.as_ref()));
            document.built = Some((self.selection_key(), catalog.clone()));
            catalog
        });
        (catalog, self.selection_bookmark())
    }

    pub(super) fn selection_source(&self) -> selection::Source {
        let selected = self
            .selected_subagent
            .as_ref()
            .and_then(|id| self.snapshot.subagents.iter().find(|agent| &agent.id == id));
        let items = selected.map_or(self.snapshot.items.as_slice(), |agent| {
            agent.items.as_slice()
        });
        let mut builder = selection::Source::default();
        if let Some(agent) = selected {
            for item in items {
                if let Some((incident, first)) = self.failure_ui.child_item(&agent.id, &item.id) {
                    if first {
                        self.selection_failure(&mut builder, incident);
                    }
                    continue;
                }
                self.selection_item(&mut builder, item, turn::slot_of(item), true);
            }
            // After the subagent's work, as its transcript draws them.
            for incident in self.failure_ui.incidents.iter().filter(|incident| {
                self.incident_has_child_detail(incident, &agent.id)
                    && !agent.items.iter().any(|item| {
                        self.failure_ui
                            .child_item(&agent.id, &item.id)
                            .is_some_and(|(found, _)| found.key == incident.key)
                    })
            }) {
                self.selection_failure(&mut builder, incident);
            }
        } else {
            for incident in self.failure_ui.incidents.iter().filter(|incident| {
                !incident.active_recovery
                    && incident.child_scope.is_none()
                    && incident.anchor.is_none()
            }) {
                self.selection_failure(&mut builder, incident);
            }
            for turn in &self.turns {
                // What the exchange draws, row by row as the transcript
                // draws it, with its notices among the rows as they are
                // placed there. A closed strip of steps selects none.
                let steps_shown = self.steps_shown(turn);
                let notices = self.placed_turn_notices(turn);
                let select_notices = |builder: &mut selection::Source, rows| {
                    for (_, incident) in notices.iter().filter(|(before, _)| *before == rows) {
                        self.selection_failure(builder, incident);
                    }
                };
                select_notices(&mut builder, 0);
                let mut rows = 0;
                self.for_each_turn_part(turn, |placement| match placement {
                    // An item with no row yet, such as one still being
                    // prepared, is selected as its part of the exchange
                    // is: a prompt or prose always, a step only while the
                    // steps are open.
                    Placement::Unplaced(item) => {
                        let is = |index: usize| items.get(index).is_some_and(|it| it.id == item.id);
                        let slot = if turn.prompt.iter().any(|index| is(*index)) {
                            Some(turn::Slot::Prose)
                        } else if let Some(placed) =
                            turn.prose.iter().find(|placed| is(placed.index))
                        {
                            Some(placed.slot)
                        } else {
                            steps_shown.then(|| turn::slot_of(item))
                        };
                        if let Some(slot) = slot {
                            self.selection_item(&mut builder, item, slot, true);
                        }
                    }
                    Placement::Row(part, _) => {
                        for (index, slot) in self.turn_part_items(turn, part, steps_shown) {
                            if let Some(item) = items.get(index) {
                                self.selection_item(&mut builder, item, slot, true);
                            }
                        }
                        rows += 1;
                        select_notices(&mut builder, rows);
                    }
                });
            }
            if let Some(local) = self.local_prompt()
                && let Some(prepared) = &local.presentation.prepared
            {
                builder.indexed(
                    "queued-prompt",
                    &[2],
                    prepared.full.plain(),
                    prepared.full.plain_prefixes(),
                );
            }
        }
        builder
    }

    pub(super) fn selection_failure_preview<'a>(
        &'a self,
        incident: &failure::Incident,
    ) -> Option<(u64, &'a str)> {
        self.failure_ui
            .expanded
            .contains(&incident.key)
            .then_some(())?;
        let (preview, _) = self.failure_preview(&incident.key)?;
        Some((failure::diagnostic_preview_identity(&incident.key), preview))
    }

    pub(super) fn selection_failure(
        &self,
        builder: &mut selection::Source,
        incident: &failure::Incident,
    ) {
        if let Some((identity, preview)) = self.selection_failure_preview(incident) {
            builder.logical(identity, Arc::from(preview));
        }
    }

    pub(super) fn selection_item(
        &self,
        builder: &mut selection::Source,
        item: &chat::Item,
        slot: turn::Slot,
        detail: bool,
    ) {
        if item.role == chat::Role::User && !matches!(item.content, ItemContent::Delivery { .. }) {
            if matches!(item.content, ItemContent::Text { .. }) {
                if let Some(prompt) = self.prepared_prompt(item) {
                    let text = prompt.shown(self.row_expanded(item));
                    builder.indexed(&item.id, &[2], text.plain(), text.plain_prefixes());
                }
            } else if matches!(item.content, ItemContent::Image { .. }) {
                if let Some(text) = self
                    .prepared_literal(item)
                    .and_then(literal_content::Content::image_prompt)
                {
                    builder.indexed(&item.id, &[2], text.plain(), text.plain_prefixes());
                }
            } else {
                let (text, _, _) = self.prompt_text(item);
                builder.plain(&item.id, &[2], text.into());
            }
            return;
        }
        let Some(cached) = self.presentation_cache().get(self.cache_key(item)) else {
            return;
        };
        if cached.placeholder {
            return;
        }
        if let Some(literal) = self.prepared_literal(item) {
            // Monitor previews are visible; other notices disclose their body.
            if matches!(
                item.content,
                ItemContent::Delivery {
                    kind: chat::DeliveryKind::Notice,
                    ..
                }
            ) && !self.row_expanded(item)
                && !matches!(&item.content, ItemContent::Delivery { summary, .. } if summary.starts_with("Monitor event: "))
            {
                return;
            }
            literal.catalog(builder, item, self.row_expanded(item));
            return;
        }
        if literal_content::Prepared::required(&item.content) {
            return;
        }
        if slot == turn::Slot::Thinking && !self.row_expanded(item) {
            return;
        }
        if matches!(item.content, ItemContent::Delivery { .. }) && !self.row_expanded(item) {
            return;
        }
        if matches!(
            item.content,
            ItemContent::Text { .. } | ItemContent::Delivery { .. }
        ) {
            if let ItemContent::Delivery {
                kind: chat::DeliveryKind::Notice,
                body,
                ..
            } = &item.content
            {
                let _ = body; // Literal Notice is indexed only from its exact accepted DTO above.
            } else {
                builder.markdown(&item.id, &[0], cached.markdown.snapshot_items());
            }
        }
        // What a coordinating step said and collected is drawn only in its
        // open detail: a card's, under each step's row that is open, its
        // call only where that is unfolded too.
        let card = cached
            .coordination
            .as_deref()
            .filter(|coordinated| coordinated.is_card());
        let open = card.map(|coordinated| self.card_disclosure(item, coordinated));
        if let Some(coordinated) = &cached.coordination
            && detail
        {
            let mut index = 0;
            for (place, step) in coordinated.steps().iter().enumerate() {
                let shown = match &open {
                    Some(open) => open[place],
                    None => self.row_expanded(item),
                };
                for content in step.contents() {
                    if shown {
                        builder.markdown(&item.id, &[1, index as u32], content.snapshot_items());
                    }
                    index += 1;
                }
            }
            // What its agent reported, drawn there from the report's own
            // document once that is parsed.
            if self.row_expanded(item)
                && let Some((report, reported)) = self.folded_report(item)
                && reported.document.is_some()
                && !reported.placeholder
            {
                builder.markdown(&report.id, &[0], reported.markdown.snapshot_items());
            }
        }
        let raw = match &open {
            Some(open) => open.last().copied().unwrap_or(false),
            None => self.row_expanded(item),
        };
        if detail && raw {
            if let Some(input) = &cached.tool_input {
                builder.indexed(
                    &item.id,
                    &[4],
                    input.text.clone(),
                    input.reader_source.prefixes(),
                );
            }
            if let Some(output) = &cached.tool_output
                && !output.text.is_empty()
            {
                builder.indexed(
                    &item.id,
                    &[5],
                    output.text.clone(),
                    output.reader_source.prefixes(),
                );
            }
            for (index, patch) in cached.patches.iter().enumerate() {
                if !patch.text.is_empty() {
                    builder.indexed(
                        &item.id,
                        &[6, index as u32],
                        patch.text.clone(),
                        patch.reader_source.prefixes(),
                    );
                }
            }
        }
    }

    pub(super) fn child_item_revision(
        &self,
        agent: &chat::Subagent,
        index: usize,
        item: &chat::Item,
        cached: &CachedItem,
        dark: bool,
    ) -> u64 {
        use std::hash::{Hash, Hasher};
        let mut revision = crate::fingerprint::hasher();
        (
            self.row_owners.identity(item),
            cached.revision,
            cached.stamp.as_ref().map(|(_, label, full)| (label, full)),
            self.row_expanded(item),
            self.child_find_revision(),
            dark,
            cached.shows_figures().then(|| self.figures.version()),
        )
            .hash(&mut revision);
        if let Some(coordinated) = &cached.coordination {
            for page in coordinated.shown_pages() {
                self.page_previews.revisions(page.id).hash(&mut revision);
            }
        }
        // A change's cards are drawn again as their patches are read and
        // styled in the background.
        if !cached.edits.is_empty() {
            (self.syntax_theme, cached.edit_previews(self.syntax_theme)).hash(&mut revision);
        }
        // A picture is drawn again as its pixels are read, or given up on.
        if matches!(item.content, ItemContent::Image { .. }) {
            (
                cached.image.as_ref().map(iced::widget::image::Handle::id),
                cached.image_source.is_some(),
                cached.image_wait.is_some(),
                cached.image_unavailable,
                cached.image_unreadable,
                self.preview_requested(item),
            )
                .hash(&mut revision);
        }
        if item.content.is_step() {
            disclosure::item_duration_fingerprint(item).hash(&mut revision);
            agent
                .items
                .last()
                .is_some_and(|last| last.id == item.id)
                .hash(&mut revision);
        }
        if matches!(item.content, ItemContent::Text { thinking: true, .. }) {
            let finished = reasoning_finished(&agent.items, agent.is_running(), index);
            (
                finished,
                reasoning_elapsed(&agent.items, index, finished, None),
            )
                .hash(&mut revision);
        }
        self.row_copy_feedback(item)
            .map(|feedback| (&feedback.key, feedback.refusal.as_deref()))
            .hash(&mut revision);
        if let Some(coordinated) = cached.coordination.as_deref() {
            let mut unfolded: Vec<_> = self.row_unfolded_parts(item).collect();
            unfolded.sort_unstable();
            unfolded.hash(&mut revision);
            self.card_disclosure(item, coordinated).hash(&mut revision);
        }
        revision.finish()
    }

    pub(super) fn child_find_revision(&self) -> Option<(u64, u64)> {
        self.find.as_ref().map(|_| {
            (
                self.find_navigation.search_epoch(),
                find_navigation::render_revision(self.target),
            )
        })
    }

    #[cfg(test)]
    pub(super) fn view<'a>(
        &'a self,
        recovery: Option<auth_recovery::Recovery>,
        transition: impl Into<ViewTransition<'a>>,
        enter_sends: bool,
        shortcuts: &crate::settings::KeyboardShortcuts,
        content_width: f32,
        transcript_clearance: f32,
        place: Place,
        accepting_drops: bool,
        accounts: Option<ChatAccounts<'a>>,
        offers: Vec<Offer<'a>>,
        fresh_available: bool,
    ) -> Element<'a, Message> {
        self.view_with_resets(
            recovery,
            transition,
            enter_sends,
            crate::settings::default_context_usage_display(),
            crate::settings::ComposerStatusBar::default(),
            shortcuts,
            content_width,
            f32::INFINITY,
            transcript_clearance,
            place,
            accepting_drops,
            accounts,
            offers,
            None,
            fresh_available,
            None,
            false,
            false,
            self.send_refusal(fresh_available).map(|(_, note)| note),
            true,
            None,
            None,
            Vec::new(),
            1.0,
        )
    }

    pub(super) fn view_with_resets<'a>(
        &'a self,
        recovery: Option<auth_recovery::Recovery>,
        transition: impl Into<ViewTransition<'a>>,
        enter_sends: bool,
        context_display: crate::settings::AccountUsageDisplay,
        status_bar: crate::settings::ComposerStatusBar,
        shortcuts: &crate::settings::KeyboardShortcuts,
        content_width: f32,
        pane_height: f32,
        transcript_clearance: f32,
        place: Place,
        accepting_drops: bool,
        accounts: Option<ChatAccounts<'a>>,
        offers: Vec<Offer<'a>>,
        reset_controls: Option<crate::app::account_ui::resets::Controls>,
        fresh_available: bool,
        provider_note: Option<String>,
        waiting_for_account_home: bool,
        waiting_for_workspace: bool,
        send_refusal: Option<String>,
        provider_available: bool,
        pane_title: Option<&str>,
        prompt_answering: Option<crate::prompt_answering_ui::SessionReview>,
        // Requests this conversation's agent made of the person outside its
        // provider's prompts, such as for scheduled work, drawn by the
        // application beside the provider's own.
        app_requests: Vec<Element<'a, Message>>,
        surface_scale: f32,
    ) -> Element<'a, Message> {
        let transition = transition.into();
        let transitioning = !matches!(transition, ViewTransition::Idle);
        if self.awaiting_admission() {
            return self.pending_admission_view(
                transcript_clearance,
                super::super::pending_admission::PendingPane::Waiting {
                    held: None,
                    retry: false,
                },
            );
        }
        let target = self.target;
        // Nothing is sent past a first message still waiting to go.
        let available = self.composer_available(transitioning);
        // A new chat can't be made while the shared workspace is held.
        let can_copy_draft = available && provider_available && !waiting_for_workspace;
        let snapshot = &self.snapshot;
        // One theme lookup and one settings value per frame, rather than one
        // per rendered message.
        // Answers are read at a size above the shell's own captions and
        // controls, and code inside them at the body size rather than the
        // three quarters of it iced defaults to, which put a code span at
        // ten pixels.
        let dark = cosmic::theme::is_dark();
        let active_theme = cosmic::theme::active();
        let markdown_settings = design::markdown_settings(&active_theme, design::TEXT_TRANSCRIPT);
        let selected = self
            .selected_subagent
            .as_ref()
            .and_then(|id| snapshot.subagents.iter().find(|agent| &agent.id == id));
        // Overscan can still build a pane after its transcript was hidden.
        let show_transcript = self.is_visible();
        let transcript_part = crate::ui_trace::part(crate::ui_trace::Phase::View, "transcript");
        let unloaded = if selected.is_none() {
            self.unloaded_history()
        } else {
            Unloaded::default()
        };
        let mut transcript = VirtualRows::new();
        let mut main_transcript = None;
        let child_has_activity = selected
            .is_some_and(|agent| self.closing_activity(transitioning, Some(agent)).is_some());
        if let Some(agent) = selected.filter(|_| show_transcript) {
            // Antigravity streams a subagent's steps that need approval, and
            // may leave out its reads, its messages and its report, so a short
            // transcript is not a broken one.
            if self.session.launch.provider == Provider::Antigravity {
                transcript.push(
                    design::caption(ANTIGRAVITY_CHILD_STEPS)
                        .class(cosmic::theme::Text::Custom(design::muted_text))
                        .into(),
                );
            }
            if let Some(placeholder) = child_placeholder(agent, child_has_activity) {
                transcript.push(transcript_body(placeholder, target));
            }
            let mut gallery_rest = 0;
            for (index, item) in agent.items.iter().enumerate() {
                // Drawn already, as a tile of the gallery before it.
                if gallery_rest > 0 {
                    gallery_rest -= 1;
                    continue;
                }
                if let Some((incident, first)) = self.failure_ui.child_item(&agent.id, &item.id) {
                    if first {
                        let anchor = self.find_anchor(&item.id);
                        self.push_notice_row(
                            &mut transcript,
                            incident,
                            reset_controls.as_ref(),
                            anchor,
                        );
                    }
                    continue;
                }
                let Some(cached) = self.child_cache.get(self.cache_key(item)) else {
                    continue;
                };
                // As in the lead's transcript, a thought with nothing to
                // read is working time, not a row.
                if reasoning::contentless(&item.content) {
                    continue;
                }
                let run = images::tiles::run_length(
                    agent.items[index..]
                        .iter()
                        .map(|next| self.tiled_from(next, item.role)),
                );
                if run > 1 {
                    use std::hash::{Hash, Hasher};
                    let pictures: Vec<&chat::Item> = agent.items[index..index + run]
                        .iter()
                        .map(|item| &**item)
                        .collect();
                    let from_reader = item.role == chat::Role::User;
                    let mut key = std::hash::DefaultHasher::new();
                    ("selected-child-gallery", &item.id).hash(&mut key);
                    let mut revision = std::hash::DefaultHasher::new();
                    let mut aliases = Vec::with_capacity(2 * run);
                    for (offset, picture) in pictures.iter().enumerate() {
                        picture.id.hash(&mut revision);
                        if let Some(cached) = self.child_cache.get(self.cache_key(picture)) {
                            self.child_item_revision(agent, index + offset, picture, cached, dark)
                                .hash(&mut revision);
                        }
                        aliases.push(scroll::item_id(&picture.id));
                        aliases.push(self.find_anchor(&picture.id));
                    }
                    transcript.lazy(
                        key.finish(),
                        revision.finish(),
                        gallery_height(&pictures, content_width, from_reader),
                        aliases,
                        // The reader's pictures open an exchange, as their
                        // message would; the subagent's are blocks of its work.
                        Some(if from_reader {
                            Rhythm::Opening
                        } else {
                            Rhythm::Block
                        }),
                        0.0,
                        move || {
                            scroll::item(
                                &item.id,
                                widget::container(self.gallery_view(&pictures, from_reader))
                                    .id(self.find_anchor(&item.id))
                                    .width(Length::Fill),
                            )
                        },
                    );
                    gallery_rest = run - 1;
                    continue;
                }
                // Drawn by delivery_view, as in the main transcript.
                let delivery = item.role == chat::Role::User
                    && matches!(item.content, ItemContent::Delivery { .. });
                let footer = if delivery {
                    if self.delivery_carries_actions(item) {
                        MESSAGE_ACTION_FOOTER
                    } else {
                        0.0
                    }
                } else if (item.role == chat::Role::User && !item.content.is_step())
                    || matches!(item.content, ItemContent::Text { .. })
                {
                    MESSAGE_ACTION_FOOTER
                } else {
                    0.0
                };
                use std::hash::{Hash, Hasher};
                let mut key = crate::fingerprint::hasher();
                ("selected-child-item", &item.id).hash(&mut key);
                if self.colliding_row_ids.contains(&item.id) {
                    index.hash(&mut key);
                }
                let revision = self.child_item_revision(agent, index, item, cached, dark);
                // The subagent's own messages to it open its exchanges; the
                // rest of its work keeps the main transcript's rhythm.
                let rhythm = if delivery {
                    if step::is_compaction_notice(&item.content) {
                        Rhythm::Block
                    } else {
                        Rhythm::Line
                    }
                } else if item.role == chat::Role::User && !item.content.is_step() {
                    Rhythm::Opening
                } else if turn::is_carded_edit(item) {
                    Rhythm::Block
                } else {
                    let card = cached
                        .coordination
                        .as_deref()
                        .is_some_and(|coordinated| coordinated.is_card());
                    Rhythm::of(item, turn::slot_of(item), card)
                };
                let estimate = row_estimate(item, rhythm, footer, content_width);
                let row_index = transcript.lazy(
                    key.finish(),
                    revision,
                    estimate,
                    vec![scroll::item_id(&item.id), self.find_anchor(&item.id)],
                    Some(rhythm),
                    footer,
                    move || {
                        scroll::item(
                            &item.id,
                            widget::container(
                                if item.role == chat::Role::User && !item.content.is_step() {
                                    if matches!(item.content, ItemContent::Delivery { .. }) {
                                        self.delivery_view(item, cached, markdown_settings)
                                    } else {
                                        self.prompt_view(item)
                                    }
                                } else if let Some(coordinated) = cached
                                    .coordination
                                    .as_deref()
                                    .filter(|coordinated| coordinated.is_card())
                                {
                                    // Other child rows build their content for each
                                    // view. Keep this card's head and geometry
                                    // when only another page's preview arrives.
                                    let page_heads = coordinated
                                        .steps()
                                        .iter()
                                        .map(|step| {
                                            step.shown_page().map(|shown| {
                                                retained::kept(revision, move || {
                                                    self.artifact_view(item, shown, step.place)
                                                })
                                            })
                                        })
                                        .collect();
                                    self.coordination_card_with_page_head(
                                        item,
                                        cached,
                                        coordinated,
                                        markdown_settings,
                                        page_heads,
                                    )
                                } else {
                                    match &item.content {
                                        ItemContent::Text { .. } => self.kept_child_prose(
                                            index,
                                            item,
                                            cached,
                                            revision,
                                            markdown_settings,
                                        ),
                                        ItemContent::Image { .. } => {
                                            self.image_preview(item, cached)
                                        }
                                        _ if turn::is_carded_edit(item) => {
                                            self.changes_cards_view(item, cached)
                                        }
                                        _ => self.step_view(item, cached, markdown_settings),
                                    }
                                },
                            )
                            .id(self.find_anchor(&item.id))
                            .width(Length::Fill),
                        )
                    },
                );
                let _ = row_index; // Virtual placeholder bounds supply item anchors.
            }
            // How the subagent itself ended, when no item of its own carries
            // it: after the work it did, where it happened.
            for incident in self
                .failure_ui
                .incidents
                .iter()
                .filter(|incident| self.incident_has_child_detail(incident, &agent.id))
            {
                let has_item = agent.items.iter().any(|item| {
                    self.failure_ui
                        .child_item(&agent.id, &item.id)
                        .is_some_and(|(found, _)| found.key == incident.key)
                });
                if !has_item {
                    self.push_notice(&mut transcript, incident, reset_controls.as_ref());
                }
            }
            // While it works, the closing line says what it is doing, unless
            // that is only how it stands, which the bar under the transcript
            // says already. How it ended, the bar says alone.
            if let Some((glyph, label)) = self.closing_activity(transitioning, Some(agent))
                && label != self.native_child_status(agent)
                && label != self.subagent_state(agent).0
                && let Some(row) = self.closing_row(glyph, label, None, Some(agent))
            {
                transcript.push_line(row);
            }
        } else if show_transcript {
            main_transcript = Some(self.main_transcript_descriptors(
                content_width,
                markdown_settings,
                dark,
                unloaded,
                transitioning,
                reset_controls.as_ref(),
            ));
        }
        // A chat's heading is the conversation's own name or nothing at all.
        //
        // It used to be followed by the newest system item's first line,
        // pinned on every frame. That row was status narration of the kind
        // this surface has been shedding: it cost the transcript a row
        // whatever the provider had put in it, a reader could not act on it,
        // and a genuine failure reaches them through the error surface
        // further down. Notices are prose in the transcript now, beside the
        // rest of what the session said.
        //
        // The pane's header names the pane, and a provider's name for its
        // conversation becomes that name, so repeating it here stacked the
        // same words twice. The heading stays only where it says something
        // the header doesn't: a pane the user renamed, or the primary chat of
        // a channel the user named.
        let mut content: Vec<Element<'_, Message>> = snapshot
            .title
            .iter()
            .filter(|title| !pane_title.is_some_and(|shown| names_same_pane(title, shown)))
            .map(|title| -> Element<'_, Message> { design::heading(title.as_str()).into() })
            .collect();
        if self.changes.open {
            content.push(self.changes_view(content_width));
        }
        // A plan is consulted rather than read, so it is pinned above the
        // transcript that scrolls under it. Inside the transcript it went out
        // of reach with the first thing the agent did after publishing it,
        // which is precisely when a reader starts asking what is left.
        // A failure is part of the conversation's record, so it is the last
        // entry in the transcript rather than a line pinned above the
        // composer: it scrolls away with what it was about instead of
        // staying on screen until the next command happens to clear it.
        content.extend(self.plan_view());
        if let Some(error) = self.preparation.error() {
            content.push(
                widget::row::with_children(vec![
                    design::caption(error.to_owned()).width(Length::Fill).into(),
                    crate::ui_controls::button::secondary("Retry loading")
                        .on_press(action(Action::RetryMarkdown(target)))
                        .into(),
                ])
                .spacing(step::GAP_S)
                .width(Length::Fill)
                .into(),
            );
        }
        if let Some(query) = &self.find {
            content.push(
                widget::row::with_children(vec![
                    // Enter and Escape are answered by the field that holds
                    // the keyboard, however it got there: a click, Ctrl+F or
                    // the Previous and Next buttons handing it back.
                    crate::interaction::focused_key(
                        crate::ui_controls::field::search("Find in conversation", query)
                            .id(card_control_id(target.card, "chat-find"))
                            .on_input(move |query| action(Action::Find(target, query)))
                            .width(Length::Fill),
                        move |event| {
                            let keyboard::Event::KeyPressed {
                                key: keyboard::Key::Named(key),
                                modifiers,
                                ..
                            } = event
                            else {
                                return None;
                            };
                            match key {
                                keyboard::key::Named::Escape => {
                                    Some(action(Action::CloseFind(target)))
                                }
                                keyboard::key::Named::Enter
                                    if !modifiers.control()
                                        && !modifiers.alt()
                                        && !modifiers.logo() =>
                                {
                                    Some(action(Action::FindNext(target, !modifiers.shift())))
                                }
                                _ => None,
                            }
                        },
                    ),
                    design::caption(if let Some(error) = self.find_error() {
                        error.to_owned()
                    } else if self.find_searching() {
                        "Searching…".to_owned()
                    } else if self.find_matches.is_empty() {
                        "0 matches".to_owned()
                    } else {
                        format!(
                            "{} of {} {}",
                            self.find_index + 1,
                            self.find_matches.len(),
                            if selected.is_some() { "items" } else { "turns" }
                        )
                    })
                    .into(),
                    small_icon(
                        Icon::ChevronUp,
                        crate::interaction::find_tips::previous(),
                        Action::FindNext(target, false),
                    ),
                    small_icon(
                        Icon::ChevronDown,
                        crate::interaction::find_tips::next(),
                        Action::FindNext(target, true),
                    ),
                    small_icon(
                        Icon::Close,
                        crate::interaction::find_tips::close(),
                        Action::CloseFind(target),
                    ),
                ])
                .align_y(Alignment::Center)
                .spacing(step::GAP_S)
                .into(),
            );
            if self.find_error().is_some() {
                content.push(
                    crate::ui_controls::button::secondary("Retry search")
                        .on_press(action(Action::FindRetry(target)))
                        .into(),
                );
            }
        }
        // The scroll viewport spans the pane, so its scrollbar follows the
        // pane edge, while the rows keep the reading column the composer
        // shares and its leading inset. The trailing side keeps extra
        // clearance for the pane toggle, which also protects a row scrolled
        // beneath that fixed control. The viewport runs right up to whatever
        // is pinned above and below it, the composer included, so a line
        // scrolling past either edge meets that surface rather than a strip
        // of pane laid over it. The gap the pane keeps between its blocks
        // moves inside the viewport instead: it is the room the first and
        // last rows rest at, and scrolled content passes through it.
        let above = content;
        let has_above = !above.is_empty();
        let mut content: Vec<Element<'_, Message>> = Vec::new();
        #[cfg(test)]
        TRANSCRIPT_ROWS.with(|rows| {
            let count = main_transcript
                .as_ref()
                .map_or(transcript.children.len(), |built| built.descriptors.len());
            rows.set(rows.get() + count);
        });
        let transcript_layer = if show_transcript {
            let padding = iced::Padding::new(step::GAP_M)
                .top(step::GAP_M + if has_above { space::S } else { 0.0 })
                .bottom(step::GAP_M + step::GAP_S)
                .right(step::GAP_M.max(transcript_clearance));
            let catalog = self.ready_selection_catalog();
            let bookmark = self.selection_bookmark();
            let follow_end = selected.is_some() || (!snapshot.has_later && self.paging().is_none());
            let aliases = self.scroll_aliases(selected);
            let restoration_pending =
                if let Some(edge) = self.scroll_memory.edge(self.selected_subagent.as_deref()) {
                    self.presentation_evicted
                        || (edge == scroll::Edge::Latest
                            && self.selected_subagent.is_none()
                            && (snapshot.has_later
                                || snapshot.history_loading
                                || self.paging() == Some(Page::Latest)
                                || self.deferred_page == Some(HistoryNavigation::Latest)))
                        || {
                            let items = selected
                                .map_or(snapshot.items.as_slice(), |agent| agent.items.as_slice());
                            match edge {
                                scroll::Edge::Start => items.first(),
                                scroll::Edge::End | scroll::Edge::Latest => items.last(),
                            }
                            .is_some_and(|item| {
                                self.presentation_cache()
                                    .get(self.cache_key(item))
                                    .is_none_or(|cached| cached.placeholder)
                            })
                        }
                } else {
                    self.scroll_memory.restoration_pending(
                        self.selected_subagent.as_deref(),
                        self.presentation_evicted,
                        |id| {
                            self.active_item(id).is_some()
                                && self
                                    .presentation_cache()
                                    .get(id)
                                    .is_none_or(|cached| cached.placeholder)
                        },
                    )
                };
            let request_context = Some(selection::RequestContext {
                document: self.find_navigation.document_epoch(),
                building: self.selection_document.borrow().building.is_some(),
            });
            match main_transcript {
                Some(built) => {
                    let preparing_owned: HashSet<Cow<'static, str>> =
                        if self.scroll_memory.preserve_arrived(None) {
                            snapshot
                                .items
                                .iter()
                                .filter(|item| {
                                    self.presentation_cache()
                                        .get(self.cache_key(item))
                                        .is_none_or(|cached| cached.placeholder)
                                })
                                .map(|item| Cow::Owned(item.id.clone()))
                                .collect()
                        } else {
                            Default::default()
                        };
                    let preparing_hash = if preparing_owned.is_empty() {
                        0
                    } else {
                        use std::hash::{Hash, Hasher};
                        let mut ids: Vec<&str> = preparing_owned.iter().map(Cow::as_ref).collect();
                        ids.sort_unstable();
                        let mut hasher = crate::fingerprint::hasher();
                        ids.hash(&mut hasher);
                        hasher.finish()
                    };
                    let history_pages = scroll::Pages {
                        earlier: snapshot.has_earlier,
                        later: snapshot.has_later,
                    };
                    // A presented row may span several of the store's parts.
                    // Prefetch around the row containing its pivot.
                    let history_pivot = (!snapshot.items.is_empty()).then(|| scroll::Pivot {
                        index: self.prose_layout.middle.unwrap_or(snapshot.items.len() / 2),
                        items: snapshot.items.len(),
                    });
                    let history_landing = self.landing_item().map(str::to_owned);
                    let history_earlier_failure =
                        self.earlier_page_failed.then_some(snapshot.history);
                    let history_window_layout = Some(self.history_layout());
                    let history_awaiting_navigation = self.awaits_history_viewport();
                    let find_intent_epoch = self.find_navigation.intent_epoch();
                    let scroll_memory_revision = self.scroll_memory.revision();
                    let theme_hash = transcript_theme_hash(
                        &active_theme,
                        dark,
                        self.syntax_theme,
                        surface_scale,
                    );
                    let key = TranscriptSubtreeKey::Main(Box::new(MainTranscriptKey {
                        target,
                        stamp: built.stamp,
                        descriptors: RcIdentity(std::rc::Rc::clone(&built.descriptors)),
                        theme_hash,
                        has_header_above: has_above,
                        transcript_clearance_bits: transcript_clearance.to_bits(),
                        follow_end,
                        aliases: RcIdentity(std::rc::Rc::clone(&aliases)),
                        restoration_pending,
                        preparing_hash,
                        find_intent_epoch,
                        history_pages,
                        history_pivot,
                        history_unloaded: (unloaded.before.to_bits(), unloaded.after.to_bits()),
                        history_landing: history_landing.clone(),
                        history_earlier_failure,
                        history_window_layout,
                        history_awaiting_navigation,
                        scroll_memory_revision,
                        selection_catalog: catalog.as_ref().map(|cat| ArcIdentity(Arc::clone(cat))),
                        selection_document: self.find_navigation.document_epoch(),
                        selection_building: self.selection_document.borrow().building.is_some(),
                        selection_bookmark: RcIdentity(std::rc::Rc::clone(&bookmark)),
                        transitioning,
                    }));
                    let descriptors = built.descriptors;
                    let descriptors_for_layout = std::rc::Rc::clone(&descriptors);
                    let builds = built.builds;
                    let stamp = built.stamp;
                    let shell = std::rc::Rc::new(MainTranscriptShell {
                        target,
                        padding,
                        follow_end,
                        aliases,
                        observed_scroll: self.observed_scroll.clone(),
                        scroll_memory: self.scroll_memory.clone(),
                        restoration_pending,
                        preparing: preparing_owned,
                        find_intent: Some(self.find_navigation.guard()),
                        history: scroll::History {
                            pages: history_pages,
                            pivot: history_pivot,
                            unloaded,
                            landing: history_landing.map(Cow::Owned),
                            earlier_failure: history_earlier_failure,
                            window_layout: history_window_layout,
                            awaiting_navigation: history_awaiting_navigation,
                        },
                        catalog,
                        request_context,
                        bookmark,
                    });
                    let shell_for_layout = std::rc::Rc::clone(&shell);
                    let reset_controls_for_layout = std::rc::Rc::new(reset_controls);
                    // Switching to a subagent and back puts the transcript's own
                    // tree back instead of rebuilding every row of it (#7496).
                    cagents_ui_kit::retained_subtree::view_with_layout(
                        key,
                        move || {
                            #[cfg(test)]
                            TRANSCRIPT_SUBTREE_RETAINED_BUILDS
                                .with(|count| count.set(count.get() + 1));
                            let column = self.observe_page_cards_passive_shared(
                                descriptors.clone(),
                                stamp,
                                Default::default(),
                            );
                            shell.wrap(column)
                        },
                        move || {
                            #[cfg(test)]
                            TRANSCRIPT_SUBTREE_LAYOUT_BUILDS
                                .with(|count| count.set(count.get() + 1));
                            let builds = builds.clone();
                            let reset_controls = reset_controls_for_layout.clone();
                            let column = self.observe_page_cards_retained_shared(
                                descriptors_for_layout.clone(),
                                stamp,
                                Default::default(),
                                move |index, revision| {
                                    self.build_transcript_row_built(
                                        &builds[index],
                                        revision,
                                        markdown_settings,
                                        transitioning,
                                        reset_controls.as_ref().as_ref(),
                                    )
                                },
                            );
                            shell_for_layout.wrap(column)
                        },
                    )
                }
                None => {
                    let column = self.observe_page_cards(transcript.children, Default::default());
                    let transcript = widget::container(
                        widget::container(column)
                            .padding(padding)
                            .width(Length::Fill)
                            .max_width(super::super::layout::READING_COLUMN),
                    )
                    .center_x(Length::Fill);
                    let preparing: HashSet<Cow<'_, str>> = if self
                        .scroll_memory
                        .preserve_arrived(self.selected_subagent.as_deref())
                    {
                        selected
                            .map_or(snapshot.items.as_slice(), |agent| agent.items.as_slice())
                            .iter()
                            .filter(|item| {
                                self.presentation_cache()
                                    .get(self.cache_key(item))
                                    .is_none_or(|cached| cached.placeholder)
                            })
                            .map(|item| Cow::Borrowed(item.id.as_str()))
                            .collect()
                    } else {
                        Default::default()
                    };
                    cagents_ui_kit::retained_subtree::live::<TranscriptSubtreeKey, Message>(
                        crate::ui_memory::gate(crate::context_tree::keep(
                            (target, self.selected_subagent.clone()),
                            selection::transcript_virtualized(
                                scroll::transcript_observed_with_aliases(
                                    transcript,
                                    target,
                                    self.selected_subagent.as_deref().map(Cow::Borrowed),
                                    Vec::new(),
                                    follow_end,
                                    aliases,
                                    self.observed_scroll.clone(),
                                    self.scroll_memory.clone(),
                                    restoration_pending,
                                    preparing,
                                    Some(self.find_navigation.guard()),
                                    scroll::History::default(),
                                ),
                                target,
                                self.selected_subagent.as_deref().map(Cow::Borrowed),
                                catalog,
                                request_context,
                                bookmark,
                            ),
                        )),
                    )
                }
            }
        } else {
            // Overscan cards can remain mounted after model dehydration.
            // Diff to a cheap child so no old retained paragraph survives.
            let make_hidden = || {
                crate::ui_memory::gate(
                    widget::Space::new()
                        .width(Length::Fill)
                        .height(Length::Fill),
                )
            };
            cagents_ui_kit::retained_subtree::view_with_layout(
                TranscriptSubtreeKey::Hidden,
                make_hidden,
                make_hidden,
            )
        };
        drop(transcript_part);
        let transcript_layer = crate::ui_trace::region("transcript", transcript_layer);
        let transcript_layer = crate::interaction::layer(
            transcript_layer,
            self.history_retry_view(transitioning)
                .unwrap_or_else(|| widget::Space::new().into()),
        );
        // The jump to new activity floats over the transcript's foot rather
        // than taking a row of its own, so neither the transcript nor the
        // strip below it moves when it comes and goes. Its slot is always
        // there, empty while it is not, so the transcript's tree never moves.
        let transcript_layer = crate::interaction::layer(
            transcript_layer,
            self.latest_jump(selected.is_some())
                .unwrap_or_else(|| widget::Space::new().into()),
        );
        // Keep the transcript mounted in its original layer slot while the
        // image viewer covers it, preserving its native scroll and selection
        // state, and what arrives meanwhile, such as a message sent while
        // looking at an image. The viewer holds the slot's extent, so the
        // composer below doesn't move as it opens or closes.
        let transcript_layer = crate::interaction::exclusive_layer(
            transcript_layer,
            self.image_viewer
                .as_ref()
                .map(|gallery| gallery.pane_view(target, transcript_clearance)),
        );
        // Keep the retained transcript subtree pinned at fixed sibling slot 1
        // so opening or closing optional chrome above it (Find, Changes, Plan,
        // Title, or Markdown errors) never shifts its tree index and wipes its
        // scroll, selection, or measured row heights. Whose transcript it is,
        // when it is a subagent's, the bar over the composer says.
        let transcript_slot = transcript_layer;
        // A draft starting for its first message says so on the message
        // itself.
        // An explicit resume says so on its own stopped control, whereas a
        // silently parked conversation wakes with a subtle inline status.
        if transitioning
            && self.queued.is_none()
            && (!matches!(transition, ViewTransition::Resuming) || self.silently_parked())
        {
            content.push(transition_status(transition, target.card));
        }
        if let Some(refusal) = self.close_refusal_view() {
            content.push(refusal);
        }
        if self.closed_elsewhere {
            content.push(self.closed_draft_controls(transitioning));
        } else if waiting_for_workspace && (self.view_refused.is_some() || self.capacity_refused())
        {
            content.push(design::caption(WAITING_FOR_WORKSPACE).into());
        } else if self.view_refused.is_some() {
            let enabled = !transitioning
                && self.commands.is_idle()
                && !self.choosing_attachments()
                && (!self.composer.text().trim().is_empty() || !self.attachments.is_empty());
            content.push(
                crate::ui_controls::button::primary("Retry")
                    .on_press_maybe(enabled.then(|| action(Action::RetryRefusedView(target))))
                    .into(),
            );
        } else if self.capacity_refused() {
            let enabled = !transitioning
                && self.commands.is_idle()
                && !self.choosing_attachments()
                && (!self.is_draft()
                    || !self.composer.text().trim().is_empty()
                    || !self.attachments.is_empty());
            // The refusal's notice above says what to do; Retry follows it.
            content.push(
                crate::ui_controls::button::primary("Retry")
                    .on_press_maybe(enabled.then(|| {
                        action(if self.is_draft() {
                            self.submit_action(PromptMode::Send, false)
                        } else {
                            Action::Reconnect(target)
                        })
                    }))
                    .into(),
            );
        } else if !waiting_for_account_home
            && (self.start_blocked.is_some()
                || ((self.disconnected || (self.provider_stopped() && !self.silently_parked()))
                    && self.auth_error().is_none()))
        {
            content.push(self.stopped_controls(
                transitioning,
                matches!(transition, ViewTransition::Resuming),
                fresh_available,
                waiting_for_workspace,
            ));
        }
        if let Some((url, instructions)) = &snapshot.open_url {
            content.push(
                widget::column::with_children(vec![
                    body(instructions.as_str()),
                    widget::button::custom(design::body("Open authorization page"))
                        .class(crate::ui_controls::control_style(false, None))
                        .on_press(action(Action::OpenUrl(url.clone())))
                        .into(),
                ])
                .spacing(step::GAP_XS)
                .into(),
            );
        }
        if !self.closed_elsewhere && !waiting_for_account_home && self.auth_error().is_some() {
            content.push(auth_recovery::view(
                self,
                recovery,
                !transitioning,
                waiting_for_workspace,
            ));
        }
        // A question stays on this surface until the reader resolves it: no
        // answer is synthesized from a default, a timeout, or a closing pane.
        //
        // It is pinned here, between the conversation and the composer, which
        // is where the reader is already looking and where their hands
        // already are. It is deliberately not a modal over the pane: a
        // provider may ask an optional question and carry on working while it
        // waits, and nothing in the model tells that apart from a blocking
        // one, so taking the composer away from a reader who could still be
        // typing would cost more than the question being missable.
        if !snapshot.requests.is_empty() {
            let (plan_request_ceiling, plan_ceiling) = plan_ceilings(pane_height);
            content.push(
                widget::container(crate::interaction::overflow_fade_y(
                    widget::scrollable(
                        widget::column::with_children(
                            snapshot
                                .requests
                                .iter()
                                .map(|request| {
                                    // Requests belong to the parent even while
                                    // its child transcript is being inspected.
                                    let document = Some(
                                        self.session.launch.recipe.working_directory.join(".chat"),
                                    );
                                    request_view(
                                        self.target,
                                        request,
                                        &self.answers,
                                        self.plans.get(&request.id).map(|plan| PlanView {
                                            items: &plan.items,
                                            fences: &plan.fences,
                                            feedback: &plan.feedback,
                                            ceiling: plan_ceiling,
                                            enter_sends,
                                        }),
                                        available,
                                        RequestSurface::Transcript,
                                        prompt_answering
                                            .as_ref()
                                            .map(|review| review.note(&request.id)),
                                    )
                                    .map(move |message| {
                                        capture_document_link(message, target, &document)
                                    })
                                })
                                .collect::<Vec<_>>(),
                        )
                        .spacing(step::GAP_M)
                        .padding(design::with_vertical_rail(iced::Padding::ZERO)),
                    )
                    .direction(iced::widget::scrollable::Direction::Vertical(
                        design::scrollbar(),
                    ))
                    .height(Length::Shrink),
                    design::base,
                ))
                .max_height(
                    if snapshot
                        .requests
                        .iter()
                        .any(|request| request.kind == chat::RequestKind::Plan)
                    {
                        plan_request_ceiling
                    } else {
                        REQUEST_CEILING
                    },
                )
                .into(),
            );
        }
        // The agent's requests of the application wait in the same place as
        // its provider's: between the conversation and the composer, and
        // past the same height they scroll.
        if !app_requests.is_empty() {
            content.push(
                widget::container(crate::interaction::overflow_fade_y(
                    widget::scrollable(
                        widget::column::with_children(app_requests)
                            .spacing(step::GAP_M)
                            .padding(design::with_vertical_rail(iced::Padding::ZERO)),
                    )
                    .direction(iced::widget::scrollable::Direction::Vertical(
                        design::scrollbar(),
                    ))
                    .height(Length::Shrink),
                    design::base,
                ))
                .max_height(REQUEST_CEILING)
                .into(),
            );
        }
        // The draft is copied out only where its text is shown or searched:
        // `text()` allocates the whole draft, and this runs on every frame.
        if let Some(provided) = &snapshot.composer
            && !provided.trim().is_empty()
            && !self.composer.text().contains(provided.as_str())
        {
            content.push(
                widget::button::custom(design::body("Append provider's suggested draft"))
                    .class(crate::ui_controls::control_style(false, None))
                    .on_press_maybe(
                        (!transitioning).then_some(action(Action::AppendProviderDraft(target))),
                    )
                    .into(),
            );
        }
        // What Tab chooses while the completion list is open, and whether
        // Enter does too. A list whose rows cannot be chosen, while the chat
        // is changing hands, leaves the keys to the editor.
        let mut open = None;
        let mut suggestions = None;
        let mut file_failure = None;
        let completion_panel: Option<Element<'_, Message>> = if let Some((token, rows)) =
            self.completion()
        {
            let source = (!transitioning).then(|| {
                Arc::new(completion::Source {
                    revision: self.revision,
                    token,
                })
            });
            let highlighted = self.completion.highlighted.min(rows.len() - 1);
            let row = &rows[highlighted];
            let choice = |source: &Arc<completion::Source>, row: &completion::Candidate<'_>| {
                completion::Choice {
                    source: Arc::clone(source),
                    insertion: row.insertion.to_string(),
                }
            };
            open = source.as_ref().map(|source| OpenList {
                choice: choice(source, row),
                enter_chooses: self.completion.enter_chooses(
                    &source.token,
                    row,
                    &self.snapshot.skills,
                ),
            });
            let (_, viewport, _) = completion_extent(rows.len());
            // While its keys move the highlight, the composer keeps focus and
            // names the highlighted row to a screen reader.
            let ids = completion_row_ids(target.card, &rows);
            suggestions = source.is_some().then(|| ids[highlighted].clone());
            let rows = rows
                .into_iter()
                .zip(ids)
                .enumerate()
                .map(|(index, (row, id))| {
                    let message = source
                        .as_ref()
                        .map(|source| action(Action::Complete(target, choice(source, &row), None)));
                    completion_row(row, id, index == highlighted, message)
                })
                .collect::<Vec<_>>();
            Some(crate::interaction::overflow_fade_y(
                crate::interaction::track_scroll_y(
                    widget::scrollable(crate::ui_controls::listbox::listbox(
                        widget::column::with_children(rows).padding(design::with_vertical_rail(
                            iced::Padding::new(COMPLETION_INSET),
                        )),
                        completion_listbox_id(target.card),
                        "Suggestions",
                    ))
                    .id(card_control_id(target.card, COMPLETION_LIST))
                    .direction(iced::widget::scrollable::Direction::Vertical(
                        design::scrollbar(),
                    ))
                    .height(Length::Fixed(viewport)),
                    self.completion.offset_cell(),
                ),
                design::raised,
            ))
        } else {
            file_failure = self
                .file_suggestion_failure()
                .filter(|_| self.file_completion_word().is_some());
            file_failure.clone().map(|reason| {
                widget::container(
                    design::caption(reason).class(cosmic::theme::Text::Custom(design::muted_text)),
                )
                .padding([space::S, step::GAP_M])
                .into()
            })
        };
        if let Some(panel) = completion_panel {
            content.push(
                widget::container(panel)
                    .class(design::surface(
                        Some(design::raised),
                        [design::RADIUS_M; 4],
                        true,
                    ))
                    .into(),
            );
        }
        // A skill the provider will not load reaches the agent as words; the
        // draft says so rather than let the name pass for one that runs.
        let reach = snapshot.capabilities.skill_reach;
        let unloaded = if reach == chat::SkillReach::Anywhere || snapshot.skills.is_empty() {
            Vec::new()
        } else {
            completion::unloaded(&self.composer.text(), &snapshot.skills, reach)
        };
        if let Some(hint) = unloaded_hint(&unloaded, reach) {
            content.push(
                design::caption(hint)
                    .class(cosmic::theme::Text::Custom(design::muted_text))
                    .into(),
            );
        }
        let attachment_tray = self.attachment_tray(target, transitioning);
        if let Some(caption) = self.attachment_loading_caption() {
            content.push(
                design::caption(caption)
                    .class(cosmic::theme::Text::Custom(design::muted_text))
                    .into(),
            );
        }
        // Keep the named composer and retained transcript in fixed sibling
        // slots as above-transcript chrome, provider controls, requests, and
        // attachments arrive. The pinned Iced child reconciler finds named
        // siblings but does not move their trees to new indices.
        // Only the transcript layer spans the pane; everything around it
        // keeps the reading column.
        let transcript_last = content.is_empty();
        let above_slot: Element<'_, Message> =
            widget::column::with_children(above.into_iter().enumerate().map(|(index, child)| {
                let mut padding = iced::Padding::from([0.0, step::GAP_M]).top(if index == 0 {
                    step::GAP_M
                } else {
                    space::S
                });
                // The first block sits beside the pane toggle.
                if index == 0 {
                    padding = padding.right(step::GAP_M.max(transcript_clearance));
                }
                widget::container(child)
                    .padding(padding)
                    .width(Length::Fill)
                    .max_width(super::super::layout::READING_COLUMN)
                    .into()
            }))
            .align_x(Alignment::Center)
            .width(Length::Fill)
            .into();
        let below_slot: Element<'_, Message> =
            widget::column::with_children(content.into_iter().enumerate().map(|(index, child)| {
                widget::container(child)
                    .padding(iced::Padding::from([0.0, step::GAP_M]).top(if index == 0 {
                        // Against the transcript's edge: its own
                        // padding keeps the rows clear of this.
                        0.0
                    } else {
                        space::S
                    }))
                    .width(Length::Fill)
                    .max_width(super::super::layout::READING_COLUMN)
                    .into()
            }))
            .align_x(Alignment::Center)
            .width(Length::Fill)
            .into();
        let mut content = vec![
            widget::column![above_slot, transcript_slot, below_slot]
                .align_x(Alignment::Center)
                .height(Length::Fill)
                .into(),
        ];
        let has_draft = self.composer_has_draft();
        let modes = self.submit_modes();
        // The placeholder names what the field is for. Spelling out both
        // chords on it meant the one piece of text in an empty composer was
        // keyboard documentation, repeated on every pane, and it went stale
        // the moment the preference changed. The steering and queueing modes
        // still say so, because there the mode is not what a reader expects
        // Enter to do.
        let submission_waits = self.workspace_holds_submission(waiting_for_workspace);
        let unsendable = submission_waits
            .then_some(blocked_recovery::Unsendable {
                placeholder: WAITING_FOR_WORKSPACE,
            })
            .or_else(|| {
                waiting_for_account_home.then_some(blocked_recovery::Unsendable {
                    placeholder: "Relink to send",
                })
            })
            .or_else(|| {
                self.start_blocked
                    .map(|reopen| reopen.unsendable(fresh_available))
            });
        let placeholder = composer_hint(
            transitioning,
            unsendable,
            selected.is_some(),
            modes.first().copied(),
            self.turn_running(),
        );
        // Key bindings must remain available while the editor changes its own
        // contents. The action handler checks the current draft before sending;
        // tying the binding to a view-time draft snapshot can leave Enter
        // inserting a newline until another pointer event redraws the pane.
        // A composer that can't send now keeps the binding too: Enter then
        // says why at the composer, rather than break the line of a draft
        // that is waiting, or do nothing.
        let key_submit = (modes.first().copied(), modes.get(1).copied());
        // The composer grows with the draft rather than holding a fixed pane:
        // a one-line message should not reserve six lines of the transcript,
        // and a long one should not be read three lines at a time through a
        // scrollbar. `Shrink` measures the editor's wrapped extent, so a
        // single long line that wraps counts as the rows it actually draws,
        // which counting newlines could not see. The ceiling keeps a very
        // long paste from squeezing the transcript out, past which the editor
        // scrolls as before.
        let composer_ceiling = 12.0 * COMPOSER_LINE_HEIGHT + 2.0 * COMPOSER_INSET_Y;
        let suggestion = if available && !transitioning {
            self.prompt_suggestion()
        } else {
            None
        };
        let key_suggestion = suggestion.cloned();
        let placeholder = suggestion.map_or(placeholder, |suggestion| suggestion.text.as_str());
        let suggestion_hint: Element<'_, Message> = if suggestion.is_some() {
            widget::container(crate::interaction::key_hints([(
                &["Tab"][..],
                "use suggestion",
            )]))
            .padding(iced::Padding::from([0.0, COMPOSER_PADDING]).bottom(space::XS))
            .into()
        } else {
            iced::widget::Space::new().height(0).into()
        };
        // The editor grows with the draft up to the ceiling, then scrolls.
        // The vertical rail stays reserved so the text keeps its measure.
        // A scrolled draft runs on through the editor's vertical inset to
        // the composer's border, fading into the composer there rather than
        // being sliced at the inset (#2824).
        let composer_fill = if self.drop_hover {
            design::accent_wash
        } else {
            design::raised
        };
        let read_only = self.composer_read_only(transitioning);
        let editor = crate::ui_controls::field::editor("Message", &self.composer)
            .id(card_control_id(target.card, "chat-composer"))
            .placeholder(placeholder)
            .size(design::TEXT_PROSE)
            .height(Length::Shrink)
            .max_height(composer_ceiling)
            .padding(composer_editor_padding())
            .fade_into_surface(COMPOSER_TEXT_REACH, COMPOSER_TEXT_REACH, composer_fill)
            .class(cosmic::theme::iced::TextEditor::Custom(Box::new(
                composer_editor_style,
            )))
            .inline_chips(self.inline_chips(target, transitioning));
        // A composer that takes no typing doesn't move the highlight either.
        let editor = match suggestions.filter(|_| !read_only) {
            Some(active) => editor.suggestions(completion_listbox_id(target.card), Some(active)),
            None => editor,
        };
        let editor: Element<'_, Message> = if read_only && self.composer.is_empty() {
            // An empty box that takes no typing has nothing to select or
            // copy, so it takes no focus either: a caret there would invite
            // typing that goes nowhere (#3478).
            editor.read_only().into()
        } else if read_only {
            // While the conversation changes hands the draft stays in place
            // and can still be scrolled, selected and copied, but not edited.
            // It is the same editor rather than a text copy of the draft,
            // which would shape all of a long draft at once on the UI thread
            // (#2973).
            // Escape takes back a message waiting for its conversation to
            // move to another account, as the Cancel beside that wait does.
            let cancels_send = matches!(
                transition,
                ViewTransition::CheckingAccountUsage
                    | ViewTransition::PreparingAutomaticDraft
                    | ViewTransition::MovingAccount {
                        send: Some(PendingSend::Waiting),
                        ..
                    }
            );
            editor
                .read_only()
                .on_action(move |event| action(Action::ReadComposer(target, event)))
                .key_binding(move |press| {
                    if cancels_send
                        && matches!(completion_key(&press), Some(CompletionKey::Dismiss))
                    {
                        return Some(text_editor::Binding::Custom(action(
                            Action::CancelAutomaticSend(target.card),
                        )));
                    }
                    // Enter says at the composer why the draft can't go yet,
                    // as it does in a box that takes typing.
                    if let Some(mode) =
                        submit_chord(&press, key_submit.0, key_submit.1, enter_sends)
                    {
                        return Some(text_editor::Binding::Custom(action(Action::Submit(
                            target, mode,
                        ))));
                    }
                    text_editor::Binding::from_key_press(press)
                })
                .into()
        } else {
            // Up first asks the native editor to resolve its rendered rows.
            // While browsing, both arrows walk whole history entries so a
            // multiline recalled prompt cannot trap the original draft.
            let (recall_older, recall_newer) = self.history_navigation();
            // What is still waiting comes back before what was already sent,
            // but a walk through sent messages that has begun keeps the keys.
            // A press while one is already on its way back is still about
            // the queue, and is not left to fall through to that walk.
            let take_back =
                !recall_newer && (self.newest_take_back().is_some() || !self.recalling.is_empty());
            let take_back_all = self.take_back_all_answers();
            let viewing = self.image_viewer.is_some();
            let side_question = self.side_question.is_some();
            let subagent_shown = self.selected_subagent.is_some();
            // Finishing counts too: an Escape pressed again while the last
            // words arrive must not fall through and interrupt the turn.
            let dictating = self
                .dictation
                .as_ref()
                .is_some_and(dictation::Pane::is_session);
            editor
                .on_action(move |event| action(Action::Composer(target, event)))
                .on_cursor(move |cursor| action(Action::ComposerCursor(target, cursor)))
                .key_binding(move |press| {
                    // The transcript is under the viewer, so Ctrl+End stays
                    // in the draft rather than scroll what can't be seen.
                    if !viewing
                        && press.modifiers.command()
                        && matches!(press.key, keyboard::Key::Named(keyboard::key::Named::End))
                    {
                        return Some(text_editor::Binding::Custom(action(Action::Latest(target))));
                    }
                    // The message has its own undo history, which takes these
                    // chords ahead of the workspace's while it has a step that
                    // way. Without one the chord falls through, so Ctrl+Shift+Z
                    // still reopens a closed pane from a message with nothing
                    // to redo.
                    if let Some(command) =
                        crate::repository_widget::text_editor::history_command(&press)
                    {
                        let redo =
                            command == crate::repository_widget::text_editor::HistoryCommand::Redo;
                        return self
                            .composer_history(target, redo)
                            .map(text_editor::Binding::Custom);
                    }
                    if !press.modifiers.shift()
                        && !press.modifiers.control()
                        && !press.modifiers.alt()
                        && !press.modifiers.logo()
                        && matches!(
                            press.key,
                            keyboard::Key::Named(
                                keyboard::key::Named::PageUp | keyboard::key::Named::PageDown
                            )
                        )
                    {
                        return None;
                    }
                    if (self.composer_actions || self.branch_picker)
                        && matches!(completion_key(&press), Some(CompletionKey::Dismiss))
                    {
                        return Some(text_editor::Binding::Custom(action(
                            Action::ComposerActions(target, false),
                        )));
                    }
                    // An open completion list has the keys a reader uses to
                    // pick from it ahead of sending and history.
                    if let Some(open) = &open
                        && let Some(choice) = completion_action(
                            target,
                            &press,
                            open,
                            submit_chord(&press, key_submit.0, key_submit.1, enter_sends)
                                .map(|mode| self.submit_action(mode, false)),
                        )
                    {
                        return Some(text_editor::Binding::Custom(action(choice)));
                    }
                    if file_failure.is_some()
                        && !transitioning
                        && matches!(completion_key(&press), Some(CompletionKey::Dismiss))
                    {
                        return Some(text_editor::Binding::Custom(action(
                            Action::CompletionDismiss(target),
                        )));
                    }
                    if let Some(suggestion) = &key_suggestion
                        && matches!(completion_key(&press), Some(CompletionKey::Choose))
                    {
                        return Some(text_editor::Binding::Custom(action(
                            Action::AcceptSuggestion(target, suggestion.clone()),
                        )));
                    }
                    let picking = self.model_picker.is_some()
                        || self.account_picker
                        || self.permission_picker;
                    // While dictating, Escape stops listening and keeps what
                    // was said, ahead of closing an image or interrupting
                    // the turn; once it has stopped, Escape does nothing
                    // until the last words are in. Sending waits for them.
                    if dictating
                        && !picking
                        && matches!(completion_key(&press), Some(CompletionKey::Dismiss))
                    {
                        return Some(text_editor::Binding::Custom(action(Action::DictationStop(
                            target,
                        ))));
                    }
                    // Escape closes the topmost layer first: an open image
                    // above the draft goes before a running turn, which the
                    // next Escape interrupts.
                    if viewing
                        && !picking
                        && matches!(completion_key(&press), Some(CompletionKey::Dismiss))
                    {
                        return Some(text_editor::Binding::Custom(action(Action::CloseImage(
                            images::ViewerHost::Pane(target),
                        ))));
                    }
                    // A side question's card is above the draft too, and
                    // goes before the turn it was asked beside.
                    if side_question
                        && !picking
                        && matches!(completion_key(&press), Some(CompletionKey::Dismiss))
                    {
                        return Some(text_editor::Binding::Custom(action(
                            Action::DismissSideQuestion(target),
                        )));
                    }
                    // A subagent's transcript is shown in the conversation's
                    // place, and goes back to it before the turn is
                    // interrupted, as its bar's way back does.
                    if subagent_shown
                        && !picking
                        && matches!(completion_key(&press), Some(CompletionKey::Dismiss))
                    {
                        return Some(text_editor::Binding::Custom(action(
                            Action::SelectSubagent(target, None),
                        )));
                    }
                    if snapshot.busy
                        && available
                        && !picking
                        && matches!(completion_key(&press), Some(CompletionKey::Dismiss))
                    {
                        return Some(text_editor::Binding::Custom(action(Action::Interrupt(
                            target,
                        ))));
                    }
                    if let Some(mode) =
                        submit_chord(&press, key_submit.0, key_submit.1, enter_sends)
                    {
                        let submit =
                            text_editor::Binding::Custom(action(self.submit_action(mode, false)));
                        // Once the question about the image is sent, the
                        // keyboard goes back to the image, so the next Escape
                        // closes it rather than interrupt the reply. Typing
                        // still reaches the composer.
                        return Some(if viewing {
                            text_editor::Binding::Sequence(vec![
                                submit,
                                text_editor::Binding::Custom(action(Action::FocusImage(target))),
                            ])
                        } else {
                            submit
                        });
                    }
                    // Ctrl+Up takes them all back, whatever the draft holds.
                    if take_back_all && queue_all_key(&press) {
                        return Some(text_editor::Binding::Custom(action(
                            Action::TakeBackAllQueued(target),
                        )));
                    }
                    if take_back && queue_key(&press, self.composer.is_empty()) {
                        return Some(text_editor::Binding::Custom(action(
                            Action::TakeBackQueued(target, None),
                        )));
                    }
                    if let Some(older) = history_key(&press, recall_older, recall_newer) {
                        return Some(text_editor::Binding::Custom(action(if older {
                            Action::ComposerUp(target)
                        } else {
                            Action::HistoryNewer(target)
                        })));
                    }
                    let binding =
                        word_delete(&press).or_else(|| text_editor::Binding::from_key_press(press));
                    match binding {
                        Some(text_editor::Binding::Paste) => {
                            Some(text_editor::Binding::Custom(action(Action::Paste(target))))
                        }
                        // What is copied is noted first, with the images its
                        // references name, so a paste into another draft
                        // brings them along.
                        Some(copy @ (text_editor::Binding::Copy | text_editor::Binding::Cut)) => {
                            Some(text_editor::Binding::Sequence(vec![
                                text_editor::Binding::Custom(action(Action::ComposerCopied(
                                    target,
                                ))),
                                copy,
                            ]))
                        }
                        binding => binding,
                    }
                })
                .into()
        };
        // Commands are reached by typing `/`, which is how every agent surface
        // a user arrives from works and what the composer already answers to.
        // A dropdown listing them duplicated that path in a control that was
        // permanently present for something used occasionally.
        // Stop is there whenever the conversation works, turn or not: it is
        // the way out of a turn that is slow to begin.
        let trailing_controls: Vec<Element<'_, Message>> = composer_trailing(
            modes,
            snapshot.busy,
            has_draft,
            crate::dictation::available(),
        )
        .into_iter()
        .filter_map(|control| {
            Some(match control {
                Trailing::Submit { mode, alternate } => {
                    let shown = match mode {
                        PromptMode::Steer if !self.turn_running() => PromptMode::Send,
                        mode => mode,
                    };
                    // Pressed where nothing can be sent, it says why at the
                    // composer, as Enter does; it is not then drawn as the
                    // way on, which the pane's recovery is.
                    let sends = send_refusal.is_none();
                    let (name, tooltip) =
                        submit_control(shown, alternate, enter_sends, send_refusal.clone());
                    let control = crate::ui_controls::icon_button(name, tooltip)
                        .id(card_control_id(target.card, "chat-submit-0"))
                        .on_press(action(if read_only {
                            // Only ever refused, which a plain submit says.
                            Action::Submit(target, mode)
                        } else {
                            self.submit_action(mode, true)
                        }));
                    if sends {
                        control
                            .soft()
                            .tone(crate::design::Tone::Themed(design::accent_color))
                            .into()
                    } else {
                        control.into()
                    }
                }
                Trailing::Stop => self.stop_control(available),
                Trailing::Dictate => self.dictation_control(shortcuts, !read_only)?,
            })
        })
        .collect();
        // One row: `+`, the draft, then what sends or stops it and the
        // microphone. The controls hold the row's foot, so a draft that grows
        // keeps them beside its last line, and the inset centers them on a
        // single line of text.
        let control = |control: Element<'a, Message>| -> Element<'a, Message> {
            widget::container(control)
                .padding(iced::Padding::ZERO.bottom(COMPOSER_CONTROL_INSET))
                .into()
        };
        let (plus, menu) = match self.composer_actions(transitioning, waiting_for_workspace) {
            Some((plus, menu)) => (Some(plus), menu),
            None => (None, None),
        };
        let mut row: Vec<Element<'_, Message>> = Vec::new();
        row.extend(plus.map(control));
        row.push(editor);
        row.extend(trailing_controls.into_iter().map(control));
        // The editor and its controls are one object: a single raised
        // surface, so the composer reads as one place to type rather than a
        // field with a toolbar bolted under it. The `+` menu opens above it,
        // over the timeline, leaving the composer where it is.
        // While a subagent's transcript is shown, the composer's surface
        // opens with the bar that says whose it is and leads back, set off
        // from the rest by the queue's rule. Its slot is always there, empty
        // while the conversation's own transcript is shown, so going to a
        // subagent and back never moves the draft's tree.
        let subagent_bar: Element<'_, Message> = match self.subagent_bar(available) {
            Some(bar) => widget::column![
                widget::container(bar)
                    .padding([step::GAP_XS, step::GAP_S])
                    .width(Length::Fill),
                queue_hairline(),
            ]
            .width(Length::Fill)
            .into(),
            None => iced::widget::Space::new().height(0).into(),
        };
        content.push(crate::interaction::composer_popover(
            widget::container(
                widget::column::with_children(vec![
                    subagent_bar,
                    widget::column::with_children(
                        self.queue_view(transitioning)
                            .into_iter()
                            .chain(self.restored_waiting_notice())
                            .chain(self.dictation_view())
                            .chain(self.side_question_view())
                            .chain(
                                submission_waits
                                    .then(|| design::caption(WAITING_FOR_WORKSPACE).into()),
                            )
                            .chain(self.composer_note_view(provider_note, can_copy_draft))
                            // Above the draft, so the row with Stop keeps
                            // its place for the second press.
                            .chain(self.stop_confirmation())
                            .chain(attachment_tray),
                    )
                    .spacing(step::GAP_XS)
                    .into(),
                    widget::row::with_children(row)
                        .spacing(step::GAP_XS)
                        .align_y(Alignment::End)
                        .padding([0.0, COMPOSER_TOOLBAR_PADDING])
                        .into(),
                    suggestion_hint,
                ])
                .width(Length::Fill),
            )
            .id(card_control_id(target.card, "chat-composer-surface"))
            .class(design::surface(
                Some(composer_fill),
                [design::RADIUS_M; 4],
                true,
            ))
            .width(Length::Fill),
            menu,
            action(Action::ComposerActions(target, false)),
        ));
        let usage = &snapshot.usage;
        // Model and permissions share the trailing group with usage at every
        // footer width. Branch and cost are off by default and every item can
        // be toggled in Settings or from the bar's context menu.
        let fit = FooterFit::for_width(content_width);
        let mut status: Vec<Element<'_, Message>> = Vec::new();
        // Where a pane shown in another project's channel works, at every
        // width: it says which files the conversation edits.
        if let Some(works_in) = &place.works_in {
            status.push(crate::interaction::tooltip_above(
                footer_cell(
                    widget::row::with_children(vec![
                        crate::ui_controls::passive_icon(Icon::Folder.handle(), 12),
                        crate::ui_controls::FadeText::caption(works_in.clone())
                            .limit(FOOTER_LABEL)
                            .into(),
                    ])
                    .spacing(step::GAP_XS)
                    .align_y(Alignment::Center),
                ),
                format!(
                    "{works_in}\nShown in this channel; its files and branch stay where it works"
                ),
            ));
        } else if status_bar.branch
            && fit != FooterFit::Tight
            && let Some(branch) = &place.branch
        {
            let label =
                crate::ui_controls::FadeText::caption(branch.clone()).limit(fit.label_limit());
            let label = if fit == FooterFit::Narrow {
                label.least(ACCOUNT_NAME_LEAST)
            } else {
                label
            };
            let cell = footer_cell(
                widget::row::with_children(vec![
                    crate::ui_controls::passive_icon(crate::sidebar::worktree_icon(), 12),
                    label.into(),
                ])
                .spacing(step::GAP_XS)
                .align_y(Alignment::Center),
            );
            status.push(if fit == FooterFit::Wide {
                bounded(cell, branch, "Branch", fit.label_limit())
            } else {
                crate::interaction::tooltip_above(cell, format!("Branch: {branch}"))
            });
        }
        let mut engine = Vec::new();
        if !self.closed_elsewhere {
            let (context, controls) =
                self.session_controls(transitioning, accounts, offers, shortcuts, fit, status_bar);
            status.extend(context);
            engine = controls;
        }
        let approval_pending = snapshot
            .requests
            .iter()
            .any(|request| request.kind == chat::RequestKind::Approval);
        let notice = permissions::notice(snapshot).map(|notice| {
            // A narrow footer shows the mark alone, so the tooltip says what
            // it is waiting on.
            let tip = if fit == FooterFit::Wide {
                crate::interaction::TipBody::from("Resolve blocked permissions")
            } else {
                crate::interaction::RichTip::new("Resolve blocked permissions")
                    .note(notice.clone())
                    .into()
            };
            let control = widget::button::custom(
                widget::row::with_children(
                    // A pending approval is the permission wait every other
                    // surface marks; a blocked tool stays a caution.
                    std::iter::once(if approval_pending {
                        crate::sidebar::attention_mark(
                            crate::sidebar::AttentionState::Approval,
                            design::COMPACT_ICON_SIZE,
                        )
                    } else {
                        crate::ui_controls::passive_icon(Icon::Warning, design::COMPACT_ICON_SIZE)
                    })
                    .chain((fit == FooterFit::Wide).then(|| {
                        design::caption(notice)
                            .class(cosmic::theme::Text::Custom(design::warning_text))
                            .wrapping(iced::widget::text::Wrapping::None)
                            .into()
                    })),
                )
                .spacing(step::GAP_XS)
                .align_y(Alignment::Center),
            )
            .name("Resolve blocked permissions")
            .id(card_control_id(
                target.card,
                super::super::PERMISSION_RESOLVE_CONTROL,
            ))
            .class(crate::ui_controls::control_style(
                self.permission_picker,
                None,
            ))
            .padding(CONTROL_PADDING)
            .on_press(action(Action::ResolvePermissions(target)));
            crate::interaction::tooltip_above(control, tip)
        });
        // Money a reader is spending: two decimals, because four decimals of
        // a dollar is a number nobody reads. Hidden by default; opt-in via
        // composer status bar customization.
        let cost = status_bar
            .cost
            .then(|| {
                usage
                    .cost_microusd
                    .map(|cost| {
                        let cost = dollars(cost);
                        (cost.clone(), cost)
                    })
                    .or_else(|| usage.cost_estimate.map(cost_estimate_label))
            })
            .flatten();
        // Keep budget and cost together when the footer wraps.
        let mut spend: Vec<Element<'_, Message>> = Vec::new();
        let mut cost_shown = false;
        if status_bar.context {
            if let Some(meter) = ContextMeter::of(usage, context_display) {
                // A context budget is a quantity a reader acts on - compact now,
                // or lose the thread - so it is drawn as a ring with its figure
                // beside it. The linear capsule this replaces spent the width of a
                // whole caption saying what the percentage already said.
                //
                // The raw counts are checked once, if ever, so they are held
                // here rather than spending a permanent run of status-line
                // width: the ring and its percentage are what a reader acts on.
                // The tightest pane says the cost here too, rather than drop it,
                // when cost is enabled.
                let mut detail = meter.detail;
                if fit == FooterFit::Tight
                    && let Some((label, _)) = &cost
                {
                    detail.push_str(" · ");
                    detail.push_str(label);
                    cost_shown = true;
                }
                // The ring is a glyph; a screen reader hears what its tooltip
                // says, which in the tightest pane is also the only figure.
                let ring = crate::ui_controls::labelled(
                    crate::ui_controls::budget_radial(meter.fraction),
                    detail.clone(),
                );
                spend.push(crate::interaction::tooltip_above(
                    widget::row::with_children(std::iter::once(ring).chain(
                        (fit != FooterFit::Tight).then(|| {
                            design::caption(meter.figure)
                                .wrapping(iced::widget::text::Wrapping::None)
                                .into()
                        }),
                    ))
                    .spacing(step::GAP_XS)
                    .align_y(Alignment::Center),
                    detail,
                ));
            } else if usage.input_tokens + usage.output_tokens > 0 {
                // Without a context window there is no proportion to draw, so the
                // figures the provider does report stay legible as text.
                spend.push(
                    design::caption(format!(
                        "{} in · {} out",
                        usage.input_tokens, usage.output_tokens
                    ))
                    .wrapping(iced::widget::text::Wrapping::None)
                    .into(),
                );
            }
        }
        if !cost_shown && let Some((label, tooltip)) = cost {
            let caption =
                design::caption(label.clone()).wrapping(iced::widget::text::Wrapping::None);
            spend.push(if label == tooltip {
                caption.into()
            } else {
                crate::interaction::tooltip_above(caption, tooltip)
            });
        }
        // A footer with nothing spent yet, as a fresh draft's is, ends on its
        // last picker rather than on an empty cell's inset.
        if !spend.is_empty() {
            engine.push(footer_cell(
                widget::row::with_children(spend)
                    .spacing(step::GAP_S)
                    .align_y(Alignment::Center),
            ));
        }
        // What the reader acts on: a blocked permission and the schedule.
        let mut actions: Vec<Element<'_, Message>> = notice.into_iter().collect();
        actions.extend(self.schedule_controls(fit, status_bar.schedule));
        // Every item carries `CONTROL_PADDING` on each side, so the items
        // themselves sit only `GAP_XS` apart, as the composer's controls do.
        let trailing: Element<'_, Message> = widget::row::with_children(engine)
            .spacing(step::GAP_XS)
            .align_y(Alignment::Center)
            .into();
        let footer_row: Element<'_, Message> = if fit == FooterFit::Wide {
            // The leading group wraps when the place is long; the trailing
            // one holds the footer's far edge. The flex row stays shrink-wide
            // inside a filling container: a filling flex row hands its width
            // to every item as a minimum, setting each on a line of its own.
            let mut leading = status;
            leading.extend(actions);
            widget::row::with_children(vec![
                widget::container(
                    widget::flex_row(leading)
                        .spacing(step::GAP_XS as u16)
                        .align_items(Alignment::Center),
                )
                .width(Length::Fill)
                .into(),
                trailing,
            ])
            .spacing(step::GAP_S)
            .align_y(Alignment::Center)
            .width(Length::Fill)
            .into()
        } else {
            // The trailing controls keep their width while the account
            // group gives up the remaining space, its name first, before what
            // the reader acts on: a blocked permission and the schedule.
            // The filling container holds the trailing group at the far
            // edge, as in a wide pane, while the shrinkable inside it keeps
            // the leading group at its natural width.
            let status = widget::row::with_children(status)
                .spacing(step::GAP_XS)
                .align_y(Alignment::Center);
            let leading: Element<'_, Message> = if actions.is_empty() {
                status.into()
            } else {
                crate::ui_controls::trailing(
                    status,
                    widget::row::with_children(actions)
                        .spacing(step::GAP_XS)
                        .align_y(Alignment::Center),
                    step::GAP_XS,
                )
            };
            widget::row::with_children(vec![
                widget::container(crate::ui_controls::shrinkable(leading))
                    .width(Length::Fill)
                    .into(),
                trailing,
            ])
            .spacing(step::GAP_S)
            .align_y(Alignment::Center)
            .width(Length::Fill)
            .into()
        };
        let footer = crate::ui_controls::scrolling_popover(
            footer_row,
            self.permission_picker.then(|| {
                self.permissions_view(available, content_width - 32.0, prompt_answering.clone())
            }),
            widget::popover::Position::Top,
            // The footer only places the picker above itself: a press on it,
            // such as on its spend or status, is outside the picker, but for
            // one on the chip or the blocked notice, which toggle it.
            self.picker_close(
                super::super::PERMISSION_PICKER_CONTROL,
                Action::PermissionPicker(target, false),
            )
            .placed_by_anchor(
                [
                    super::super::PERMISSION_PICKER_CONTROL,
                    super::super::PERMISSION_RESOLVE_CONTROL,
                ]
                .map(|control| card_control_id(target.card, control)),
            ),
        );
        let pane = widget::container(super::super::layout::pane(
            // The first block holds the transcript, which runs on down to
            // the next block when it ends that one: see `transcript` above.
            widget::column::with_children(content.into_iter().enumerate().map(|(index, child)| {
                if index == 0 {
                    child
                } else {
                    widget::container(child)
                        .padding(iced::Padding::from([0.0, step::GAP_M]).top(
                            if index == 1 && transcript_last {
                                0.0
                            } else {
                                step::GAP_S
                            },
                        ))
                        .width(Length::Fill)
                        .max_width(super::super::layout::READING_COLUMN)
                        .into()
                }
            }))
            .align_x(Alignment::Center)
            .height(Length::Fill)
            .width(Length::Fill)
            .into(),
            // Drawn a control's inset further out than the composer's glyphs,
            // which every footer item then restores: see `footer_cell`.
            // Right-clicking anywhere on the status bar opens its customization
            // menu without taking horizontal space from the row.
            crate::interaction::context_menu_lazy(
                widget::container(footer)
                    .id(card_control_id(target.card, "chat-footer"))
                    .padding(
                        iced::Padding::from([0.0, step::GAP_M + FOOTER_INSET]).bottom(step::GAP_M),
                    ),
                move || composer_status_bar_menu(status_bar),
            ),
        ))
        .width(Length::Fill)
        .height(Length::Fill);
        let pane = widget::container(pane)
            .center_x(Length::Fill)
            .height(Length::Fill);
        // The whole pane takes a drop, not just the composer: the transcript
        // is most of what a reader aims at, and a drop lands in the draft
        // wherever it was aimed.
        let document = self.document_link_origin();
        crate::file_drop::target_with_hover(
            pane,
            ("chat", target.card),
            accepting_drops && !transitioning,
            move |payload| action(Action::Dropped(target, payload)),
            move |hovering| action(Action::DropHover(target, hovering)),
        )
        .map(move |message| capture_document_link(message, target, &document))
    }

    /// The page of history this conversation is waiting on, if any.
    pub(super) fn paging(&self) -> Option<Page> {
        if self.disconnected {
            return None;
        }
        self.commands
            .iter()
            .find_map(|pending| pending.page)
            .or(self.page_request.map(|(page, _)| page))
            .or(self.snapshot.history_loading.then_some(Page::Earlier))
    }

    pub(super) fn history_retry_view(&self, transitioning: bool) -> Option<Element<'_, Message>> {
        self.failed_history_seek()?;
        let severity = crate::app::NoticeSeverity::Error;
        let retry = widget::button::text("Retry")
            .id(card_control_id(self.target.card, "retry-earlier-history"))
            .name("Retry loading earlier history")
            .class(crate::app::notice_surface_button(severity))
            .on_press_maybe(
                (!transitioning && self.can_retry_history_seek())
                    .then(|| action(Action::RetryEarlierHistory(self.target))),
            );
        Some(
            widget::container(
                widget::container(crate::app::notice_surface(
                    severity,
                    crate::app::notice_body("Could not load earlier history"),
                    Some(retry.into()),
                    false,
                ))
                .max_width(super::super::layout::READING_COLUMN),
            )
            .padding(step::GAP_M)
            .center(Length::Fill)
            .into(),
        )
    }

    /// The plan the conversation is working to, or nothing where the provider
    /// has published none.
    ///
    /// Only the newest plan is drawn, and only as its steps' current state:
    /// the point of a pinned plan is what is left, not the document the agent
    /// wrote about it. It is a card of its own, headed by how far along it is;
    /// its steps scroll under that heading past [`PLAN_CEILING`], so a plan
    /// cannot take the pane from the conversation it is about.
    ///
    /// The plan is the lead's, so a subagent's transcript doesn't show it;
    /// [`pinned_plan`] says for how long it is shown.
    pub(super) fn plan_view(&self) -> Option<Element<'_, Message>> {
        let working = self.plan_shown()?;
        Some(plan_card(&self.snapshot.plan, working))
    }

    /// Whether the pinned plan is drawn, and if so whether the agent is at
    /// work on its step in hand; see [`Self::plan_view`].
    pub(in crate::app::chat_ui) fn plan_shown(&self) -> Option<bool> {
        if self.selected_subagent.is_some() {
            return None;
        }
        pinned_plan(&self.snapshot, self.plan_turn)
    }

    /// The submit modes the send controls expose, in the order the keyboard
    /// reaches them: the first is Ctrl+Enter, the second Ctrl+Shift+Enter.
    /// A message just sent is about to start a turn, so what is written
    /// after it steers or waits as it would once the turn shows.
    pub(in crate::app::chat_ui) fn submit_modes(&self) -> &'static [PromptMode] {
        if self.turn_under_way() {
            // A turn being stopped takes nothing steered into it; what is
            // written meanwhile waits for it to stop.
            match self.snapshot.capabilities.steer && !self.snapshot.stopping() {
                // A message taken back from the queue goes back the way it
                // was queued unless the other chord says otherwise.
                true if self.resend == Some(PromptMode::Queue) => {
                    &[PromptMode::Queue, PromptMode::Steer]
                }
                true => &[PromptMode::Steer, PromptMode::Queue],
                false => &[PromptMode::Queue],
            }
        } else {
            &[PromptMode::Send]
        }
    }

    /// The control that cancels the active turn.
    ///
    /// A provider whose interrupt does not spare background subagents takes
    /// them down with the turn. Saying so on the control is not enough for
    /// Esc, which is pressed without reading it, so such a cancel waits for a
    /// second press, and [`Self::stop_confirmation`] names what it stops.
    /// The control keeps its size and place while it waits, so the draft
    /// beside it doesn't rewrap and the second press lands where the first
    /// did.
    pub(super) fn stop_control(&self, available: bool) -> Element<'_, Message> {
        let target = self.target;
        let at_stake = self.interrupt_casualties();
        let subagents = if at_stake == 1 {
            "subagent"
        } else {
            "subagents"
        };
        let armed = self.interrupt_armed.is_some() && at_stake > 0;
        // Send now reaches the turn without cancelling it, so while it is on
        // offer Stop points there.
        let instead = match (self.can_send_now(), at_stake > 0) {
            (true, true) => Some(
                "Send now delivers queued messages without stopping the turn or its subagents.",
            ),
            (true, false) => Some("Send now delivers queued messages without cancelling the turn."),
            (false, _) => None,
        };
        // A Stop on its way is not asked for twice: the control says it is
        // under way until the provider has taken it.
        let stopping = self.commands.stopping();
        let tooltip = if stopping {
            crate::interaction::RichTip::new("Stopping…")
        } else if armed {
            crate::interaction::RichTip::new(format!(
                "Confirm: cancel the active turn and stop {at_stake} background {subagents}"
            ))
        } else if at_stake > 0 {
            crate::interaction::RichTip::new(format!(
                "Cancel active turn and its {at_stake} background {subagents}"
            ))
        } else if self.turn_running() {
            crate::interaction::RichTip::new("Cancel active turn")
        } else {
            crate::interaction::RichTip::new("Stop before the turn begins")
                .note("Unsent messages return to the composer.")
        }
        .shortcut("Escape");
        let tooltip = match instead {
            Some(instead) if !stopping => tooltip.note(instead),
            _ => tooltip,
        };
        // Stop stands where Send does once there is a draft, so it wears the
        // same soft body: a filled square on the composer's lift, not a bare
        // glyph beside the microphone.
        let mut control = crate::ui_controls::icon_button(Icon::Stop, tooltip)
            .soft()
            .id(card_control_id(target.card, "chat-stop"))
            .on_press_maybe((available && !stopping).then(|| action(Action::Interrupt(target))));
        if armed {
            control = control
                .selected(true)
                .tone(crate::design::Tone::Themed(design::destructive_color));
        }
        // Disabled while the stop is on its way, it still says so on hover.
        if stopping {
            let provider = self.session.launch.provider.label();
            return crate::interaction::disabled_tooltip(
                control,
                format!("{provider} is stopping this turn."),
            );
        }
        control.into()
    }

    /// Whether the composer is empty and nothing is on its way into it, so
    /// a message written for the reader would displace nothing of theirs.
    pub(in crate::app::chat_ui) fn composer_is_untouched(&self) -> bool {
        !self.composer_has_draft()
            && self.attachment_inserts.count() == 0
            && !self.choosing_attachments()
    }

    /// Whether the composer holds something to send: words or attachments.
    pub(in crate::app::chat_ui) fn composer_has_draft(&self) -> bool {
        !self.attachments.is_empty()
            || self
                .composer
                .lines()
                .any(|line| !line.text.trim().is_empty())
    }

    /// While a cancel that also stops background subagents waits for its
    /// second press, what that press stops.
    pub(super) fn stop_confirmation(&self) -> Option<Element<'_, Message>> {
        let at_stake = self.interrupt_casualties();
        (self.interrupt_armed.is_some() && at_stake > 0).then(|| {
            // A draft takes Stop's place, leaving Escape the only way to
            // confirm; naming a button that isn't there sends the reader
            // looking for it.
            let again = if self.composer_has_draft() {
                "Esc"
            } else {
                "Stop or Esc"
            };
            let subagents = if at_stake == 1 {
                "subagent"
            } else {
                "subagents"
            };
            widget::container(
                widget::text(format!(
                    "Press {again} again to cancel the turn and stop {at_stake} background {subagents}"
                ))
                .size(design::TEXT_CAPTION)
                .class(cosmic::theme::Text::Custom(design::destructive_text)),
            )
            .padding(iced::Padding::from([space::XS, COMPOSER_PADDING]))
            .into()
        })
    }

    /// How many times the draft's text names `attachment`, an image whose
    /// chip then stands there, or `None` for one the tray shows instead: a
    /// file, an image without a reference of cagents' own, or any image
    /// while the draft's references are not counted, so that none goes
    /// unshown.
    pub(in crate::app::chat_ui) fn inline_occurrences(
        &self,
        attachment: &Attachment,
    ) -> Option<usize> {
        let reference = attachment.reference.as_ref()?;
        let count = self.reference_counts.as_ref()?.count(reference.number);
        (count > 0).then_some(count)
    }

    /// The draft's images as chips at their references in the text,
    /// numbered from 1 in the order the text first names each. The keyboard
    /// and assistive tools take them grouped by image in that order, every
    /// chip of one image before the next image's, rather than strictly by
    /// position when an image is named twice. The number is the message's
    /// own; the reference, and the image it names, are unchanged.
    pub(in crate::app::chat_ui) fn inline_chips(
        &self,
        target: Target,
        transitioning: bool,
    ) -> Vec<crate::ui_controls::field::InlineChip<'_, Message>> {
        let fixed = self.composer_read_only(transitioning);
        let (undo, redo) = if fixed {
            (None, None)
        } else {
            (
                self.composer_history(target, false),
                self.composer_history(target, true),
            )
        };
        let mut chips = Vec::new();
        let Some(counts) = &self.reference_counts else {
            return chips;
        };
        let named = counts.order().iter().filter_map(|named| {
            self.attachments.iter().enumerate().find(|(_, attachment)| {
                attachment
                    .reference
                    .as_ref()
                    .is_some_and(|reference| reference.number == *named)
            })
        });
        for ((index, attachment), number) in named.zip(1..) {
            let Some(occurrences) = self.inline_occurrences(attachment) else {
                continue;
            };
            let Some(reference) = &attachment.reference else {
                continue;
            };
            let token = reference.token();
            let source =
                attachment_source(attachment).filter(|source| *source != reference.label());
            let name = match source {
                Some(source) => format!("Image {number}, {source}"),
                None => format!("Image {number}"),
            };
            let width = inline_chip_width(number, !fixed);
            let marked = self.caret_reference == Some(reference.id);
            // As in the tray, Delete on a focused chip keeps the keyboard on
            // the images, while its × hands it back to the message.
            let removal =
                |how| (!fixed).then(|| action(Action::RemoveAttachment(target, index, how)));
            for occurrence in 0..occurrences {
                let tile = attachment_tile::tile(
                    inline_chip_id(target.card, reference.number, occurrence),
                    inline_chip_face(self.thumbnails.handle(&attachment.path), number, !fixed),
                    inline_chip_close(removal(Removal::Pointer)),
                    name.clone(),
                    removal(Removal::Key),
                )
                .inline()
                .marked(marked)
                .on_open((!transitioning).then(|| action(Action::OpenAttachment(target, index))))
                .on_history(undo.clone(), redo.clone());
                // Only a chip that opens its image says so.
                let element = if transitioning {
                    tile.into()
                } else {
                    crate::interaction::tooltip_above(tile, "Preview")
                };
                chips.push(crate::ui_controls::field::InlineChip {
                    token: token.clone(),
                    width,
                    element,
                });
            }
        }
        chips
    }

    /// The attachments the text does not name, as one compact strip above
    /// the message: a tile per image without a reference, with its
    /// thumbnail, and per file, wrapping onto more rows in a narrow pane
    /// rather than hiding any off its edge.
    pub(super) fn attachment_tray(
        &self,
        target: Target,
        transitioning: bool,
    ) -> Option<Element<'_, Message>> {
        let tiles: Vec<_> = self
            .attachments
            .iter()
            .enumerate()
            .filter(|(_, attachment)| self.inline_occurrences(attachment).is_none())
            .map(|(index, attachment)| {
                self.attachment_tile(target, index, attachment, transitioning)
            })
            .collect();
        if tiles.is_empty() {
            return None;
        }
        let tiles = tiles.into_iter();
        Some(
            widget::row::with_children(tiles.collect::<Vec<_>>())
                .spacing(step::GAP_S)
                .align_y(Alignment::Center)
                .padding([step::GAP_XS, step::GAP_M])
                .wrap()
                .vertical_spacing(step::GAP_S)
                .into(),
        )
    }

    /// Whether the draft is fixed: while the provider starts or changes
    /// session, and in a saved conversation the update refused, which takes
    /// no message in this pane until it reopens (#2905), so the box would
    /// take typing with nowhere to send it. What it holds stays readable and
    /// copyable. A pane that can start a new conversation in its place,
    /// which takes the message along, and a refused first message stay
    /// editable.
    pub(in crate::app::chat_ui) fn composer_read_only(&self, transitioning: bool) -> bool {
        transitioning
            || (self
                .start_blocked
                .is_some_and(|reopen| !reopen.offers_fresh())
                && !self.is_draft())
    }

    /// The message's undo, or redo with `redo`, when its history has a step
    /// that way; a chord with none is left to the workspace.
    pub(super) fn composer_history(&self, target: Target, redo: bool) -> Option<Message> {
        let step = if redo {
            self.composer_undo.can_redo()
        } else {
            self.composer_undo.can_undo()
        };
        step.then(|| action(Action::ComposerUndo(target, redo)))
    }

    pub(super) fn attachment_tile<'a>(
        &'a self,
        target: Target,
        index: usize,
        attachment: &'a Attachment,
        transitioning: bool,
    ) -> Element<'a, Message> {
        let label = attachment_title(attachment);
        // While the draft is fixed, so are its attachments, for the keyboard
        // as for the ×, and the message's history.
        let fixed = self.composer_read_only(transitioning);
        let (undo, redo) = if fixed {
            (None, None)
        } else {
            (
                self.composer_history(target, false),
                self.composer_history(target, true),
            )
        };
        let removal =
            |removal| (!fixed).then(|| action(Action::RemoveAttachment(target, index, removal)));
        let remove = removal(Removal::Key);
        let close = widget::container(attachment_close(removal(Removal::Pointer)))
            .center_y(Length::Fixed(ATTACHMENT_CHIP - 6.0));
        let id = attachment_tile_id(target.card, index);
        // Room at the trailing end for the × it reveals, where it has one.
        let trailing = if fixed {
            step::GAP_S
        } else {
            ATTACHMENT_CLOSE + 6.0
        };
        if !is_image_attachment(attachment) {
            let face = file_chip(&label, trailing);
            // The chip names the file; where it is, the path, waits for the
            // pointer, above the chip rather than over the draft below it.
            return crate::interaction::tooltip_above(
                attachment_tile::tile(id, face, close, label, remove).on_history(undo, redo),
                attachment.path.display().to_string(),
            );
        }
        let source = attachment_source(attachment).filter(|source| *source != label);
        let name = match source {
            Some(source) => format!("{label}, {source}"),
            None => label.clone(),
        };
        let marked = attachment
            .reference
            .as_ref()
            .is_some_and(|reference| self.caret_reference == Some(reference.id));
        // Everything a reader needs is on the chip itself, so it has no
        // tooltip of its own to cover it or its neighbours, unless the file
        // it came from is named too long to show whole.
        let full = source
            .filter(|source| source.chars().count() > ATTACHMENT_NAME_LIMIT)
            .map(str::to_owned);
        let tile = attachment_tile::tile(
            id,
            image_chip(
                self.thumbnails.handle(&attachment.path),
                label,
                source,
                trailing,
            ),
            close,
            name,
            remove,
        )
        .on_open((!transitioning).then(|| action(Action::OpenAttachment(target, index))))
        .on_history(undo, redo)
        .marked(marked);
        match full {
            Some(full) => crate::interaction::tooltip_above(tile, full),
            None => tile.into(),
        }
    }

    /// The `+` at the composer's leading edge, and the menu it opens while it
    /// is open.
    ///
    /// Attaching, steering timing and the conversation commands are each used
    /// now and then, so they share one entry point instead of each holding a
    /// toolbar slot beside the draft. `None` when the conversation offers none
    /// of them.
    pub(super) fn composer_actions(
        &self,
        transitioning: bool,
        waiting_for_workspace: bool,
    ) -> Option<(Element<'_, Message>, Option<Element<'_, Message>>)> {
        let target = self.target;
        let snapshot = &self.snapshot;
        let rows = self.composer_action_rows(transitioning);
        if rows.is_empty() && !self.composer_menu_searchable() {
            return None;
        }
        let open = self.composer_actions || self.branch_picker;
        let label = if rows.iter().any(|(row, _)| *row == ComposerRow::Attach) {
            "Attach files and more actions"
        } else {
            "More actions"
        };
        let anchor = crate::ui_controls::icon_button(Icon::Plus, label)
            .id(card_control_id(target.card, "chat-actions"))
            .selected(open)
            .on_press(action(Action::ComposerActions(target, !open)));
        let popup = open.then(|| {
            let content: Element<'_, Message> = if self.branch_picker {
                // Until the fork points are listed, the ones shown are the
                // last listing's, and nothing forks while that is asked.
                let enabled = self.can_fork(transitioning) && !waiting_for_workspace;
                let mut choices: Vec<Element<'_, Message>> = Vec::new();
                let codex = self.session.launch.provider == Provider::Codex;
                choices.push(design::heading("Fork chat").into());
                if waiting_for_workspace {
                    choices.push(design::caption(WAITING_FOR_WORKSPACE).into());
                }
                choices.push(
                    design::caption(if codex {
                        "Start a new chat after a completed turn, or copy the whole conversation."
                    } else {
                        "Start a new chat before a prompt, then edit or resend its draft."
                    })
                    .into(),
                );
                if codex {
                    choices.push(
                        crate::ui_controls::button::secondary("Fork entire conversation")
                            .width(Length::Fill)
                            .on_press_maybe(enabled.then(|| {
                                action(Action::Command(target, Command::Branch { id: None }))
                            }))
                            .into(),
                    );
                }
                for point in &snapshot.branch_points {
                    choices.push(crate::interaction::tooltip(
                        crate::ui_controls::button::secondary(Self::short_description(
                            &point.label,
                            36,
                        ))
                        .name(point.label.as_str())
                        .width(Length::Fill)
                        .on_press_maybe(enabled.then(|| {
                            action(Action::Command(
                                target,
                                Command::Branch {
                                    id: Some(point.id.clone()),
                                },
                            ))
                        })),
                        point.label.as_str(),
                    ));
                }
                choices.push(
                    crate::ui_controls::button::secondary("Back")
                        .on_press(action(Action::BranchPicker(target, false)))
                        .into(),
                );
                widget::column::with_children(choices)
                    .spacing(step::GAP_S)
                    .into()
            } else {
                self.composer_menu_view(transitioning, waiting_for_workspace)
            };
            widget::container(content).width(COMPOSER_MENU_WIDTH).into()
        });
        Some((anchor.into(), popup))
    }

    /// The `+` menu's own list: a search when there are commands or skills
    /// to find, then the composer's actions, then the commands and skills
    /// the search matches.
    pub(super) fn composer_menu_view(
        &self,
        transitioning: bool,
        waiting_for_workspace: bool,
    ) -> Element<'_, Message> {
        let target = self.target;
        let snapshot = &self.snapshot;
        let entries = self.composer_menu(transitioning);
        // Enter in the search takes the first entry that can be pressed, so
        // while the search has the keyboard that row shows the key. Once the
        // keyboard moves into the rows, the row it is on is filled and Enter
        // takes that one instead; without a search it opens there.
        let searchable = self.composer_menu_searchable();
        let chosen = (searchable && self.composer_search_focused)
            .then(|| entries.iter().position(|(_, enabled)| *enabled))
            .flatten();
        let rows: Vec<Element<'_, Message>> = entries
            .into_iter()
            .enumerate()
            .map(|(index, (entry, enabled))| match entry {
                MenuEntry::Row(row) => {
                    let enabled = enabled && !(waiting_for_workspace && row == ComposerRow::Fork);
                    let pressed = enabled.then(|| action(self.composer_row_action(row)));
                    let (icon, label, description, name): (_, Cow<'_, str>, Cow<'_, str>, _) =
                        match row {
                            ComposerRow::Attach => (
                                Icon::Attachment,
                                "Attach files or images…".into(),
                                "Add to this draft".into(),
                                None,
                            ),
                            ComposerRow::Plan => {
                                let back = self.plan_toggle().unwrap_or(PLAN_MODE);
                                if back == PLAN_MODE {
                                    (
                                        Icon::List,
                                        "Plan mode".into(),
                                        "Explore and plan before making changes".into(),
                                        None,
                                    )
                                } else {
                                    (
                                        Icon::List,
                                        "Leave plan mode".into(),
                                        format!(
                                            "Return to {}",
                                            chat::permission_mode::label(
                                                self.session.launch.provider,
                                                back,
                                            )
                                        )
                                        .into(),
                                        None,
                                    )
                                }
                            }
                            ComposerRow::Steering => {
                                let wait = snapshot.interrupt_mode.as_deref() == Some("wait");
                                if wait {
                                    (
                                        Icon::Jump,
                                        "Steering: after turn".into(),
                                        "Switch to after tools".into(),
                                        Some(
                                            "Steering: after turn. Press to steer after tools instead",
                                        ),
                                    )
                                } else {
                                    (
                                        Icon::Jump,
                                        "Steering: after tools".into(),
                                        "Switch to after the turn".into(),
                                        Some(
                                            "Steering: after tools. Press to steer after the turn instead",
                                        ),
                                    )
                                }
                            }
                            ComposerRow::Fork => (
                                Icon::Branch,
                                "Fork conversation…".into(),
                                "Branch from an earlier turn".into(),
                                None,
                            ),
                            ComposerRow::Compact => (
                                Icon::Compress,
                                "Compact conversation".into(),
                                "Summarize earlier turns".into(),
                                Some(
                                    "Compact the conversation: summarize earlier turns to free context",
                                ),
                            ),
                        };
                    let current = RowCurrent::Menu {
                        enter: chosen == Some(index),
                    };
                    let lead = MenuLead::Column(Some(icon));
                    let mut button = menu_row(lead, label.clone(), description, None, current)
                        .id(card_control_id(target.card, row.id()))
                        .on_press_maybe(pressed);
                    button = button.name(name.map_or(label, Cow::Borrowed));
                    button.into()
                }
                MenuEntry::Named(name) => {
                    let insertion = name.insertion.clone().into_owned();
                    let kind = completion_kind(name.kind);
                    menu_row(
                        MenuLead::Column(None),
                        name.label(),
                        name.description,
                        Some(kind),
                        RowCurrent::Menu {
                            enter: chosen == Some(index),
                        },
                    )
                        .name(format!("{kind}: {}", name.label()))
                        .on_press_maybe(
                            enabled.then(|| action(Action::ComposerName(target, insertion))),
                        )
                        .into()
                }
            })
            .collect();
        let empty = rows.is_empty();
        // The rows scroll beneath the search field inside the popover.
        let list = crate::interaction::overflow_fade_y(
            widget::scrollable(crate::ui_controls::pointer_moves_focus(
                widget::column::with_children(rows)
                    .padding(design::with_vertical_rail(iced::Padding::ZERO)),
            ))
            .height(Length::Shrink),
            design::component_base,
        );
        let mut content: Vec<Element<'_, Message>> = Vec::new();
        if searchable {
            content.push(
                crate::ui_controls::field::search(
                    "Search actions, commands and skills",
                    self.composer_actions_query.as_str(),
                )
                .id(card_control_id(target.card, COMPOSER_SEARCH))
                .width(Length::Fill)
                .on_input(move |query| action(Action::ComposerActionsQuery(target, query)))
                .on_focus(action(Action::ComposerSearchFocus(target, true)))
                .on_unfocus(action(Action::ComposerSearchFocus(target, false)))
                // Enter takes the first match that can be pressed.
                .on_submit(move |_| action(Action::ComposerActionsSubmit(target)))
                .into(),
            );
        }
        if empty {
            content.push(
                widget::container(
                    design::caption("Nothing matches")
                        .class(cosmic::theme::Text::Custom(design::muted_text)),
                )
                // On the search field's text column.
                .padding([space::XS, design::list::label_offset()])
                .into(),
            );
        } else {
            content.push(
                widget::container(list)
                    .max_height(COMPOSER_MENU_CEILING)
                    .into(),
            );
        }
        widget::column::with_children(content)
            .spacing(space::XS)
            .into()
    }

    /// The account, model, reasoning effort, and permission mode, at the
    /// status line's own scale.
    ///
    /// They come back in two groups: the account leading the row, and the
    /// model followed by its permission mode at the footer's trailing edge.
    ///
    /// These were three full-size dropdowns stacked above the composer, which
    /// gave settings a reader changes occasionally more room than the message
    /// they were about to send. While a session is switching they are drawn as
    /// plain text: the values still matter, and a row of disabled controls
    /// says nothing a reader can act on.
    pub(super) fn session_controls<'a>(
        &'a self,
        transitioning: bool,
        accounts: Option<ChatAccounts<'a>>,
        offers: Vec<Offer<'a>>,
        shortcuts: &crate::settings::KeyboardShortcuts,
        fit: FooterFit,
        status_bar: crate::settings::ComposerStatusBar,
    ) -> (Vec<Element<'a, Message>>, Vec<Element<'a, Message>>) {
        let target = self.target;
        let snapshot = &self.snapshot;
        let mut context: Vec<Element<'a, Message>> = Vec::new();
        let mut controls: Vec<Element<'a, Message>> = Vec::new();
        if (status_bar.account || self.account_picker)
            && let Some(accounts) = accounts
        {
            context.push(self.account_picker(accounts, transitioning, shortcuts, fit));
        }
        let draft = self.is_draft();
        if (status_bar.model || self.model_picker.is_some())
            && ((snapshot.capabilities.model_selection && !snapshot.models.is_empty()) || draft)
        {
            let own = offers
                .iter()
                .find(|offer| offer.provider == self.session.launch.provider);
            let default_effort = own
                .and_then(|offer| offer.catalog)
                .and_then(|catalog| catalog.default_effort(self.chosen_model().id));
            let label = footer_model_label(
                snapshot,
                self.chosen_model(),
                draft,
                self.session.launch.provider,
                fit,
                own.and_then(|offer| advertised_default(offer.models, offer.catalog)),
                default_effort,
            );
            if transitioning {
                controls.push(bounded(
                    footer_cell(
                        crate::ui_controls::FadeText::caption(label.clone())
                            .limit(fit.label_limit()),
                    ),
                    &label,
                    "Model",
                    fit.label_limit(),
                ));
            } else {
                controls.push(self.model_picker(label, offers, shortcuts, fit));
            }
        }
        if (status_bar.permissions || self.permission_picker)
            && !snapshot.capabilities.permission_modes.is_empty()
        {
            let modes = &snapshot.capabilities.permission_modes;
            let chosen = self.chosen_permission_mode();
            let provider = self.session.launch.provider;
            // A Codex draft whose launch pairs a policy and sandbox that no
            // offered mode names still runs in that pair.
            let label = modes
                .iter()
                .map(String::as_str)
                .find(|mode| Some(*mode) == chosen)
                .or_else(|| {
                    chosen.filter(|mode| {
                        provider == Provider::Codex && chat::permission_mode::is_codex_pair(mode)
                    })
                })
                .map_or("Permissions", |mode| {
                    chat::permission_mode::label(provider, mode)
                });
            if transitioning || self.permission_change_waits_for_turn() {
                controls.push(footer_cell(design::caption(label)));
            } else {
                let open = self.permission_picker;
                let anchor = widget::button::custom(
                    // Faded rather than wrapped where a narrow footer leaves
                    // the leading group little room; the chevron that says
                    // this is a picker keeps its place either way.
                    crate::ui_controls::trailing(
                        crate::ui_controls::FadeText::caption(label),
                        widget::icon(Icon::ChevronDown.handle()).size(design::COMPACT_ICON_SIZE),
                        step::GAP_XS,
                    ),
                )
                .name("Choose permission mode")
                .id(card_control_id(
                    target.card,
                    super::super::PERMISSION_PICKER_CONTROL,
                ))
                .class(crate::ui_controls::control_style(open, None))
                .padding(CONTROL_PADDING)
                .on_press(action(Action::PermissionPicker(target, !open)));
                controls.push(crate::interaction::tooltip_above(
                    anchor,
                    crate::workspace_widget::shortcut_tooltip_named(
                        crate::workspace_widget::GlobalShortcut::ChatPermissions,
                        shortcuts,
                        "Choose permissions",
                    ),
                ));
            }
        }
        (context, controls)
    }

    /// A draft can explicitly pin its account. Started conversations display
    /// their current account; automatic routing may hand off between turns.
    pub(super) fn account_picker<'a>(
        &'a self,
        accounts: ChatAccounts<'a>,
        transitioning: bool,
        shortcuts: &crate::settings::KeyboardShortcuts,
        fit: FooterFit,
    ) -> Element<'a, Message> {
        let target = self.target;
        let open = self.account_picker && !transitioning;
        // A ring or avatar alone says nothing about whose allowance it is,
        // so the name stays beside it down to a split pane. There it is held
        // to the room the model, permission mode and context leave, and cut
        // first; the tightest footer shows the glyph alone, named on hover
        // and to assistive technology.
        let named = fit != FooterFit::Tight;
        let label = || -> Element<'a, Message> {
            let name = crate::ui_controls::FadeText::caption(accounts.current);
            if fit == FooterFit::Wide {
                name.into()
            } else {
                // Cut to a budget, and left out where the room left would
                // show only a faded sliver of it.
                name.limit(fit.label_limit())
                    .least(ACCOUNT_NAME_LEAST)
                    .into()
            }
        };
        // The account's usage stands where its avatar would: the allowance
        // it has least of, a figure a reader acts on before sending, where an
        // avatar only repeats the name beside it. An account with no current
        // figure keeps the avatar.
        let gauge = accounts.gauge;
        let glyph = |passive: bool| -> Element<'a, Message> {
            match gauge {
                Some(gauge) => {
                    crate::ui_controls::budget_radial_toned(gauge.fraction, gauge.tone.ring_tone())
                }
                None if passive => crate::ui_controls::passive_icon(
                    Icon::Avatar.handle(),
                    design::COMPACT_ICON_SIZE,
                ),
                None => widget::icon(Icon::Avatar.handle())
                    .size(design::COMPACT_ICON_SIZE)
                    .into(),
            }
        };
        let usage = |tip: crate::interaction::RichTip<'static>| match gauge {
            Some(gauge) => gauge.detail(tip),
            None => tip,
        };
        if transitioning || !self.choosing() || !accounts.choosable {
            // Manual choices are made before the first message. Automatic
            // routing can hand off later at a safe idle boundary.
            //
            // The glyph alone says nothing to a screen reader, so it carries
            // the figure, and the account's name too wherever the caption
            // beside it may be cut short or left out.
            let avatar = match (fit == FooterFit::Wide, gauge) {
                (true, None) => glyph(true),
                (true, Some(gauge)) => {
                    crate::ui_controls::labelled(glyph(true), gauge.label.clone())
                }
                (false, None) => crate::ui_controls::labelled(
                    glyph(true),
                    format!("Account: {}", accounts.current),
                ),
                (false, Some(gauge)) => crate::ui_controls::labelled(
                    glyph(true),
                    format!("Account: {}, {}", accounts.current, gauge.label),
                ),
            };
            return crate::interaction::tooltip_above(
                footer_cell(
                    widget::row::with_children(std::iter::once(avatar).chain(named.then(label)))
                        .spacing(step::GAP_XS)
                        .align_y(Alignment::Center),
                ),
                usage(
                    crate::interaction::RichTip::new(accounts.current.to_owned()).note(
                        if self.session.launch.provider == Provider::Antigravity && !self.is_draft() {
                            "Antigravity keeps this conversation on its original account. Start a new chat to use another account."
                        } else if !accounts.choosable {
                            "The only account signed in for this agent."
                        } else if self
                            .session
                            .launch
                            .recipe
                            .environment
                            .get(account::routing::AUTOMATIC_MARKER)
                            .is_some_and(|value| value == "1")
                        {
                            "Automatic can switch accounts between turns."
                        } else {
                            "Pinned to this conversation. Start a new one to use another account."
                        },
                    ),
                ),
            );
        }
        let chevron: Element<'a, Message> = widget::icon(Icon::ChevronDown.handle())
            .size(design::COMPACT_ICON_SIZE)
            .into();
        let anchor = widget::button::custom(
            widget::row::with_children([
                glyph(false),
                // The name gives way where the row is short; the chevron
                // that says this is a picker keeps its place.
                if named {
                    crate::ui_controls::trailing(label(), chevron, step::GAP_XS)
                } else {
                    chevron
                },
            ])
            .spacing(step::GAP_XS)
            .align_y(Alignment::Center),
        )
        .name(match (fit == FooterFit::Wide, gauge) {
            (true, None) => Cow::Borrowed("Choose an account"),
            (true, Some(gauge)) => Cow::Owned(format!("Choose an account, {}", gauge.label)),
            (false, None) => Cow::Owned(format!("Choose an account, now {}", accounts.current)),
            (false, Some(gauge)) => Cow::Owned(format!(
                "Choose an account, now {}, {}",
                accounts.current, gauge.label
            )),
        })
        .id(card_control_id(
            target.card,
            super::super::ACCOUNT_PICKER_CONTROL,
        ))
        .class(crate::ui_controls::control_style(open, None))
        .padding(CONTROL_PADDING)
        .on_press(action(Action::AccountPicker(target, !open)));
        let tip = crate::workspace_widget::shortcut_tooltip_named(
            crate::workspace_widget::GlobalShortcut::ChatAccount,
            shortcuts,
            "Choose an account",
        );
        // A footer that cuts or hides the name says it whole in the tooltip.
        let tip = if fit == FooterFit::Wide {
            tip
        } else {
            tip.row(crate::interaction::TipRow::new(
                "Account",
                accounts.current.to_owned(),
            ))
        };
        let anchor = crate::interaction::tooltip_above(anchor, usage(tip));
        let choices = open.then(|| {
            // Past a handful, the accounts are quicker named than found: a
            // search leads the list, takes the keyboard as it opens, and
            // narrows the list as it is typed into.
            let query = self.account_query.as_deref();
            let found =
                super::super::matching_accounts(accounts.choices, query.unwrap_or_default());
            // Only a search has a best match, which Enter takes; Enter in an
            // empty one would choose whichever account is listed first.
            let top = query
                .filter(|query| !query.trim().is_empty())
                .and(found.first())
                .map(|(_, choice)| action(Action::ChooseAccount(target, choice.id.clone())));
            let mut rows: Vec<Element<'a, Message>> = Vec::with_capacity(found.len() + 3);
            if let Some(query) = query {
                rows.push(
                    crate::ui_controls::field::search("Search accounts", query)
                        .id(card_control_id(
                            target.card,
                            super::super::ACCOUNT_SEARCH_CONTROL,
                        ))
                        .width(Length::Fill)
                        .on_input(move |query| action(Action::AccountQuery(target, query)))
                        .on_focus(action(Action::SearchFocused(target)))
                        .on_submit_maybe(top.clone().map(|choice| move |_: String| choice.clone()))
                        .into(),
                );
                if found.is_empty() {
                    rows.push(
                        widget::container(
                            design::caption("No account matches that.")
                                .class(cosmic::theme::Text::Custom(design::muted_text)),
                        )
                        .padding([step::GAP_XS, step::GAP_S])
                        .into(),
                    );
                }
            }
            let submits = top.is_some();
            let listed = found
                .into_iter()
                .enumerate()
                .map(|(rank, (index, choice))| {
                    let mut row: Vec<Element<'a, Message>> = Vec::new();
                    match choice.usage_fraction {
                        Some(fraction) => row.push(crate::ui_controls::budget_radial_toned(
                            fraction,
                            choice.tone.ring_tone(),
                        )),
                        None => row.push(
                            iced::widget::Space::new()
                                .width(design::RADIAL_GAUGE_SIZE)
                                .into(),
                        ),
                    }
                    let mut text: Vec<Element<'a, Message>> =
                        vec![crate::ui_controls::fade_text(choice.label).into()];
                    if !choice.detail.is_empty() {
                        text.push(
                            design::caption(choice.detail)
                                .class(choice.tone.text_class())
                                .into(),
                        );
                    }
                    row.push(
                        widget::column::with_children(text)
                            .spacing(1)
                            .width(Length::Fill)
                            .into(),
                    );
                    // The row Enter takes shows its key, as the search's answer.
                    if submits && rank == 0 {
                        row.push(crate::interaction::key_caps(
                            &crate::interaction::KeyChord::new("Enter"),
                        ));
                    }
                    // The account in use is checked; the fill is where the
                    // keyboard and the pointer are.
                    row.push(crate::ui_controls::choice_mark(choice.selected));
                    widget::button::custom(
                        widget::row::with_children(row)
                            .spacing(step::GAP_S)
                            .align_y(Alignment::Center),
                    )
                    .name(choice.label)
                    .id(card_control_id(
                        target.card,
                        &format!("chat-account-choice-{index}"),
                    ))
                    .selected(choice.selected)
                    .class(crate::sidebar::menu_row_style())
                    .padding([step::GAP_XS, step::GAP_S])
                    .width(Length::Fill)
                    .on_press(action(Action::ChooseAccount(target, choice.id.clone())))
                    .into()
                });
            if query.is_some() {
                // Beside a search, the list can be long enough to scroll; the
                // field above it and Manage below stay in place.
                rows.push(
                    widget::container(crate::interaction::overflow_fade_y(
                        widget::scrollable(crate::interaction::type_to_search(
                            crate::ui_controls::pointer_moves_focus(
                                widget::column::with_children(listed.collect::<Vec<_>>())
                                    .spacing(space::XXS)
                                    .padding(design::with_vertical_rail(iced::Padding::ZERO)),
                            ),
                            move |text| {
                                action(Action::SearchType(
                                    target,
                                    super::super::SearchPicker::Account,
                                    text,
                                ))
                            },
                        ))
                        .id(card_control_id(target.card, super::super::ACCOUNT_LIST))
                        .direction(iced::widget::scrollable::Direction::Vertical(
                            design::scrollbar(),
                        ))
                        .height(Length::Shrink),
                        design::component_base,
                    ))
                    .max_height(design::MODEL_POPUP_CEILING)
                    .into(),
                );
            } else {
                rows.extend(listed);
            }
            rows.push(
                widget::button::custom(design::caption("Manage accounts…"))
                    .id(card_control_id(target.card, "chat-manage-accounts"))
                    .class(crate::sidebar::menu_row_style())
                    .padding([step::GAP_XS, step::GAP_S])
                    .width(Length::Fill)
                    .on_press(Message::AccountUi(crate::app::account_ui::Action::OpenPane))
                    .into(),
            );
            let rows = widget::column::with_children(rows)
                .spacing(space::XXS)
                .width(design::MODEL_POPUP_WIDTH);
            // Beside a search the pointer moves the keyboard only within the
            // scrolling list, never out of the search field above it.
            if query.is_some() {
                rows.into()
            } else {
                crate::ui_controls::pointer_moves_focus(rows)
            }
        });
        crate::ui_controls::popover(
            anchor,
            choices,
            widget::popover::Position::Top,
            self.picker_close(
                super::super::ACCOUNT_PICKER_CONTROL,
                Action::AccountPicker(target, false),
            ),
        )
    }

    /// Choosing a model by naming it rather than by finding it in a list.
    ///
    /// A dropdown is the right control for a handful of choices and the wrong
    /// one for hundreds. Providers now front models by the dozen - one of
    /// them offers every dated snapshot it has ever published - and a popup
    /// listing all of them left the reader scrolling a wall of near-identical
    /// slugs for one they could have named in three keystrokes. The field
    /// takes focus with the panel, narrows the list as they type, answers
    /// Enter with the top match and Escape by dismissing, so a model can be
    /// changed without the pointer ever entering the list.
    ///
    /// The anchor carries the provider's mark, because a draft's model is
    /// also its choice of agent: the one control says both which model and
    /// whose.
    pub(super) fn model_picker<'a>(
        &'a self,
        label: Cow<'a, str>,
        offers: Vec<Offer<'a>>,
        shortcuts: &crate::settings::KeyboardShortcuts,
        fit: FooterFit,
    ) -> Element<'a, Message> {
        let target = self.target;
        let open = self.model_picker.is_some();
        let label = if self
            .snapshot
            .fast_mode
            .as_ref()
            .is_some_and(|mode| mode.enabled())
        {
            Cow::Owned(format!("{label} · Fast"))
        } else {
            label
        };
        // An unlisted model is named by its id, which has no bound. Cut, the
        // trailing group stays narrow enough that the footer's leading group
        // keeps a column, and the tooltip says the whole name.
        let tip = crate::workspace_widget::shortcut_tooltip_named(
            crate::workspace_widget::GlobalShortcut::ChatModel,
            shortcuts,
            "Choose a model",
        );
        // The tightest footer shows the provider's icon alone, and says the
        // model on hover and to assistive technology.
        let named = fit != FooterFit::Tight;
        let limit = fit.label_limit();
        let (mut tooltip, name) = if !named || label.chars().count() > limit {
            (
                tip.row(crate::interaction::TipRow::new("Model", label.to_string())),
                Cow::Owned(format!("Choose a model, now {label}")),
            )
        } else {
            (tip, Cow::Borrowed("Choose a model"))
        };
        if !self.is_draft()
            && let Some(choice) = staged_model_choice(&self.snapshot, self.chosen_model())
        {
            tooltip = tooltip.note(format!("{choice} applies from the next turn."));
        }
        let anchor = widget::button::custom(
            widget::row::with_children(
                std::iter::once(
                    widget::icon(crate::ui_controls::provider_icon(
                        self.session.launch.provider,
                    ))
                    .size(design::COMPACT_ICON_SIZE)
                    .into(),
                )
                .chain(named.then(|| {
                    crate::ui_controls::FadeText::caption(label)
                        .limit(limit)
                        .into()
                }))
                .chain(std::iter::once(
                    widget::icon(Icon::ChevronDown.handle())
                        .size(design::COMPACT_ICON_SIZE)
                        .into(),
                )),
            )
            .spacing(step::GAP_XS)
            .align_y(Alignment::Center),
        )
        .name(name)
        .id(card_control_id(
            target.card,
            super::super::MODEL_PICKER_CONTROL,
        ))
        .class(crate::ui_controls::control_style(open, None))
        .padding(CONTROL_PADDING)
        .on_press(action(Action::ModelPicker(target, !open)));
        let anchor = crate::interaction::tooltip_above(anchor, tooltip);
        crate::ui_controls::popover(
            anchor,
            self.model_search(offers),
            widget::popover::Position::Top,
            self.picker_close(
                super::super::MODEL_PICKER_CONTROL,
                Action::ModelPicker(target, false),
            ),
        )
    }

    /// The provider rail, search field and list, pinned above the status line
    /// the picker sits on, or nothing while the picker is closed.
    ///
    /// A started conversation lists its own provider's models. A draft can
    /// start on any provider, so its rail holds one icon for each and the
    /// list beside it shows the provider picked there, opening on the
    /// conversation's own. A search looks across every provider at once,
    /// grouped under each, so nothing hides behind the rail.
    ///
    /// The shared popover anchors this above its control without changing the
    /// transcript's height or scroll position.
    pub(super) fn model_search<'a>(
        &'a self,
        offers: Vec<Offer<'a>>,
    ) -> Option<Element<'a, Message>> {
        let picker = self.model_picker.as_ref()?;
        let query = picker.query.as_str();
        let provider = self.session.launch.provider;
        let draft = self.choosing();
        let catalog = offers
            .iter()
            .find(|offer| offer.provider == provider)
            .and_then(|offer| offer.catalog);
        let offers = if draft {
            offers
        } else {
            vec![Offer {
                provider,
                models: &self.snapshot.models,
                catalog,
            }]
        };
        let offered =
            |candidate: &Provider| offers.iter().any(|offer| offer.provider == *candidate);
        let browsing = picker
            .provider
            .filter(offered)
            .or_else(|| offered(&provider).then_some(provider))
            .or_else(|| offers.first().map(|offer| offer.provider))
            .unwrap_or(provider);
        let (models, matches) = model_list(
            self.target,
            &offers,
            draft,
            (
                provider,
                self.chosen_model()
                    .model(&self.snapshot)
                    .map(|model| model.id.as_str())
                    .or(self.chosen_model().id),
            ),
            query,
            browsing,
        );
        let searching = !query.trim().is_empty();
        let show_rail = offers.len() > 1;
        let rail = show_rail.then(|| {
            model_rail(
                self.target,
                &offers,
                browsing,
                searching.then_some(matches.as_slice()),
            )
        });
        let mut settings: Vec<Element<'a, Message>> = Vec::new();
        // The effort and fast mode belong to the conversation's model. Under
        // another provider's models they would read as that provider's, and a
        // level chosen there could be one its models don't offer.
        let own = searching || browsing == provider;
        if own
            && self.snapshot.capabilities.reasoning_selection
            && let Some(model) = self.chosen_model().model(&self.snapshot)
            && !model.reasoning.is_empty()
        {
            let default_effort = reasoning_default(&self.snapshot, model, catalog);
            settings.push(
                widget::container(design::popover_section_label("Reasoning effort"))
                    .padding([0.0, design::POPOVER_ROW_INSET_X])
                    .into(),
            );
            settings.push(reasoning_control(
                self.target,
                model,
                default_effort,
                self.chosen_model().reasoning,
            ));
        }
        if own && let Some(mode) = &self.snapshot.fast_mode {
            let parked = self.silently_parked();
            let available = !self.disconnected
                && (!self.provider_stopped() || parked)
                && self.queued.is_none()
                && (self.snapshot.ready || parked)
                && self.snapshot.capabilities.fast_mode
                && self.snapshot.read_only_reason.is_none()
                && mode.changeable();
            let target = self.target;
            let enabled = mode.enabled();
            let label = match mode.state {
                crate::chat::FastModeState::Cooldown => "Fast mode · cooling down",
                _ => "Fast mode",
            };
            settings.push(crate::interaction::tooltip(
                widget::container(
                    crate::ui_controls::field::compact_toggle(enabled)
                        .label(label.to_owned())
                        .width(Length::Fill)
                        .id(card_control_id(target.card, "chat-fast-mode"))
                        .on_toggle_maybe(available.then_some(move |enabled| {
                            action(Action::Command(target, Command::SetFastMode { enabled }))
                        })),
                )
                .padding([space::XXS, design::POPOVER_ROW_INSET_X]),
                fast_mode_tooltip(mode),
            ));
        }
        let mut pane = vec![models];
        if !settings.is_empty() {
            pane.push(design::horizontal_rule());
            pane.push(
                widget::column::with_children(settings)
                    .spacing(space::S)
                    // Align the footer's trailing edge with the model rows above,
                    // which reserve the vertical scrollbar gutter.
                    .padding(design::with_vertical_rail(iced::Padding::from([
                        space::XXS,
                        0.0,
                    ])))
                    .into(),
            );
        }
        let content: Element<'a, Message> = widget::column::with_children(pane)
            .spacing(space::S)
            // The width is stated rather than left to the content:
            // without it the panel spanned the pane and the list
            // became a wall of slugs, and a panel that hugged its
            // widest row would change width with every keystroke.
            .width(design::MODEL_POPUP_WIDTH)
            .into();
        let body: Element<'a, Message> = match rail {
            Some(rail) => widget::row::with_children(vec![rail, design::vertical_rule(), content])
                .spacing(space::XS)
                // The rule takes the height of the rail or the pane, whichever
                // is taller, rather than every pixel the popover could have.
                .height(Length::Shrink)
                .into(),
            None => content,
        };
        Some(widget::container(body).padding(space::XXS).into())
    }

    /// One exchange's rows in a virtual transcript: each prompt, the step
    /// strip and each message is a row of its own, with its own key,
    /// fingerprint, height estimate and the item anchors find and scrolling
    /// address.
    ///
    /// A row is kept between frames, and built and laid out again only when
    /// something it draws changes, which is what stops a streaming answer
    /// from paying for every exchange above it twenty times a second. Rows
    /// are kept per message rather than per exchange, so an exchange that
    /// gains a message, or whose answer streams, pays for that message alone
    /// rather than for every message the exchange already holds.
    pub(super) fn push_turn_rows<'a>(
        &'a self,
        transcript: &mut VirtualRows<'a>,
        turn: &'a turn::Turn,
        content_width: f32,
        settings: markdown::Settings,
        dark: bool,
    ) {
        self.push_turn_rows_with(transcript, turn, content_width, settings, dark, None);
    }

    /// The notices drawn in the main transcript's exchange `turn`.
    pub(super) fn turn_notices<'s>(
        &'s self,
        turn: &'s turn::Turn,
    ) -> impl Iterator<Item = &'s failure::Incident> + 's {
        self.failure_ui.incidents.iter().filter(move |incident| {
            !incident.active_recovery
                && incident.child_scope.is_none()
                && incident.anchor.as_ref() == Some(&turn.key)
        })
    }

    /// Every item a row of `turn` draws, with its slot, in drawing order.
    /// A closed strip of steps draws none of its items' text.
    pub(super) fn turn_part_items(
        &self,
        turn: &turn::Turn,
        part: TurnPart,
        steps_shown: bool,
    ) -> Vec<(usize, turn::Slot)> {
        match part {
            TurnPart::Prompt(index) => vec![(index, turn::Slot::Prose)],
            TurnPart::Card(prose) | TurnPart::Prose(prose) => {
                vec![(turn.prose[prose].index, turn.prose[prose].slot)]
            }
            TurnPart::Gallery {
                prompt: true,
                start,
                len,
            } => turn.prompt[start..start + len]
                .iter()
                .map(|index| (*index, turn::Slot::Prose))
                .collect(),
            TurnPart::Gallery { start, len, .. } => turn.prose[start..start + len]
                .iter()
                .map(|placed| (placed.index, placed.slot))
                .collect(),
            TurnPart::Steps if steps_shown => turn
                .steps
                .iter()
                .filter(|placed| {
                    self.snapshot
                        .items
                        .get(placed.index)
                        .is_some_and(|item| !turn::is_carded_edit(item))
                })
                .map(|placed| (placed.index, placed.slot))
                .collect(),
            TurnPart::Edits => turn
                .steps
                .iter()
                .filter(|placed| {
                    self.snapshot
                        .items
                        .get(placed.index)
                        .is_some_and(|item| turn::is_carded_edit(item))
                })
                .map(|placed| (placed.index, placed.slot))
                .collect(),
            TurnPart::Steps => Vec::new(),
        }
    }

    /// The first item, in the transcript's order, that a row of `turn`
    /// draws.
    pub(super) fn turn_part_first(&self, turn: &turn::Turn, part: TurnPart) -> usize {
        match part {
            TurnPart::Prompt(index) => index,
            TurnPart::Card(prose) | TurnPart::Prose(prose) => turn.prose[prose].index,
            TurnPart::Gallery {
                prompt: true,
                start,
                ..
            } => turn.prompt[start],
            TurnPart::Gallery { start, .. } => turn.prose[start].index,
            TurnPart::Steps => turn
                .steps
                .iter()
                .filter(|placed| {
                    self.snapshot.items.get(placed.index).is_some_and(|item| {
                        !turn::is_carded_edit(item) && self.failure_ui.item(&item.id).is_none()
                    })
                })
                .map(|placed| placed.index)
                .min()
                .unwrap_or(usize::MAX),
            TurnPart::Edits => self.turn_edits_first(turn),
        }
    }

    /// How many rows an exchange draws.
    #[cfg(test)]
    pub(in crate::app::chat_ui) fn turn_row_count(&self, turn: &turn::Turn) -> usize {
        let mut rows = 0;
        self.for_each_turn_part(turn, |placement| {
            if matches!(placement, Placement::Row(..)) {
                rows += 1;
            }
        });
        rows
    }

    /// The notices of `turn`, each with the number of its rows drawn before
    /// it: those up to the last, in drawing order, that holds an item at or
    /// before the notice's own. A notice with no item of its own follows
    /// them all.
    pub(in crate::app::chat_ui) fn placed_turn_notices<'s>(
        &'s self,
        turn: &'s turn::Turn,
    ) -> Vec<(usize, &'s failure::Incident)> {
        let mut notices = self.turn_notices(turn).peekable();
        if notices.peek().is_none() {
            return Vec::new();
        }
        let mut firsts = Vec::new();
        self.for_each_turn_part(turn, |placement| {
            if let Placement::Row(part, _) = placement {
                firsts.push(self.turn_part_first(turn, part));
            }
        });
        notices
            .map(|incident| (notice_rows_before(&firsts, incident.at), incident))
            .collect()
    }

    /// Draws `incident`'s notice as a row of the transcript, a line of the
    /// timeline or a card set apart from it.
    pub(super) fn push_notice<'a>(
        &self,
        transcript: &mut VirtualRows<'a>,
        incident: &failure::Incident,
        reset_controls: Option<&crate::app::account_ui::resets::Controls>,
    ) {
        let anchor = self.find_anchor(&format!("failure:{}", incident.key));
        self.push_notice_row(transcript, incident, reset_controls, anchor);
    }

    /// Draws `incident`'s notice as a row keyed by the incident, reached
    /// through `anchor` whether or not it is drawn.
    pub(super) fn push_notice_row<'a>(
        &self,
        transcript: &mut VirtualRows<'a>,
        incident: &failure::Incident,
        reset_controls: Option<&crate::app::account_ui::resets::Controls>,
        anchor: iced::advanced::widget::Id,
    ) {
        use std::hash::{Hash, Hasher};
        let (notice, card) = self.failure_notice(incident, reset_controls);
        let open = self.failure_ui.expanded.contains(&incident.key);
        let mut key = crate::fingerprint::hasher();
        ("notice", &incident.key).hash(&mut key);
        let mut revision = crate::fingerprint::hasher();
        (self.failure_ui.revision, open, card).hash(&mut revision);
        let estimate = match (card, open) {
            (true, _) => 120.0,
            (false, true) => 140.0,
            (false, false) => TIMELINE_ROW,
        };
        transcript.push_keyed(
            (key.finish(), revision.finish(), estimate),
            vec![anchor.clone()],
            if card { Rhythm::Opening } else { Rhythm::Line },
            widget::container(notice).id(anchor).into(),
        );
    }

    /// Estimated height for a `TurnPart::Steps` row before measurement.
    /// A flat turn draws every visible step/thought and each non-leading
    /// hidden-thinking pause directly; a grouped strip starts at its one-line
    /// header height.
    pub(in crate::app::chat_ui) fn steps_row_estimate(&self, turn: &turn::Turn) -> f32 {
        if !self.flat_steps(turn) {
            return TIMELINE_ROW;
        }
        let rows = (self.strip_steps(turn).len() + self.flat_pauses(turn).count()).max(1);
        rows as f32 * TIMELINE_ROW + (rows - 1) as f32 * step::GAP_XS
    }

    pub(super) fn push_turn_rows_with<'a>(
        &'a self,
        transcript: &mut VirtualRows<'a>,
        turn: &'a turn::Turn,
        content_width: f32,
        settings: markdown::Settings,
        dark: bool,
        notices: Option<Option<&crate::app::account_ui::resets::Controls>>,
    ) {
        use std::hash::{Hash, Hasher};
        let placed = match notices {
            Some(_) => self.placed_turn_notices(turn),
            None => Vec::new(),
        };
        let reset_controls = notices.flatten();
        let push_notices = |transcript: &mut VirtualRows<'a>, before: usize| {
            for (_, incident) in placed.iter().filter(|(rows, _)| *rows == before) {
                self.push_notice(transcript, incident, reset_controls);
            }
        };
        let items = &self.snapshot.items;
        let mut common = self.turn_common_hasher(turn, dark);
        // The rows keep what they were built with, colours included.
        prose::inks(&settings.style).hash(&mut common);
        // Find reaches an exchange through its first row, whether or not
        // that row is mounted, and so does anything drawn before it.
        // Room for the row's own item too, which is usually all it holds.
        let mut leading = Vec::with_capacity(2);
        leading.push(self.find_anchor(&turn.key));
        let mut rows = 0;
        self.for_each_turn_part(turn, |placement| {
            let (part, cached) = match placement {
                // An item that draws nothing of its own, such as one still
                // being prepared, is addressed by the row drawn before it.
                Placement::Unplaced(item) => {
                    let id = scroll::item_id(&item.id);
                    match rows {
                        0 => leading.push(id),
                        _ => transcript.alias_last(id),
                    }
                    return;
                }
                Placement::Row(part, cached) => (part, cached),
            };
            let key = self.turn_row_key(turn, part);
            let mut aliases = match rows {
                0 => std::mem::take(&mut leading),
                _ => Vec::with_capacity(1),
            };
            let (item, footer) = match part {
                TurnPart::Steps => {
                    aliases.reserve(turn.steps.len());
                    aliases.extend(
                        turn.steps
                            .iter()
                            .filter_map(|placed| items.get(placed.index))
                            .filter(|item| !turn::is_carded_edit(item))
                            .map(|item| scroll::item_id(&item.id)),
                    );
                    (None, 0.0)
                }
                TurnPart::Edits => {
                    aliases.extend(
                        turn.steps
                            .iter()
                            .filter_map(|placed| items.get(placed.index))
                            .filter(|item| turn::is_carded_edit(item))
                            .map(|item| scroll::item_id(&item.id)),
                    );
                    (None, 0.0)
                }
                TurnPart::Prompt(index) => {
                    let item = &items[index];
                    aliases.push(scroll::item_id(&item.id));
                    let footer = match item.content {
                        ItemContent::Delivery { .. } if !self.delivery_carries_actions(item) => 0.0,
                        _ => MESSAGE_ACTION_FOOTER,
                    };
                    (Some(item), footer)
                }
                TurnPart::Card(prose) | TurnPart::Prose(prose) => {
                    let placed = &turn.prose[prose];
                    let item = &items[placed.index];
                    aliases.push(scroll::item_id(&item.id));
                    let footer = match (part, cached) {
                        (TurnPart::Prose(_), Some(cached)) => {
                            self.prose_action_footer(item, cached, placed.slot)
                        }
                        _ => 0.0,
                    };
                    (Some(item), footer)
                }
                TurnPart::Gallery { .. } => {
                    aliases.extend(
                        self.turn_gallery(turn, part)
                            .iter()
                            .map(|item| scroll::item_id(&item.id)),
                    );
                    (None, 0.0)
                }
            };
            // An exchange the reader or another agent opened is set apart
            // from the one before it. Every other row is spaced by what it
            // and the row above it are, so the timeline reads as one list
            // across the groups it is folded into.
            let rhythm = match part {
                // What another agent or a background task sent is a line
                // of the timeline, like the steps that started it; a compaction
                // divider keeps block breathing room as a structural boundary.
                TurnPart::Prompt(index)
                    if matches!(items[index].content, ItemContent::Delivery { .. }) =>
                {
                    if step::is_compaction_notice(&items[index].content) {
                        Rhythm::Block
                    } else {
                        Rhythm::Line
                    }
                }
                _ if rows == 0 && !turn.prompt.is_empty() => Rhythm::Opening,
                TurnPart::Prompt(_) => Rhythm::Block,
                TurnPart::Steps | TurnPart::Card(_) => Rhythm::Line,
                // Pictures are read as a whole, as one image is, and the
                // cards of what changed as one block of them.
                TurnPart::Gallery { .. } | TurnPart::Edits => Rhythm::Block,
                TurnPart::Prose(prose) => {
                    let placed = &turn.prose[prose];
                    self.prose_layout
                        .continuations
                        .get(&placed.index)
                        .filter(|_| placed.slot != turn::Slot::Thinking)
                        .map_or_else(
                            || Rhythm::of(&items[placed.index], placed.slot, false),
                            |seam| Rhythm::Continuation(*seam),
                        )
                }
            };
            let estimate = match (part, item) {
                // Its tiles' room is known before any picture arrives.
                (TurnPart::Gallery { .. }, _) => self.gallery_estimate(turn, part, content_width),
                (TurnPart::Edits, _) => self.turn_edits_estimate(turn),
                // A card draws a row for each step its command took.
                (TurnPart::Card(_), Some(_)) => {
                    let rows = cached
                        .and_then(|cached| cached.coordination.as_deref())
                        .map_or(1, Coordinated::rows);
                    rows as f32 * TIMELINE_ROW
                }
                (_, Some(item)) => row_estimate(item, rhythm, footer, content_width),
                // A flat turn draws every visible row directly; a grouped
                // strip starts at its single summary line.
                (_, None) => self.steps_row_estimate(turn),
            };
            if rows == 0 {
                push_notices(transcript, 0);
            }
            rows += 1;
            let fingerprint = self.turn_part_fingerprint(turn, part, key, cached, &common);
            transcript.lazy(
                key,
                fingerprint,
                estimate,
                aliases,
                Some(rhythm),
                footer,
                move || {
                    retained::kept(fingerprint, move || {
                        self.turn_part_view(turn, part, settings)
                    })
                },
            );
            push_notices(transcript, rows);
        });
        if rows == 0 {
            // An exchange that draws nothing yet is still reached through a
            // row of its own, which takes no room: the rows around it are
            // spaced as if it were not there.
            let mut key = crate::fingerprint::hasher();
            (0u8, &turn.key).hash(&mut key);
            transcript.lazy(
                key.finish(),
                common.finish(),
                0.0,
                leading,
                None,
                0.0,
                || widget::Space::new().into(),
            );
            push_notices(transcript, 0);
        }
    }

    /// The newest exchanges, read-only, for a glance from outside the pane:
    /// the same rows as the transcript, bottom-aligned in whatever height the
    /// caller gives them, with what the agent is doing now beneath. It holds
    /// nothing while the chat's transcript is not loaded.
    pub(in crate::app) fn transcript_preview(&self) -> Option<Element<'_, Message>> {
        if self.turns.is_empty() {
            return None;
        }
        let dark = cosmic::theme::is_dark();
        let active_theme = cosmic::theme::active();
        let markdown_settings = design::markdown_settings(&active_theme, design::TEXT_TRANSCRIPT);
        let mut transcript = VirtualRows::new();
        // The preview shows the end of the conversation, which the last few
        // exchanges fill however long it has run.
        let tail = self.turns.len().saturating_sub(PREVIEW_TURNS);
        for turn in &self.turns[tail..] {
            self.push_turn_rows(
                &mut transcript,
                turn,
                super::super::layout::READING_COLUMN,
                markdown_settings,
                dark,
            );
        }
        // The preview is a picture of the chat, so it carries no failure
        // control to press.
        if let Some((glyph, label)) = self.timeline_activity(false, None)
            && let Some(row) = self.closing_row(glyph, label, None, None)
        {
            transcript.push_line(row);
        }
        Some(self.observe_page_cards(transcript.children, Default::default()))
    }

    /// One exchange alone, every row of it mounted, as the transcript draws
    /// it.
    #[cfg(test)]
    pub(super) fn turn_view<'a>(
        &'a self,
        turn: &'a turn::Turn,
        settings: markdown::Settings,
        dark: bool,
    ) -> Element<'a, Message> {
        self.turn_view_in(
            turn,
            settings,
            dark,
            virtualized::Viewport {
                top: 0.0,
                height: 1.0e9,
                bottom: false,
            },
        )
    }

    /// One exchange alone, with the rows within `viewport` mounted.
    #[cfg(test)]
    pub(super) fn turn_view_in<'a>(
        &'a self,
        turn: &'a turn::Turn,
        settings: markdown::Settings,
        dark: bool,
        viewport: virtualized::Viewport,
    ) -> Element<'a, Message> {
        let mut rows = VirtualRows::new();
        self.push_turn_rows(
            &mut rows,
            turn,
            super::super::layout::READING_COLUMN,
            settings,
            dark,
        );
        let window = std::rc::Rc::new(std::cell::Cell::new(Some(viewport)));
        virtualized::column(rows.children, window)
    }

    #[cfg(test)]
    pub(in crate::app::chat_ui) fn find_turn_view_for_test(&self) -> Element<'_, Message> {
        let settings = design::markdown_settings(&cosmic::theme::active(), design::TEXT_TRANSCRIPT);
        self.turn_view(&self.turns[0], settings, cosmic::theme::is_dark())
    }

    pub(in crate::app::chat_ui) fn find_turn_matches(&self, key: &str) -> bool {
        self.find_matches.contains(key)
    }

    /// Everything an exchange draws, as one value: it changes when any of
    /// the exchange's rows would be drawn again.
    #[cfg(test)]
    pub(super) fn turn_fingerprint(&self, turn: &turn::Turn, dark: bool) -> u64 {
        use std::hash::{Hash, Hasher};
        let mut hasher = self.turn_common_hasher(turn, dark);
        self.turn_row_fingerprints(turn, dark).hash(&mut hasher);
        hasher.finish()
    }

    /// Each row an exchange draws, with the value that decides whether it
    /// is drawn again.
    #[cfg(test)]
    pub(super) fn turn_row_fingerprints(
        &self,
        turn: &turn::Turn,
        dark: bool,
    ) -> Vec<(TurnPart, u64)> {
        let common = self.turn_common_hasher(turn, dark);
        let mut rows = Vec::new();
        self.for_each_turn_part(turn, |placement| {
            if let Placement::Row(part, cached) = placement {
                let key = self.turn_row_key(turn, part);
                rows.push((
                    part,
                    self.turn_part_fingerprint(turn, part, key, cached, &common),
                ));
            }
        });
        rows
    }

    /// Visits, in order, where each item of an exchange is drawn: the rows
    /// it draws, with the prepared body each draws from, and the items that
    /// draw none of their own.
    pub(super) fn for_each_turn_part<'a>(
        &'a self,
        turn: &turn::Turn,
        mut visit: impl FnMut(Placement<'a>),
    ) {
        let items = &self.snapshot.items;
        let gallery = |indices: &mut dyn Iterator<Item = usize>| {
            images::tiles::run_length(
                indices.map(|index| items.get(index).is_some_and(|item| self.tiled(item))),
            )
        };
        let mut position = 0;
        while let Some(&index) = turn.prompt.get(position) {
            let len = gallery(&mut turn.prompt[position..].iter().copied());
            if len > 1 {
                visit(Placement::Row(
                    TurnPart::Gallery {
                        prompt: true,
                        start: position,
                        len,
                    },
                    None,
                ));
                position += len;
                continue;
            }
            position += 1;
            let Some(item) = items.get(index) else {
                continue;
            };
            let cached = self.cache.get(row_cache_key(&self.parent_cache_keys, item));
            // A delivery is drawn once its body is parsed, as an answer is.
            if matches!(item.content, ItemContent::Delivery { .. }) && cached.is_none() {
                visit(Placement::Unplaced(item));
            } else {
                visit(Placement::Row(TurnPart::Prompt(index), cached));
            }
        }
        let steps = || {
            turn.steps
                .iter()
                .filter_map(|placed| items.get(placed.index))
        };
        // A step shown as a failure is drawn as one rather than in
        // `TurnPart::Steps`, and succeeded file edits are always drawn once via
        // `TurnPart::Edits` directly beneath it (never duplicated). Emit
        // `TurnPart::Steps` whenever at least one non-omitted step or thought
        // remains.
        let has_visible_steps = steps()
            .any(|item| !turn::is_carded_edit(item) && self.failure_ui.item(&item.id).is_none());
        if has_visible_steps {
            visit(Placement::Row(TurnPart::Steps, None));
        } else {
            steps()
                .filter(|item| !turn::is_carded_edit(item))
                .for_each(|item| visit(Placement::Unplaced(item)));
        }
        if self.turn_has_edits(turn) {
            visit(Placement::Row(TurnPart::Edits, None));
        }
        let mut position = 0;
        while let Some(placed) = turn.prose.get(position) {
            let len = gallery(&mut turn.prose[position..].iter().map(|placed| placed.index));
            if len > 1 {
                visit(Placement::Row(
                    TurnPart::Gallery {
                        prompt: false,
                        start: position,
                        len,
                    },
                    None,
                ));
                position += len;
                continue;
            }
            let at = position;
            position += 1;
            let Some(item) = items.get(placed.index) else {
                continue;
            };
            let cached = Some(item)
                .filter(|item| self.failure_ui.item(&item.id).is_none())
                .and_then(|item| self.cache.get(row_cache_key(&self.parent_cache_keys, item)));
            visit(match cached {
                Some(prepared)
                    if placed.slot == turn::Slot::Card && prepared.coordination.is_some() =>
                {
                    Placement::Row(TurnPart::Card(at), cached)
                }
                Some(_) => Placement::Row(TurnPart::Prose(at), cached),
                None => Placement::Unplaced(item),
            });
        }
    }

    /// What names a row of an exchange from one frame to the next: the item
    /// it draws, or the exchange whose steps its strip folds.
    pub(super) fn turn_row_key(&self, turn: &turn::Turn, part: TurnPart) -> u64 {
        use std::hash::{Hash, Hasher};
        let mut key = crate::fingerprint::hasher();
        match part {
            TurnPart::Steps => (1u8, &turn.key).hash(&mut key),
            TurnPart::Edits => (5u8, &turn.key).hash(&mut key),
            TurnPart::Prompt(index) | TurnPart::Card(index) | TurnPart::Prose(index) => {
                let (kind, index) = match part {
                    TurnPart::Prompt(_) => (2u8, index),
                    _ => (3u8, turn.prose[index].index),
                };
                let item = &self.snapshot.items[index];
                (kind, &item.id).hash(&mut key);
                if self.colliding_row_ids.contains(&item.id) {
                    index.hash(&mut key);
                }
            }
            TurnPart::Gallery { .. } => (
                4u8,
                self.turn_gallery(turn, part).first().map(|item| &item.id),
            )
                .hash(&mut key),
        }
        key.finish()
    }

    /// What every row of an exchange draws alike, ready for each row to add
    /// its own.
    pub(super) fn turn_common_hasher(
        &self,
        turn: &turn::Turn,
        dark: bool,
    ) -> crate::fingerprint::Hasher {
        use std::hash::Hash;
        let mut hasher = crate::fingerprint::hasher();
        (
            self.target,
            dark,
            self.syntax_theme,
            self.failure_ui.revision,
        )
            .hash(&mut hasher);
        for incident in &self.failure_ui.incidents {
            self.failure_ui
                .expanded
                .contains(&incident.key)
                .hash(&mut hasher);
        }
        turn.key.hash(&mut hasher);
        self.find
            .as_ref()
            .filter(|_| self.find_turn_matches(&turn.key))
            .map(|_| {
                (
                    self.find_navigation.search_epoch(),
                    find_navigation::render_revision(self.target),
                )
            })
            .hash(&mut hasher);
        hasher
    }

    /// Everything one row of an exchange draws, folded into the value that
    /// decides whether it is drawn again.
    ///
    /// It reads the items' change tokens rather than their bodies, so it
    /// costs the same for a one-line answer as for a long one.
    pub(super) fn turn_part_fingerprint(
        &self,
        turn: &turn::Turn,
        part: TurnPart,
        key: u64,
        cached: Option<&CachedItem>,
        common: &crate::fingerprint::Hasher,
    ) -> u64 {
        use std::hash::{Hash, Hasher};
        let items = &self.snapshot.items;
        let mut hasher = common.clone();
        // The key names the row's own item, or its exchange's strip.
        key.hash(&mut hasher);
        let coordinating = match part {
            TurnPart::Prompt(index) => {
                0u8.hash(&mut hasher);
                self.hash_turn_item(index, cached, None, &mut hasher)
            }
            TurnPart::Steps => {
                1u8.hash(&mut hasher);
                (&turn.summary, self.strip_status(turn)).hash(&mut hasher);
                self.opened.get(&turn.key).hash(&mut hasher);
                self.tool_groups_expanded.hash(&mut hasher);
                (self.flat_steps(turn), turn.thinking, &turn.pauses).hash(&mut hasher);
                // A running group's live timer reads the shared clock on redraw
                // without rebuilding the row; a finished one hashes its settled
                // duration.
                if turn.running {
                    (true, turn.started_at()).hash(&mut hasher);
                } else {
                    (false, turn.working_for(0)).hash(&mut hasher);
                }
                let mut coordinating = false;
                for placed in &turn.steps {
                    let Some(item) = items.get(placed.index) else {
                        continue;
                    };
                    item.id.hash(&mut hasher);
                    coordinating |= self.hash_turn_item(
                        placed.index,
                        self.cache.get(row_cache_key(&self.parent_cache_keys, item)),
                        Some(placed.slot),
                        &mut hasher,
                    );
                }
                coordinating
            }
            TurnPart::Card(prose) | TurnPart::Prose(prose) => {
                2u8.hash(&mut hasher);
                let placed = &turn.prose[prose];
                self.prose_continues(placed.index, placed.slot)
                    .hash(&mut hasher);
                self.hash_turn_item(placed.index, cached, Some(placed.slot), &mut hasher)
            }
            TurnPart::Edits => {
                4u8.hash(&mut hasher);
                self.hash_turn_edits(turn, &mut hasher);
                false
            }
            TurnPart::Gallery { .. } => {
                3u8.hash(&mut hasher);
                for index in Self::turn_gallery_indices(turn, part) {
                    let Some(item) = self.snapshot.items.get(index) else {
                        continue;
                    };
                    item.id.hash(&mut hasher);
                    self.hash_turn_item(
                        index,
                        self.cache.get(row_cache_key(&self.parent_cache_keys, item)),
                        None,
                        &mut hasher,
                    );
                }
                false
            }
        };
        if coordinating {
            for agent in &self.snapshot.subagents {
                (&agent.id, &agent.kind, &agent.description, &agent.model).hash(&mut hasher);
                self.hash_agent_state(agent, &mut hasher);
            }
            // The client replaces its map whenever it learns an address, and a
            // new handle brings its own.
            std::sync::Arc::as_ptr(&self.agent_addresses).hash(&mut hasher);
        }
        hasher.finish()
    }

    /// What a row saying how `agent` stands draws from it.
    pub(super) fn hash_agent_state(
        &self,
        agent: &chat::Subagent,
        hasher: &mut crate::fingerprint::Hasher,
    ) {
        use std::hash::Hash;
        (
            agent.status,
            agent.waiting,
            agent.unloaded(),
            self.agent_work.get(&agent.id),
        )
            .hash(hasher);
        // While live, the row's elapsed widget reads the shared clock directly;
        // once settled, the fixed duration is hashed.
        if agent.is_live() {
            (true, agent_start_ms(agent)).hash(hasher);
        } else {
            (
                false,
                agent_elapsed_ms(agent, None).map(|millis| millis / 1_000),
            )
                .hash(hasher);
        }
    }

    /// What one item of an exchange, drawn from `cached`, contributes to its
    /// row's fingerprint beside the item's identity, which the caller adds,
    /// and whether it coordinates other agents, so that the row also tracks
    /// them.
    pub(super) fn hash_turn_item(
        &self,
        index: usize,
        cached: Option<&CachedItem>,
        slot: Option<turn::Slot>,
        hasher: &mut crate::fingerprint::Hasher,
    ) -> bool {
        use std::hash::Hash;
        let item = &self.snapshot.items[index];
        // The latest observation can change at provider heartbeat speed even
        // when the rendered content is unchanged.
        (
            self.row_owners.identity(item),
            item.started_at.or(item.at),
            slot,
            self.row_expanded(item),
        )
            .hash(hasher);
        if let Some(caption) = self.stopped_turn_caption(item) {
            caption.hash(hasher);
        }
        if item.content.is_step() {
            disclosure::item_duration_fingerprint(item).hash(hasher);
        }
        if slot == Some(turn::Slot::Thinking) {
            // A newer turn starting does not revive old reasoning that
            // already has another item after it.
            let finished = reasoning_finished(
                &self.snapshot.items,
                self.snapshot.busy && !self.snapshot.has_later,
                index,
            );
            (
                finished,
                reasoning_elapsed(
                    &self.snapshot.items,
                    index,
                    finished,
                    self.snapshot
                        .finished_at
                        .filter(|_| !self.snapshot.has_later),
                ),
            )
                .hash(hasher);
        }
        // Only this item's controls change on copy: which of them its last
        // copy answers at, and what it said there. Copying again refreshes
        // how long that shows without changing what is drawn.
        self.row_copy_feedback(item)
            .map(|feedback| (&feedback.key, feedback.refusal.as_deref()))
            .hash(hasher);
        cached
            .map(|cached| {
                (
                    cached.token,
                    cached.revision,
                    // Fixed footer strings change only when the displayed
                    // minute/date changes, not on every provider heartbeat.
                    cached.stamp.as_ref().map(|(_, label, full)| (label, full)),
                    cached.image.as_ref().map(iced::widget::image::Handle::id),
                    cached.image_source.is_some(),
                    self.preview_requested(item),
                    cached.image_wait.is_some(),
                    cached.image_unavailable,
                    cached.image_unreadable,
                )
            })
            .hash(hasher);
        // A running or failed change draws its cards in its step, again as
        // their patches are read and styled in the background.
        if let Some(cached) = cached.filter(|cached| !cached.edits.is_empty()) {
            (self.syntax_theme, cached.edit_previews(self.syntax_theme)).hash(hasher);
        }
        // What a Markdown image draws lives with the conversation, so a
        // preview that finished decoding redraws the row showing it.
        if cached.is_some_and(CachedItem::shows_figures) {
            self.figures.version().hash(hasher);
        }
        // So does a page card, as its preview arrives.
        for page in cached
            .and_then(|cached| cached.coordination.as_ref())
            .into_iter()
            .flat_map(|coordinated| coordinated.shown_pages())
        {
            self.page_previews.revisions(page.id).hash(hasher);
        }
        // An agent's report says how the agent stands now, so it tracks that
        // agent, and which agent its sender names. A heading that names its
        // sender as this conversation lists it changes when the listing does.
        // Nothing else a delivery says depends on either.
        if let ItemContent::Delivery {
            from,
            sender,
            summary,
            ..
        } = &item.content
            && from.is_empty()
            && !sender.is_empty()
        {
            if delivery_names_agent(from, sender, summary) {
                if let Some(agent) = self.subagent(sender) {
                    self.hash_agent_state(agent, hasher);
                }
                std::sync::Arc::as_ptr(&self.agent_addresses).hash(hasher);
            }
            self.listed_agent_name(sender).hash(hasher);
        }
        // A coordinating step names agents by what this conversation calls
        // them, links their transcripts while it lists them, tells how those
        // it left in the background are doing, and remembers which of its
        // parts the reader unfolded.
        if !cached.is_some_and(|cached| cached.coordination.is_some()) {
            return false;
        }
        let mut unfolded: Vec<&str> = self
            .unfolded
            .iter()
            .filter(|key| {
                key.strip_prefix(row_cache_key(&self.parent_cache_keys, item))
                    .is_some_and(|part| part.starts_with('#'))
            })
            .map(String::as_str)
            .chain(self.row_unfolded_parts(item))
            .collect();
        unfolded.sort_unstable();
        unfolded.hash(hasher);
        // A launch's open detail holds what its agent reported.
        self.folded_report(item)
            .map(|(report, reported)| (&report.id, reported.token, reported.revision))
            .hash(hasher);
        true
    }

    /// Whether the next row continues this message's displayed prose.
    pub(super) fn prose_continues(&self, index: usize, slot: turn::Slot) -> bool {
        self.selected_subagent.is_none()
            && slot != turn::Slot::Thinking
            && self.prose_layout.continuations.contains_key(&(index + 1))
    }

    /// The room a prose row leaves under it for its hover actions. A
    /// coordination row carries its actions in its context menu instead.
    pub(super) fn prose_action_footer(
        &self,
        item: &chat::Item,
        cached: &CachedItem,
        slot: turn::Slot,
    ) -> f32 {
        if slot == turn::Slot::Thinking
            && !(self.row_expanded(item)
                && cached
                    .reasoning
                    .as_ref()
                    .is_some_and(|preview| !preview.first.is_empty()))
        {
            return 0.0;
        }
        if matches!(item.content, ItemContent::Text { .. }) {
            MESSAGE_ACTION_FOOTER
        } else {
            0.0
        }
    }

    /// One row of an exchange, drawing `part` of it.
    pub(super) fn turn_part_view(
        &self,
        turn: &turn::Turn,
        part: TurnPart,
        settings: markdown::Settings,
    ) -> Element<'static, Message> {
        let _stage = chat_stage::scope(Stage::TurnBuild);
        let items = &self.snapshot.items;
        let placed = |index: usize| {
            let item = items.get(index)?;
            Some((
                item,
                self.cache
                    .get(row_cache_key(&self.parent_cache_keys, item))?,
            ))
        };
        match part {
            TurnPart::Prompt(index) => {
                let Some(item) = items.get(index) else {
                    return widget::Space::new().into();
                };
                let body = match (
                    &item.content,
                    self.cache.get(row_cache_key(&self.parent_cache_keys, item)),
                ) {
                    // Never in the user's own bubble.
                    (ItemContent::Delivery { .. }, Some(cached)) => {
                        self.delivery_view(item, cached, settings)
                    }
                    _ => self.prompt_view(item),
                };
                scroll::item(&item.id, body)
            }
            TurnPart::Steps => {
                // Turns with at most one visible work step (outside message
                // runs and the live hidden-thinking `strip_stands_for_step`
                // placeholder) render their visible thoughts, single work step,
                // and non-leading hidden-thinking pauses flat on the timeline
                // in chronological order — never wrapped in a collapsible group
                // strip that would have an empty title or repeat the lone step.
                if self.flat_steps(turn) {
                    let mut first_id: Option<&str> = None;
                    let mut rows: Vec<Element<'static, Message>> =
                        Vec::with_capacity(turn.steps.len() + turn.pauses.len());
                    let mut pauses = self.flat_pauses(turn).peekable();
                    let mut push_pauses =
                        |rows: &mut Vec<Element<'static, Message>>, before: usize| {
                            while let Some(pause) = pauses.next_if(|pause| pause.after <= before) {
                                rows.push(pause_text_line(pause.millis));
                            }
                        };
                    for (at, placed_step) in turn.steps.iter().enumerate() {
                        push_pauses(&mut rows, at);
                        let Some((item, cached)) = placed(placed_step.index) else {
                            continue;
                        };
                        if self.omitted_from_strip(item) {
                            continue;
                        }
                        if first_id.is_none() {
                            first_id = Some(item.id.as_str());
                        }
                        let row = if placed_step.slot == turn::Slot::Thinking {
                            self.text_view(
                                placed_step.index,
                                item,
                                cached,
                                turn::Slot::Thinking,
                                settings,
                            )
                        } else {
                            self.lone_step_view(turn, item, cached, settings)
                        };
                        rows.push(scroll::item(&item.id, row));
                    }
                    push_pauses(&mut rows, turn.steps.len());
                    let body: Element<'static, Message> = match rows.len() {
                        0 => return widget::Space::new().into(),
                        1 => rows.pop().unwrap(),
                        _ => widget::column::with_children(rows)
                            .spacing(step::GAP_XS)
                            .width(Length::Fill)
                            .into(),
                    };
                    return match first_id {
                        Some(id) => widget::container(body).id(scroll::steps_id(id)).into(),
                        None => body,
                    };
                }
                let strip = self.step_strip(turn, || {
                    let mut rows = Vec::with_capacity(turn.steps.len() + turn.pauses.len());
                    let mut pauses = turn.pauses.iter().peekable();
                    // Thinking with nothing to read is listed where it fell
                    // among the steps, as a line of its own.
                    let mut think = |rows: &mut Vec<_>, before: usize| {
                        while let Some(pause) = pauses.next_if(|pause| pause.after <= before) {
                            if let Some(item) = items.get(pause.index) {
                                rows.push(pause_row(&item.id, pause.millis));
                            }
                        }
                    };
                    for (at, placed_step) in turn.steps.iter().enumerate() {
                        think(&mut rows, at);
                        let Some((item, cached)) = placed(placed_step.index) else {
                            continue;
                        };
                        if self.omitted_from_strip(item) {
                            continue;
                        }
                        let key = if self.colliding_row_ids.contains(&item.id) {
                            selection::logical_identity(&item.id, &[9, placed_step.index as u32])
                        } else {
                            selection::logical_identity(&item.id, &[9])
                        };
                        let revision = {
                            use std::hash::{Hash, Hasher};
                            let mut revision = crate::fingerprint::hasher();
                            (
                                cached.revision,
                                self.row_owners.identity(item),
                                self.row_expanded(item),
                                self.stopped_turn_caption(item),
                                cached
                                    .coordination
                                    .as_deref()
                                    .filter(|coordinated| coordinated.is_card())
                                    .map(|coordinated| self.card_disclosure(item, coordinated)),
                            )
                                .hash(&mut revision);
                            revision.finish()
                        };
                        // Header elements are cheap owned metadata; only a
                        // mounted row creates their widget tree and geometry.
                        // A message keeps the row it has alone, its
                        // recipient and how it stands.
                        let row = match cached.coordination.as_deref() {
                            // A thought among the steps is drawn as one
                            // among prose is, folded to its first line.
                            _ if placed_step.slot == turn::Slot::Thinking => self.text_view(
                                placed_step.index,
                                item,
                                cached,
                                turn::Slot::Thinking,
                                settings,
                            ),
                            Some(coordinated) if turn.messages => {
                                self.coordination_card(item, cached, coordinated, settings)
                            }
                            _ => self.step_view(item, cached, settings),
                        };
                        let id = item.id.clone();
                        // A card draws a row for each step its command
                        // took, whether a message run or a mixed card.
                        let lines = cached
                            .coordination
                            .as_deref()
                            .filter(|coordinated| turn.messages || coordinated.is_card())
                            .map_or(1, Coordinated::rows);
                        let mut row = virtualized::Row::once(
                            key,
                            revision,
                            lines as f32 * (TIMELINE_ROW + step::GAP_XS),
                            Some(scroll::item_id(&id)),
                            // The air above each row, so the strip's
                            // rows keep the pitch of the rows around
                            // it at both of its ends.
                            move || {
                                widget::container(scroll::item(&id, row))
                                    .padding(iced::Padding::ZERO.top(step::GAP_XS))
                                    .into()
                            },
                        );
                        row.anchor = true;
                        rows.push(row);
                    }
                    think(&mut rows, turn.steps.len());
                    rows
                });
                // One measured strip supplies aliases for folded steps;
                // expanded rows below it supply their own, more precise item
                // bounds.
                match self
                    .strip_steps(turn)
                    .first()
                    .and_then(|step| items.get(step.index))
                {
                    Some(item) => widget::container(strip)
                        .id(scroll::steps_id(&item.id))
                        .into(),
                    None => strip,
                }
            }
            TurnPart::Card(prose) | TurnPart::Prose(prose) => {
                let slot = turn.prose[prose].slot;
                let Some((item, cached)) = placed(turn.prose[prose].index) else {
                    return widget::Space::new().into();
                };
                let body = match (&cached.coordination, &item.content) {
                    (Some(coordinated), _) if part == TurnPart::Card(prose) => {
                        self.coordination_card(item, cached, coordinated, settings)
                    }
                    // A thought is a row of the timeline, whose glyph sits
                    // where the words around it start.
                    (_, ItemContent::Text { .. }) if slot == turn::Slot::Thinking => {
                        self.text_view(turn.prose[prose].index, item, cached, slot, settings)
                    }
                    (_, ItemContent::Text { .. }) => step::on_timeline_edge(self.text_view(
                        turn.prose[prose].index,
                        item,
                        cached,
                        slot,
                        settings,
                    )),
                    (_, ItemContent::Image { .. }) => {
                        step::on_timeline_edge(self.image_preview(item, cached))
                    }
                    // Anything else in the answer slot is a step the grouping
                    // did not recognize, drawn the way a step is.
                    _ => self.step_view(item, cached, settings),
                };
                scroll::item(&item.id, body)
            }
            TurnPart::Edits => self.turn_edits_view(turn),
            TurnPart::Gallery { prompt, .. } => {
                let pictures = self.turn_gallery(turn, part);
                let gallery = self.gallery_view(&pictures, prompt);
                // The reader's own pictures are on their side, as their words
                // are; the agent's start where its words do.
                let gallery = if prompt {
                    gallery
                } else {
                    step::on_timeline_edge(gallery)
                };
                scroll::item(&pictures[0].id, gallery)
            }
        }
    }

    /// About how tall a gallery row of `turn` is in a column `content_width`
    /// wide, before it is drawn.
    pub(super) fn gallery_estimate(
        &self,
        turn: &turn::Turn,
        part: TurnPart,
        content_width: f32,
    ) -> f32 {
        let from_reader = matches!(part, TurnPart::Gallery { prompt: true, .. });
        gallery_height(&self.turn_gallery(turn, part), content_width, from_reader)
    }

    /// `pictures`, one after another from one sender, as one gallery. The
    /// reader's own are in the bubble one alone would have, on their side.
    pub(super) fn gallery_view(
        &self,
        pictures: &[&chat::Item],
        from_reader: bool,
    ) -> Element<'static, Message> {
        let gallery = self.image_tiles(pictures);
        if from_reader {
            widget::container(user_bubble(gallery, true, false))
                .align_x(Alignment::End)
                .width(Length::Fill)
                .into()
        } else {
            gallery
        }
    }

    /// The snapshot indices of the pictures a gallery row of `turn` draws, in
    /// order.
    pub(super) fn turn_gallery_indices(turn: &turn::Turn, part: TurnPart) -> Vec<usize> {
        let TurnPart::Gallery { prompt, start, len } = part else {
            return Vec::new();
        };
        if prompt {
            turn.prompt[start..start + len].to_vec()
        } else {
            turn.prose[start..start + len]
                .iter()
                .map(|placed| placed.index)
                .collect()
        }
    }

    /// The pictures a gallery row of `turn` draws, in order.
    pub(super) fn turn_gallery<'a>(
        &'a self,
        turn: &turn::Turn,
        part: TurnPart,
    ) -> Vec<&'a chat::Item> {
        let items = &self.snapshot.items;
        Self::turn_gallery_indices(turn, part)
            .into_iter()
            .filter_map(|index| items.get(index).map(|item| &**item))
            .collect()
    }

    /// What to call an attachment the reader just sent.
    ///
    /// A file has a name, and the name is all the reader needs: the directories
    /// above it are the ones they were just browsing. An inline attachment has
    /// no name at all, because its "path" is the payload itself, so the tail of
    /// it is base64 and the provider's description is the only thing that reads
    /// as a label.
    pub(super) fn attachment_label<'a>(path: &'a str, description: &'a str) -> &'a str {
        if !path.starts_with("data:")
            && let Some(name) = path.rsplit('/').next().filter(|name| !name.is_empty())
        {
            return name;
        }
        if description.is_empty() {
            "Attachment"
        } else {
            description
        }
    }

    /// Why something tried in this pane didn't happen, at the composer
    /// where it was tried. It is a note about that try rather than about the
    /// conversation, so it leaves the turn's outcome and the timeline alone.
    ///
    /// Without one, a draft whose provider isn't installed says so, before
    /// it is tried. That follows Accounts, so it has nothing to dismiss.
    pub(super) fn composer_note_view(
        &self,
        provider_note: Option<String>,
        can_copy_draft: bool,
    ) -> Option<Element<'_, Message>> {
        let (mut note, dismiss): (Cow<'_, str>, _) = match self.composer_note() {
            Some(note) => (note.into(), true),
            None => (provider_note?.into(), false),
        };
        let copy_draft = if note != ANTIGRAVITY_NEW_CHAT_NOTE {
            None
        } else if can_copy_draft {
            Some(
                crate::ui_controls::button::secondary("Copy draft to new chat")
                    .on_press(action(Action::NewChatOnAvailableAccount(self.target)))
                    .into(),
            )
        } else {
            note = ANTIGRAVITY_ORIGINAL_HOME_NOTE.into();
            None
        };
        let notice = widget::row::with_children(
            [
                crate::ui_controls::passive_icon(Icon::Warning, design::COMPACT_ICON_SIZE),
                design::caption(note)
                    .live(if dismiss { Live::Polite } else { Live::Off })
                    .class(cosmic::theme::Text::Custom(design::warning_text))
                    .wrapping(iced::widget::text::Wrapping::Word)
                    .width(Length::Fill)
                    .into(),
            ]
            .into_iter()
            .chain(dismiss.then(|| {
                small_icon(
                    Icon::Close,
                    "Dismiss",
                    Action::DismissComposerNote(self.target),
                )
            })),
        )
        .spacing(step::GAP_S)
        .align_y(Alignment::Center);
        let content: Element<'_, Message> = match copy_draft {
            Some(copy_draft) => widget::column::with_children([notice.into(), copy_draft])
                .spacing(step::GAP_XS)
                .into(),
            None => notice.into(),
        };
        Some(
            widget::container(content)
                .width(Length::Fill)
                .padding(step::GAP_S)
                .class(design::surface(
                    Some(design::sunken),
                    [design::RADIUS_M, design::RADIUS_M, 0.0, 0.0],
                    false,
                ))
                .into(),
        )
    }

    /// Says, where the queue was, that what a provider which did not come
    /// back was holding is now the reader's draft, and was not sent again.
    pub(super) fn restored_waiting_notice(&self) -> Option<Element<'_, Message>> {
        let restored = self.restored_waiting?;
        let text = restored.caption();
        Some(
            widget::container(
                widget::row::with_children(vec![
                    crate::ui_controls::passive_icon(Icon::History, design::COMPACT_ICON_SIZE),
                    design::caption(text).width(Length::Fill).into(),
                    small_icon(
                        Icon::Close,
                        "Dismiss",
                        Action::DismissRestoredWaiting(self.target),
                    ),
                ])
                .spacing(step::GAP_S)
                .align_y(Alignment::Center),
            )
            .width(Length::Fill)
            .padding(step::GAP_S)
            .class(design::surface(
                Some(design::sunken),
                [design::RADIUS_M, design::RADIUS_M, 0.0, 0.0],
                false,
            ))
            .into(),
        )
    }

    /// The messages waiting to be sent, docked on the composer.
    ///
    /// One list whoever holds a message - the provider's own queue or this
    /// chat, for a provider without one - because a reader asks the same of
    /// each: what is waiting, when it goes, and how to change their mind. A
    /// row is a glance rather than the message, so the list stays a list at
    /// a hundred entries; revising one takes it back into the composer, the
    /// one place that edits text and files.
    ///
    /// While the pane is `transitioning` its entries stay listed, but nothing
    /// in them can be pressed, as for the composer's other controls: the
    /// conversation takes no change then.
    pub(super) fn queue_view(&self, transitioning: bool) -> Option<Element<'_, Message>> {
        let target = self.target;
        let caps = &self.snapshot.capabilities;
        let available = !transitioning && !self.disconnected && !self.provider_stopped();
        let control = |name, label: &'static str, enabled: bool, message: Action| {
            crate::ui_controls::icon_button(name, label)
                .compact()
                .on_press_maybe(enabled.then(|| action(message)))
                .tone(crate::design::Tone::Themed(crate::design::muted_icon_color))
                .into()
        };
        let copy = |text: &str, source: QueueCopy| {
            (!text.is_empty()).then(|| {
                small_icon(
                    Icon::Copy,
                    "Copy queued message",
                    Action::CopyQueued(target, source),
                )
            })
        };
        let mut rows = Vec::new();
        let held = self.queue_held();
        let send_now = self.send_now_standing();
        let compacting = self.waiting_for_compaction();
        for queued in &self.snapshot.queued_messages {
            if self.queue_taken_back(&queued.id) {
                continue;
            }
            let entry = QueueEntry::Provider(queued.id.clone());
            let recalling = self.is_recalling(&queued.id);
            let available = available && !recalling;
            let preview = self
                .provider_queue
                .borrow_mut()
                .get(&self.snapshot, &queued.id);
            let mut controls: Vec<Element<'_, Message>> = preview
                .as_ref()
                .and_then(|preview| {
                    copy(
                        &queued.text,
                        QueueCopy::Provider(Arc::downgrade(preview), queued.id.clone()),
                    )
                })
                .into_iter()
                .collect();
            // Already sent, it can only be copied.
            let with_agent = queued.delivery == chat::QueueDelivery::WithAgent;
            if caps.queue_remove && !with_agent {
                // An entry the composer cannot hold whole keeps the control,
                // so its absence is not left to be wondered at.
                controls.push(if queued.editable {
                    control(
                        Icon::Edit,
                        "Take back to edit",
                        available,
                        Action::TakeBackQueued(target, Some(entry.clone())),
                    )
                } else {
                    control(
                        Icon::Edit,
                        "Too large or too rich to edit here; it can still be removed",
                        false,
                        Action::TakeBackQueued(target, Some(entry.clone())),
                    )
                });
            }
            if caps.queue_start && !with_agent {
                controls.push(control(
                    Icon::ChevronUp,
                    if held {
                        "Send this now"
                    } else {
                        "Send next, ahead of the rest"
                    },
                    available,
                    Action::Command(
                        target,
                        Command::StartQueued {
                            id: queued.id.clone(),
                        },
                    ),
                ));
            }
            if caps.queue_remove && !with_agent {
                controls.push(control(
                    Icon::Close,
                    "Remove from the queue",
                    available,
                    Action::RemoveQueued(target, entry),
                ));
            }
            rows.push(QueueRow {
                timing: QueueTiming::of_provider_message(
                    queued.delivery,
                    recalling,
                    held,
                    send_now,
                    compacting,
                ),
                text: preview.as_ref().map_or_else(
                    || Cow::Borrowed("Message…"),
                    |preview| Cow::Owned(preview.preview.to_string()),
                ),
                attachments: &queued.attachments,
                controls,
            });
        }
        // A message on its way to the provider's queue, or to steer the
        // turn, joins the list at once; the provider's own listing replaces
        // it once it has the message.
        for unconfirmed in self
            .commands
            .unconfirmed()
            .iter()
            .filter(|unconfirmed| !unconfirmed.outgoing.in_transcript())
        {
            let outgoing = &unconfirmed.outgoing;
            let retry = self.can_retry(unconfirmed);
            rows.push(QueueRow {
                timing: QueueTiming::Unconfirmed(retry),
                text: outgoing.preview.as_str().into(),
                attachments: &outgoing.prompt.attachments,
                controls: copy(
                    outgoing.prompt.text(),
                    QueueCopy::Initial(Arc::downgrade(&outgoing.prompt.source)),
                )
                .into_iter()
                .chain(self.unconfirmed_controls(outgoing.delivery, retry))
                .collect(),
            });
        }
        // One the provider took goes when its own listing says; until that
        // listing has it, when it was asked to.
        let leaving = self
            .commands
            .accepted()
            .map(|outgoing| (outgoing, true))
            .chain(self.commands.unsent().map(|outgoing| (outgoing, false)));
        for (outgoing, taken) in leaving.filter(|(outgoing, _)| !outgoing.in_transcript()) {
            rows.push(QueueRow {
                timing: match outgoing.mode {
                    _ if !taken => QueueTiming::Leaving,
                    PromptMode::Steer if compacting => QueueTiming::AfterCompaction,
                    PromptMode::Steer => QueueTiming::NextStep,
                    _ => QueueTiming::NextTurn,
                },
                text: outgoing.preview.as_str().into(),
                attachments: &outgoing.prompt.attachments,
                controls: copy(
                    outgoing.prompt.text(),
                    QueueCopy::Initial(Arc::downgrade(&outgoing.prompt.source)),
                )
                .into_iter()
                .collect(),
            });
        }
        for followup in &self.followups {
            let entry = QueueEntry::Local(followup.id);
            let sending = self.followup_sending(followup.id);
            rows.push(QueueRow {
                timing: if sending {
                    QueueTiming::Leaving
                } else {
                    QueueTiming::NextTurn
                },
                text: followup.preview.as_str().into(),
                attachments: &followup.attachments,
                controls: copy(&followup.text, QueueCopy::Local(followup.id))
                    .into_iter()
                    .chain([
                        control(
                            Icon::Edit,
                            "Take back to edit",
                            !sending && !transitioning,
                            Action::TakeBackQueued(target, Some(entry.clone())),
                        ),
                        control(
                            Icon::Close,
                            "Remove from the queue",
                            !sending && !transitioning,
                            Action::RemoveQueued(target, entry),
                        ),
                    ])
                    .collect(),
            });
        }
        debug_assert_eq!(rows.is_empty(), self.queue_is_empty());
        if rows.is_empty() {
            return None;
        }
        let count = rows.len();
        let (label, status) = self.queue_heading(count);
        // "Sending…" is the one thing about the queue a reader can't see
        // from its rows.
        let status = match (status, self.queue_sending()) {
            (Some(status), true) if !status.ends_with("sending now…") => {
                Some(format!("{status} · Sending…"))
            }
            (None, true) => Some("Sending…".to_owned()),
            (status, _) => status,
        };
        let collapsed = self.queue_collapsed;
        // Folded, the queue still says when a message needs the reader: one
        // the agent never confirmed waits for a retry or a dismissal.
        let unconfirmed = rows
            .iter()
            .filter(|row| matches!(row.timing, QueueTiming::Unconfirmed(_)))
            .count();
        let status = match (collapsed && unconfirmed > 0, status) {
            (true, Some(status)) => Some(format!("{status} · {unconfirmed} not confirmed")),
            (true, None) => Some(format!("{unconfirmed} not confirmed")),
            (false, status) => status,
        };
        let toggle = widget::button::custom(
            widget::row::with_children(vec![
                crate::ui_controls::passive_icon(
                    if collapsed {
                        Icon::ChevronRight
                    } else {
                        Icon::ChevronDown
                    },
                    design::COMPACT_ICON_SIZE,
                ),
                design::body(label)
                    .font(design::heading_font())
                    .wrapping(iced::widget::text::Wrapping::None)
                    .into(),
                queue_count_badge(count),
            ])
            .spacing(step::GAP_S)
            .align_y(Alignment::Center),
        )
        .name(if collapsed {
            "Show the queue"
        } else {
            "Hide the queue"
        })
        .description(self.queue_title(count))
        .class(crate::ui_controls::button::quiet_class())
        .padding([0.0, step::GAP_XS])
        .height(design::DENSE_ROW_HEIGHT)
        .on_press(action(Action::ToggleQueue(target)));
        let mut header: Vec<Element<'_, Message>> = vec![toggle.into()];
        header.push(match status {
            Some(status) => crate::ui_controls::FadeText::caption(status)
                .width(Length::Fill)
                .into(),
            None => iced::widget::Space::new().width(Length::Fill).into(),
        });
        header.extend(self.send_now_control(transitioning));
        let header: Element<'_, Message> = widget::row::with_children(header)
            .align_y(Alignment::Center)
            .spacing(step::GAP_S)
            .into();
        let mut panel: Vec<Element<'_, Message>> = vec![header];
        if !collapsed {
            // Waiting for the next step or the next turn is what the queue
            // is; a row says which only while it holds both.
            let mixed = rows.iter().any(|row| row.timing == QueueTiming::NextStep)
                && rows.iter().any(|row| row.timing == QueueTiming::NextTurn);
            let mut list: Vec<Element<'_, Message>> = Vec::with_capacity(2 * rows.len());
            for (index, row) in rows.into_iter().enumerate() {
                // Messages are told apart by a hairline between them, not
                // a glyph on each.
                if index > 0 {
                    list.push(queue_hairline());
                }
                let marked = row.timing.marked(mixed);
                list.push(queue_row(row, marked));
            }
            if self.snapshot.queued_messages.len() == chat::QueuedMessage::LIMIT {
                list.push(
                    widget::container(design::caption("Showing the first 128 queued messages"))
                        .padding([step::GAP_XS, step::GAP_S])
                        .into(),
                );
            }
            // The list runs to the panel's foot, its inset scrolling with
            // it, so a row passing the foot fades into the composer rather
            // than stopping short of it.
            panel.push(
                widget::container(crate::interaction::overflow_fade_y(
                    widget::scrollable(
                        widget::column::with_children(list)
                            .padding(design::with_vertical_rail(iced::Padding::ZERO)),
                    )
                    .id(card_control_id(self.target.card, "chat-queue"))
                    .direction(iced::widget::scrollable::Direction::Vertical(
                        design::scrollbar(),
                    ))
                    .height(Length::Shrink),
                    design::raised,
                ))
                .max_height(QUEUE_CEILING)
                .into(),
            );
        }
        // On the composer's own surface, inside its one outline, set off
        // from the draft below by a single rule.
        Some(
            widget::column![
                widget::column::with_children(panel)
                    .spacing(step::GAP_XS)
                    .padding(
                        iced::Padding::from([step::GAP_XS, step::GAP_S]).bottom(if collapsed {
                            step::GAP_XS
                        } else {
                            step::GAP_S
                        })
                    ),
                queue_hairline(),
            ]
            .width(Length::Fill)
            .into(),
        )
    }

    /// Whether item `id`'s own Copy is saying what its copy did.
    #[cfg(test)]
    pub(in crate::app::chat_ui) fn copy_note_shown(&self, id: &str) -> bool {
        self.copy_state(id, None).is_telling()
    }

    pub(in crate::app::chat_ui) fn row_copy_note_shown(&self, item: &chat::Item) -> bool {
        self.row_copy_state(item, None).is_telling()
    }

    pub(in crate::app::chat_ui) fn message_copy(
        &self,
        item: &chat::Item,
    ) -> Element<'static, Message> {
        let state = self.row_copy_state(item, None);
        let mut controls = vec![small_icon(
            state.icon(),
            state.label("Copy this message"),
            if item.logical_copy_body().is_some()
                && !self
                    .coordination_for(item)
                    .is_some_and(|card| card.is_card())
            {
                Action::CopyMessage(
                    self.target,
                    self.row_target(item),
                    self.message_copy_source(item),
                )
            } else if let Some(source) = self.excerpted_output_source(item) {
                Action::CopyStep(self.target, self.row_target(item), CopyPart::Text, source)
            } else {
                Action::Copy(self.target, self.row_target(item), CopyPart::Text)
            },
        )];
        // What the copy did, beside the Copy that made it. It stands in for
        // the timestamp until it lapses.
        if let Some(said) = state.said() {
            controls.push(said);
        } else if let Some((at, stamp, full)) = self
            .presentation_cache()
            .get(self.cache_key(item))
            .and_then(|cached| cached.stamp.as_ref())
            && item.at == Some(*at)
        {
            controls.push(
                widget::tooltip(
                    design::body(stamp.clone())
                        .class(cosmic::theme::Text::Custom(design::timeline_text)),
                    design::caption(full.clone()),
                    widget::tooltip::Position::Top,
                )
                .into(),
            );
        }
        widget::row::with_children(controls)
            .spacing(step::GAP_XS)
            .align_y(Alignment::Center)
            .into()
    }

    /// What can be done about a message the agent never confirmed, sent
    /// under `key`: send it again, which delivers it at most once, where
    /// `retry` allows, or stop showing it.
    pub(super) fn unconfirmed_controls<'a>(
        &self,
        key: chat::DeliveryKey,
        retry: bool,
    ) -> Vec<Element<'a, Message>> {
        let mut controls = Vec::new();
        if retry {
            controls.push(
                crate::ui_controls::icon_button(
                    Icon::Refresh,
                    "Send again. It won't arrive twice.",
                )
                .compact()
                .on_press(action(Action::RetryUnconfirmed(self.target, key)))
                .into(),
            );
        }
        controls.push(
            crate::ui_controls::icon_button(Icon::Close, "Stop showing this. It may still arrive.")
                .compact()
                .on_press(action(Action::DismissUnconfirmed(self.target, key)))
                .into(),
        );
        controls
    }

    /// A draft's first message while its conversation starts.
    ///
    /// It is drawn where it will be once sent, as the reader's own message,
    /// with what it is waiting on under it: sending it cleared the composer,
    /// and a message that vanished until the provider answered would read
    /// as lost.
    pub(super) fn queued_view(&self, queued: &Queued) -> Element<'static, Message> {
        let waiting = if let Some(hold) = &queued.admission {
            hold.waiting().to_owned()
        } else if self.is_draft() || !self.snapshot.ready {
            format!("Starting {}…", family_label(self.session.launch.provider))
        } else {
            "Sending…".to_owned()
        };
        // Until the message itself is on its way it can still be taken back,
        // to be edited or sent somewhere else.
        let sending = self
            .commands
            .iter()
            .any(|pending| pending.queued == Some(super::super::QueuedStep::Prompt));
        self.local_prompt_view(
            &queued.prompt,
            LocalStatus::Waiting(waiting),
            Some(!sending),
        )
    }

    /// A message of the reader's this window holds until its conversation
    /// has it: a first message while its conversation starts, or one sent
    /// and not yet shown.
    ///
    /// It is drawn where it will be once sent, as the reader's own message,
    /// with what it is waiting on under it: sending it cleared the composer,
    /// and a message that vanished until the provider answered would read
    /// as lost. `take_back` offers to return it to the composer, enabled or
    /// not, where that can be done.
    pub(super) fn local_prompt_view(
        &self,
        local: &super::super::prompt::LocalPrompt,
        status: LocalStatus,
        take_back: Option<bool>,
    ) -> Element<'static, Message> {
        // One message is prepared at a time; another, rarely, reads plain
        // until its turn.
        let prepared = self
            .local_prompt()
            .filter(|shown| Arc::ptr_eq(&shown.source, &local.source))
            .and(local.presentation.prepared.as_ref());
        let logical =
            selectable_prose::Logical::new(selection::logical_identity("queued-prompt", &[2]), 0);
        let body: Element<'static, Message> = if let Some(prepared) = prepared {
            let mut settings =
                design::markdown_settings(&cosmic::theme::active(), design::TEXT_TRANSCRIPT);
            settings.style.font = iced::Font::default();
            if prepared.full.len() > 2048 {
                let flow = local.presentation.flow.markdown_entry(
                    logical.identity,
                    prepared.full.clone(),
                    settings.style,
                );
                selectable_prose::flow_source(
                    settings.text_size,
                    settings.style.font,
                    self.target,
                    None,
                    logical,
                    flow,
                )
            } else {
                selectable_prose::logical_text(
                    prepared.full.spans(settings.style),
                    settings.text_size,
                    settings.style.font,
                    self.target,
                    None,
                    logical,
                )
            }
        } else {
            widget::text(prompt::preview(local.text()).0)
                .size(design::TEXT_TRANSCRIPT)
                .into()
        };
        let mut rows: Vec<Element<'static, Message>> = Vec::new();
        if !local.text().trim().is_empty() {
            rows.push(user_bubble(body, false, false));
        }
        // Its attachments read as they did in the composer: an image by its
        // chip, a file by its name.
        if !local.attachments.is_empty() {
            rows.push(
                widget::row::with_children(
                    local
                        .attachments
                        .iter()
                        .map(|attachment| {
                            let title = attachment_title(attachment);
                            if is_image_attachment(attachment) {
                                let source =
                                    attachment_source(attachment).filter(|source| *source != title);
                                image_chip(
                                    self.thumbnails.handle(&attachment.path),
                                    title,
                                    source,
                                    step::GAP_S,
                                )
                            } else {
                                design::caption(title).into()
                            }
                        })
                        .collect::<Vec<_>>(),
                )
                .spacing(step::GAP_S)
                .align_y(Alignment::Center)
                .wrap()
                .vertical_spacing(step::GAP_S)
                .into(),
            );
        }
        let mut controls = Vec::new();
        let mut status: Vec<Element<'static, Message>> = match status {
            LocalStatus::Waiting(waiting) => vec![
                crate::ui_controls::activity_spinner(
                    f32::from(design::COMPACT_ICON_SIZE),
                    design::accent_color,
                ),
                design::caption(waiting)
                    .live(Live::Polite)
                    .class(cosmic::theme::Text::Custom(design::muted_text))
                    .into(),
            ],
            LocalStatus::Sent => vec![
                design::caption("Sent")
                    .live(Live::Polite)
                    .class(cosmic::theme::Text::Custom(design::muted_text))
                    .into(),
            ],
            LocalStatus::Unconfirmed(key, retry) => {
                controls = self.unconfirmed_controls(key, retry);
                vec![crate::interaction::tooltip(
                    widget::row::with_children(vec![
                        crate::ui_controls::passive_icon(Icon::Warning, design::COMPACT_ICON_SIZE),
                        design::caption(UNCONFIRMED_LABEL)
                            .live(Live::Polite)
                            .class(cosmic::theme::Text::Custom(design::warning_text))
                            .into(),
                    ])
                    .spacing(step::GAP_XS)
                    .align_y(Alignment::Center),
                    unconfirmed_detail(retry),
                )]
            }
        };
        status.push(small_icon(
            Icon::Copy,
            // A message still to send is in the queue; one sent is the
            // reader's message like any other.
            if take_back.is_some() {
                "Copy queued message"
            } else {
                "Copy this message"
            },
            Action::CopyQueued(
                self.target,
                QueueCopy::Initial(Arc::downgrade(&local.source)),
            ),
        ));
        status.extend(controls);
        if let Some(enabled) = take_back {
            status.push(
                crate::ui_controls::icon_button(Icon::Undo, "Take the message back to edit it")
                    .compact()
                    .on_press_maybe(enabled.then(|| action(Action::CancelQueued(self.target))))
                    .into(),
            );
        }
        rows.push(
            widget::row::with_children(status)
                .spacing(step::GAP_XS)
                .align_y(Alignment::Center)
                .into(),
        );
        widget::column::with_children(rows)
            .spacing(step::GAP_XS)
            .align_x(Alignment::End)
            .width(Length::Fill)
            .into()
    }

    /// A user message's shown text, before its prepared form is ready: the
    /// text, whether it is an attachment, and whether it folds.
    pub(super) fn prompt_text(&self, item: &chat::Item) -> (String, bool, bool) {
        if let ItemContent::Image {
            reference: Some(reference),
            ..
        } = &item.content
        {
            return (reference.label(), true, false);
        }
        let attachment = matches!(item.content, ItemContent::Image { .. });
        let text = match &item.content {
            ItemContent::Text { text, .. } => Cow::Borrowed(text.as_str()),
            ItemContent::Image {
                path, description, ..
            } => Cow::Borrowed(Self::attachment_label(path, description)),
            content => turn::step_label(content),
        };
        if attachment {
            (text.into_owned(), true, false)
        } else {
            let (preview, long) = prompt::preview(&text);
            (preview, false, long)
        }
    }

    /// The user's own message.
    ///
    /// Set on the accent wash and tucked to the right. That placement is what
    /// identifies the author without printing "You" above every message, and
    /// the narrower measure keeps a turn's opening findable when scrolling
    /// back.
    pub(super) fn prompt_view(&self, item: &chat::Item) -> Element<'static, Message> {
        let prepared = self.prepared_prompt(item);
        let attachment = matches!(item.content, ItemContent::Image { .. });
        let image_text = self
            .prepared_literal(item)
            .and_then(literal_content::Content::image_prompt);
        // Pending cold/replaced sources show only their own bounded prefix.
        // Full literal text and catalog authority wait for the exact worker DTO.
        let (fallback, attachment, pending_long) = if attachment {
            (String::new(), true, false)
        } else if prepared.is_some() {
            (String::new(), false, false)
        } else {
            self.prompt_text(item)
        };
        let long = prepared.map_or(pending_long, |prompt| prompt.long);
        let expanded = self.row_expanded(item);
        let logical =
            selectable_prose::Logical::new(selection::logical_identity(&item.id, &[2]), 0);
        let body: Element<'static, Message> = if attachment {
            if let Some(path) = item.content.attached_file() {
                // A file the agent was handed by its path, such as a
                // spreadsheet: it has no picture, so its chip names it and
                // its type, and where it is waits for the pointer.
                let name = Path::new(path).file_name().map_or_else(
                    || path.to_owned(),
                    |name| name.to_string_lossy().into_owned(),
                );
                return self.attached_file_message(item, name, path.to_owned());
            }
            // Empty unowned paths also represent documents and refused image
            // receipts. Keep their descriptor instead of a generic read error.
            if let Some(cached) = self.presentation_cache().get(self.cache_key(item))
                && matches!(&item.content, ItemContent::Image { path, reference, .. }
                    if reference.is_some() || !path.is_empty())
            {
                self.image_preview(item, cached)
            } else {
                widget::row::with_children(vec![
                    widget::icon(Icon::Attachment.handle())
                        .size(design::COMPACT_ICON_SIZE)
                        .into(),
                    if let Some(text) = image_text {
                        prose::paragraph(
                            design::markdown_settings(
                                &cosmic::theme::active(),
                                design::TEXT_CAPTION,
                            ),
                            text,
                            self.target,
                            None,
                            Some(logical),
                            self.presentation_cache()
                                .get(self.cache_key(item))
                                .map(|cached| &cached.flow_cache),
                        )
                    } else if let ItemContent::Image {
                        reference: Some(reference),
                        ..
                    } = &item.content
                    {
                        design::caption(reference.label()).into()
                    } else {
                        design::caption("Loading attachment…").into()
                    },
                ])
                .spacing(step::GAP_XS)
                .align_y(Alignment::Center)
                .into()
            }
        } else {
            let text = if let Some(prompt) = prepared {
                let text = prompt.shown(expanded);
                let mut settings =
                    design::markdown_settings(&cosmic::theme::active(), design::TEXT_TRANSCRIPT);
                settings.style.font = iced::Font::default();
                if text.len() > 2048 {
                    let flow = self.presentation_cache()[self.cache_key(item)]
                        .flow_cache
                        .markdown_entry(logical.identity, text.clone(), settings.style);
                    selectable_prose::flow_source(
                        settings.text_size,
                        settings.style.font,
                        self.target,
                        None,
                        logical,
                        flow,
                    )
                } else {
                    selectable_prose::logical_text(
                        text.spans(settings.style),
                        settings.text_size,
                        settings.style.font,
                        self.target,
                        None,
                        logical,
                    )
                }
            } else {
                // This bounded nonselectable preview cannot certify a full
                // source/catalog before preparation accepts the current Item.
                widget::text(fallback).size(design::TEXT_TRANSCRIPT).into()
            };
            if long {
                widget::column::with_children(vec![
                    text,
                    disclosure::row(
                        if expanded { "Show less" } else { "Show more" }.to_owned(),
                        if expanded { "Show less" } else { "Show more" }.into(),
                        Icon::Chat,
                        None,
                        None,
                        Some(expanded),
                        Some(Action::Toggle(self.target, self.row_target(item))),
                    ),
                ])
                .spacing(step::GAP_S)
                .into()
            } else {
                text
            }
        };
        let message = user_bubble(body, attachment, long);
        widget::container(message_actions(
            message,
            self.message_copy(item),
            Alignment::End,
            self.row_copy_note_shown(item),
        ))
        .align_x(Alignment::End)
        .width(Length::Fill)
        .into()
    }

    /// A file the reader attached that the provider was handed by its path,
    /// as its chip, where the reader's own messages are; its path shows on
    /// hover. The chip opens the file with the application the system
    /// opens it with.
    pub(super) fn attached_file_message(
        &self,
        item: &chat::Item,
        name: String,
        path: String,
    ) -> Element<'static, Message> {
        let open = crate::interaction::a11y_target(
            widget::button::custom(file_chip_face(&name, step::GAP_S))
                .name(name.clone())
                .class(crate::ui_controls::sunken_control_style())
                .padding(0)
                .on_press(action(Action::OpenAttachedFile(
                    self.target,
                    self.row_target(item),
                ))),
        );
        let chip = crate::interaction::tooltip(
            crate::ui_controls::owned(self.row_target(item), open),
            path,
        );
        widget::container(message_actions(
            chip,
            self.message_copy(item),
            Alignment::End,
            self.row_copy_note_shown(item),
        ))
        .align_x(Alignment::End)
        .width(Length::Fill)
        .into()
    }

    /// A delivery's heading as the person reads it, which its row, tooltip
    /// and Copy all say. A summary that only repeats the body is left out.
    /// A sender the provider addresses only by a task or agent ID, with no
    /// summary to describe it, is named as this conversation lists that
    /// agent, or else as another agent: the ID itself means nothing to the
    /// person and is never shown.
    pub(in crate::app::chat_ui) fn delivery_heading(
        &self,
        kind: chat::DeliveryKind,
        from: &str,
        sender: &str,
        summary: &str,
        body: &str,
    ) -> String {
        let summary = if !body.is_empty() && body.trim() == summary.trim() {
            ""
        } else {
            summary
        };
        if from.is_empty() && summary.is_empty() && !sender.is_empty() {
            let name = self.listed_agent_name(sender);
            return chat::delivery_heading(kind, name.as_deref().unwrap_or_default(), "", "");
        }
        chat::delivery_heading(kind, from, sender, summary)
    }

    /// How a delivery's one line reads: its title, the outcome its badge
    /// gives, whether that is a failure, its glyph and the whole heading for
    /// its tooltip and accessible name. `first` is the heading's first line.
    ///
    /// Only explicit command and report outcomes are errors; a peer's prose
    /// mentioning a failure is ordinary delivered content. A report from an
    /// agent this conversation lists says how the agent stands now, as its
    /// row and tab do, so that a report it sent before it went on waiting for
    /// its own work, or that a later run settled otherwise, contradicts
    /// neither.
    pub(super) fn delivery_outcome<'a>(
        &self,
        kind: chat::DeliveryKind,
        monitor: bool,
        stopped: bool,
        from: &str,
        sender: &str,
        first: &'a str,
        heading: &str,
    ) -> DeliveryOutcome<'a> {
        let notice = kind == chat::DeliveryKind::Notice && !monitor;
        let command = notice.then(|| turn::command_outcome(first)).flatten();
        // An agent that ended with nothing to report, or whose result is
        // shown elsewhere, arrives as a notice under a report's heading, and
        // reads as one. A monitor's event is not a report, whatever it says.
        let report = match kind {
            chat::DeliveryKind::Report => true,
            chat::DeliveryKind::Notice => notice && command.is_none(),
            _ => false,
        }
        .then(|| delivery_report_outcome(from, first))
        .flatten();
        let agent = report
            .and_then(|_| (!sender.is_empty()).then(|| self.subagent(sender)))
            .flatten();
        let failed = match agent {
            Some(agent) => agent.status == chat::ToolStatus::Failed,
            None => {
                (notice && delivery_command_failed(heading))
                    || report.is_some_and(|(_, outcome)| outcome == "failed")
            }
        };
        // Where a turn was stopped is marked as other stopped work is, by a
        // still mark unlike the Stop control. A report keeps its kind's
        // glyph, and says how its agent stands beside its time.
        let glyph = if failed {
            Icon::Error
        } else if stopped {
            Icon::Ended
        } else if notice && turn::command_outcome(heading).is_some() {
            Icon::Terminal
        } else if kind == chat::DeliveryKind::Notice && report.is_none() {
            // An agent's notice reads as its report, under a report's glyph.
            Icon::Attention
        } else {
            Icon::Chat
        };
        let (title, outcome) = match (command, report, agent) {
            (Some((title, outcome)), ..) => (title, Some(Cow::Borrowed(outcome))),
            (None, Some((title, _)), Some(agent)) => (
                title,
                Some(Cow::Owned(lowercase_initial(
                    self.native_child_status(agent),
                ))),
            ),
            (None, Some((title, outcome)), None) => (title, Some(Cow::Borrowed(outcome))),
            (None, None, _) => (first, None),
        };
        let (mark, detail) = match (command, report, agent) {
            (Some((_, outcome)), ..) => command_mark(outcome),
            (None, _, Some(agent)) => agent_mark(agent, self.agent_work.get(&agent.id)),
            (None, Some((_, "finished")), None) => (Some(disclosure::Mark::Finished), None),
            (None, Some((_, "was stopped")), None) => (Some(disclosure::Mark::Stopped), None),
            _ => (None, None),
        };
        // Its tooltip and accessible name say it in the same words, and keep
        // what the report said where the agent has since moved on.
        let heading = match (agent, report, &outcome) {
            (Some(_), Some((_, reported)), Some(now)) => {
                let rest = &heading[first.len()..];
                // "was stopped" reads as it was said; "finished" was reported.
                let word = reported.strip_prefix("was ");
                if word.unwrap_or(reported) == now {
                    format!("{title} {now}{rest}")
                } else if word.is_some() {
                    format!("{title} {reported} · now {now}{rest}")
                } else {
                    format!("{title} reported {reported} · now {now}{rest}")
                }
            }
            _ => heading.to_owned(),
        };
        DeliveryOutcome {
            title,
            outcome,
            failed,
            glyph,
            mark,
            detail,
            heading,
            report: report.is_some(),
        }
    }

    /// A delivery stays at the point where it prompted the next reply. The
    /// one-line disclosure names its source or outcome; literal notice output
    /// and full reports are available on demand.
    pub(super) fn delivery_view(
        &self,
        item: &chat::Item,
        cached: &CachedItem,
        settings: markdown::Settings,
    ) -> Element<'static, Message> {
        let ItemContent::Delivery {
            kind,
            from,
            sender,
            summary,
            body,
        } = &item.content
        else {
            return self.prompt_view(item);
        };
        if step::is_compaction_notice(&item.content) {
            return self.compaction_divider_view(item, cached, settings);
        }
        let expanded = self.row_expanded(item);
        let notice = if *kind == chat::DeliveryKind::Notice {
            let Some(notice) = self
                .prepared_literal(item)
                .and_then(literal_content::Content::notice)
            else {
                return design::caption("Loading notice…").into();
            };
            Some(notice)
        } else {
            None
        };
        let stopped = self.stopped_turn_caption(item);
        let heading = if let Some(caption) = stopped {
            caption.to_owned()
        } else {
            notice.map_or_else(
                || self.delivery_heading(*kind, from, sender, summary, body),
                |notice| notice.summary.plain().to_string(),
            )
        };
        let (first, remainder) = heading
            .split_once(['\r', '\n'])
            .map_or((heading.as_str(), ""), |(first, rest)| {
                (first, rest.trim_start_matches(['\r', '\n']))
            });
        let monitor = delivery_monitor(*kind, summary);
        let has_body = delivery_has_body(notice, body, remainder);
        let DeliveryOutcome {
            title,
            outcome: _,
            failed,
            glyph,
            mark,
            detail,
            mut heading,
            report,
        } = self.delivery_outcome(
            *kind,
            monitor,
            stopped.is_some(),
            from,
            sender,
            first,
            &heading,
        );
        // An agent's report is told by its glyph and outcome, so its row
        // names the agent as every row of the timeline does, in the row's
        // own words, without the "Agent" and quotes the provider's heading
        // wraps it in.
        let headline = match report
            .then(|| delivery_report_name(title, &mut heading))
            .flatten()
        {
            Some(name) => disclosure::Headline::Line {
                kept: name.clone(),
                text: name,
            },
            // Open, the message itself is beneath its row.
            None => (stopped.is_none() && remainder.is_empty() && !expanded)
                .then(|| {
                    delivery_message_line(
                        *kind,
                        title,
                        summary,
                        body,
                        cached.message_preview.as_deref(),
                    )
                })
                .flatten()
                .unwrap_or_else(|| disclosure::Headline::Text(title.chars().take(1024).collect())),
        };
        let disclosure = delivery_opens(
            has_body,
            monitor,
            notice.is_some_and(|notice| notice.body.long),
        );
        // An agent's report counts the agent's time, as a step's row does.
        let elapsed = report
            .then(|| self.subagent(sender))
            .flatten()
            .and_then(|agent| agent_elapsed(agent, &self.shared_source_clock));
        let named = match elapsed.as_ref().and_then(disclosure::Elapsed::static_text) {
            Some(elapsed) => format!("{heading} · {elapsed}"),
            None => heading.clone(),
        };
        let trailing = disclosure::Trailing {
            detail,
            mark,
            elapsed,
        };
        let heading_row = disclosure::row_named(
            headline,
            if disclosure {
                format!(
                    "{} delivery details: {named}",
                    if expanded { "Hide" } else { "Show" }
                )
            } else {
                named
            },
            glyph,
            failed.then_some(chat::ToolStatus::Failed.into()),
            trailing,
            disclosure.then_some(expanded),
            disclosure.then(|| Action::Toggle(self.target, self.row_target(item))),
        );
        let heading_row = crate::interaction::tooltip(heading_row, heading.clone());
        let mut rows = Vec::new();
        if (expanded || monitor) && has_body {
            // The way into the session that sent it, as a sent message's
            // detail holds the way into whom it went to.
            if expanded && let Some(session) = delivery_sender_session(*kind, sender) {
                let name = if from.is_empty() {
                    session
                } else {
                    from.as_str()
                };
                rows.push(
                    widget::row::with_children([
                        widget::Space::new().width(Length::Fill).into(),
                        widget::button::link(format!(
                            "Open {}",
                            Self::short_description(
                                name,
                                super::super::coordination::OPEN_LABEL_CHARS
                            )
                        ))
                        .on_press(action(Action::OpenSession(session.to_owned())))
                        .into(),
                    ])
                    .align_y(Alignment::Center)
                    .width(Length::Fill)
                    .into(),
                );
            }
            if expanded && !remainder.is_empty() {
                rows.push(selectable_prose::plain(
                    remainder.to_owned(),
                    design::TEXT_CAPTION,
                    iced::Font::default(),
                    self.target,
                ));
            }
            if expanded && first.chars().nth(1024).is_some() {
                rows.push(selectable_prose::plain(
                    first.to_owned(),
                    design::TEXT_CAPTION,
                    iced::Font::default(),
                    self.target,
                ));
            }
            let detail = if notice.is_some() {
                literal_content::notice_body(self, item, cached, settings, None)
            } else {
                prose::view(cached, settings, self.target, self.find.as_deref())
            };
            rows.push(
                widget::container(detail)
                    .padding([0, step::GAP_M as u16])
                    .into(),
            );
        }
        // Like a step or a thought, a delivery that opens is a line of the
        // timeline until its detail is open. Open, or when it has nothing to
        // open, the whole message, its row included, carries the message's
        // actions beneath it, so hovering the row shows them.
        debug_assert_eq!(
            !rows.is_empty(),
            (expanded || monitor) && has_body,
            "delivery_actions mirrors the detail drawn here"
        );
        let body: Element<'static, Message> = if !delivery_actions(
            has_body,
            monitor,
            notice.is_some_and(|notice| notice.body.long),
            expanded,
        ) {
            step::expanded_row_container(heading_row, false)
        } else {
            let show_surface = expanded && has_body;
            let mut column_rows = vec![heading_row];
            if show_surface {
                column_rows.push(step::hairline_divider());
                column_rows.push(
                    widget::container(
                        widget::column::with_children(rows)
                            .spacing(step::GAP_XS)
                            .width(Length::Fill),
                    )
                    .padding(iced::Padding::from([step::GAP_S, 0.0]).bottom(step::GAP_M))
                    .width(Length::Fill)
                    .into(),
                );
            } else {
                column_rows.extend(rows);
            }
            step::expanded_row_container(
                message_actions(
                    widget::column::with_children(column_rows).into(),
                    self.message_copy(item),
                    Alignment::Start,
                    self.row_copy_note_shown(item),
                ),
                show_surface,
            )
        };
        widget::container(body)
            .max_width(design::READABLE_MEASURE)
            .width(Length::Fill)
            .into()
    }

    /// Whether a delivered message draws its actions, and so reserves the
    /// room for them beneath it: while its detail is shown, or always when
    /// it has no detail to open, as a message does.
    pub(super) fn delivery_carries_actions(&self, item: &chat::Item) -> bool {
        let ItemContent::Delivery {
            kind,
            from,
            sender,
            summary,
            body,
        } = &item.content
        else {
            return false;
        };
        let monitor = delivery_monitor(*kind, summary);
        let (has_body, long) = if *kind == chat::DeliveryKind::Notice {
            // Drawn as loading, without actions, until it is prepared.
            let Some(notice) = self
                .prepared_literal(item)
                .and_then(literal_content::Content::notice)
            else {
                return false;
            };
            (delivery_has_body(Some(notice), body, ""), notice.body.long)
        } else {
            let heading = self.delivery_heading(*kind, from, sender, summary, body);
            let remainder = heading
                .split_once(['\r', '\n'])
                .map_or("", |(_, rest)| rest.trim_start_matches(['\r', '\n']));
            (delivery_has_body(None, body, remainder), false)
        };
        delivery_actions(has_body, monitor, long, self.row_expanded(item))
    }

    pub(super) fn kept_child_prose<'a>(
        &'a self,
        index: usize,
        item: &'a chat::Item,
        cached: &'a CachedItem,
        revision: u64,
        settings: markdown::Settings,
    ) -> Element<'a, Message> {
        use std::hash::{Hash, Hasher};
        let mut fingerprint = crate::fingerprint::hasher();
        revision.hash(&mut fingerprint);
        prose::inks(&settings.style).hash(&mut fingerprint);
        self.message_copy_source(item)
            .map(|source| (source.cache, source.token, source.revision, source.bytes))
            .hash(&mut fingerprint);
        retained::kept(fingerprint.finish(), move || {
            self.text_view(index, item, cached, turn::slot_of(item), settings)
        })
    }

    /// A text item in its slot, as an element that owns what it draws.
    /// `index` is the item's place in the transcript it is drawn from.
    pub(super) fn text_view(
        &self,
        index: usize,
        item: &chat::Item,
        cached: &CachedItem,
        slot: turn::Slot,
        settings: markdown::Settings,
    ) -> Element<'static, Message> {
        #[cfg(test)]
        TEXT_VIEWS.with(|built| built.set(built.get() + 1));
        let target = self.target;
        let prose_actions = |body| {
            let (body, alignment) = if self.prose_continues(index, slot) {
                // Keep the same text measure even when a short fragment or
                // a copy status needs less or more room than its body.
                (
                    widget::container(body).width(Length::Fill).into(),
                    Alignment::End,
                )
            } else {
                (body, Alignment::Start)
            };
            // Hovering reveals the copy and timestamp overlay cleanly without
            // keeping a persistent always-on copy icon or reserving dead air.
            message_actions(
                body,
                self.message_copy(item),
                alignment,
                self.row_copy_note_shown(item),
            )
        };
        if slot == turn::Slot::Commentary {
            // Notes written between steps are the agent speaking to the
            // reader, as its answer is, so they keep the answer's ink; it is
            // the timeline of what it did around them that recedes.
            return widget::container(prose_actions(prose::view(
                cached,
                settings,
                self.target,
                self.find.as_deref(),
            )))
            .max_width(design::READABLE_MEASURE)
            .width(Length::Fill)
            .into();
        }
        if slot == turn::Slot::Thinking {
            let (items, busy, finished_at) = self
                .selected_subagent
                .as_ref()
                .and_then(|id| self.snapshot.subagents.iter().find(|agent| &agent.id == id))
                .map_or(
                    (
                        self.snapshot.items.as_slice(),
                        self.snapshot.busy && !self.snapshot.has_later,
                        self.snapshot
                            .finished_at
                            .filter(|_| !self.snapshot.has_later),
                    ),
                    |agent| (agent.items.as_slice(), agent.is_running(), None),
                );
            debug_assert!(
                items.get(index).is_none_or(|at| at.id == item.id),
                "a thought is drawn at its own position in its stream"
            );
            let finished = reasoning_finished(items, busy, index);
            let preview = cached.reasoning.as_ref();
            let has_text = preview.is_some_and(|preview| !preview.first.is_empty());
            let expanded = has_text && self.row_expanded(item);
            let mut elapsed = reasoning_elapsed(items, index, finished, finished_at);
            // A closed row names the thought by its text. An open one shows
            // that text beneath, once, so its header names it as a row with
            // nothing to read does.
            let label = if has_text && !expanded {
                let preview = preview.expect("reasoning text has a prepared preview");
                if finished {
                    &preview.first
                } else {
                    &preview.latest
                }
                .clone()
            } else if finished {
                // With no text to name it, the duration completes the
                // sentence rather than standing apart from it.
                match elapsed.take() {
                    Some(elapsed) => format!("Thought for {elapsed}"),
                    None => "Thought process".to_owned(),
                }
            } else {
                "Thinking".to_owned()
            };
            // Open or closed, the row's name says what the thought is about.
            let topic = preview.filter(|_| has_text).map(|preview| {
                if finished {
                    &preview.first
                } else {
                    &preview.latest
                }
            });
            let name = format!("Reasoning: {}", topic.unwrap_or(&label));
            let header = disclosure::row(
                label,
                name,
                Icon::Reasoning,
                (!finished).then_some(chat::ToolStatus::Running.into()),
                elapsed.map(disclosure::Elapsed::Static),
                has_text.then_some(expanded),
                has_text.then(|| Action::Toggle(target, self.row_target(item))),
            );
            let mut rows = vec![header];
            if expanded {
                rows.push(step::hairline_divider());
                rows.push(
                    widget::container(message_actions(
                        prose::view(cached, settings, target, self.find.as_deref()),
                        self.message_copy(item),
                        Alignment::Start,
                        self.row_copy_note_shown(item),
                    ))
                    .padding(iced::Padding::from([step::GAP_S, step::GAP_M]).bottom(step::GAP_M))
                    .max_width(design::READABLE_MEASURE)
                    .into(),
                );
            }
            let message = widget::container(widget::column::with_children(rows))
                .width(Length::Fill)
                .class(cosmic::theme::Container::custom(move |theme| {
                    widget::container::Style {
                        background: expanded.then(|| design::raised(theme).into()),
                        text_color: Some(design::timeline_color(theme)),
                        border: if expanded {
                            iced::Border {
                                color: design::hairline(theme),
                                width: design::BORDER_WIDTH,
                                radius: design::RADIUS_M.into(),
                            }
                        } else {
                            iced::Border::default()
                        },
                        ..Default::default()
                    }
                }))
                .into();
            return message;
        }
        // The answer is bare prose on the pane's own surface. Wrapping it in
        // a panel would put a frame around the one thing the reader came for,
        // and would make it look like just another block.
        widget::container(prose_actions(prose::view(
            cached,
            settings,
            self.target,
            self.find.as_deref(),
        )))
        .max_width(design::READABLE_MEASURE)
        .width(Length::Fill)
        .into()
    }
}
