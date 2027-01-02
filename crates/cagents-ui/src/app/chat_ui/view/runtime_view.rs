use super::*;

/// The row each item of a window starts at. History counts a long message
/// once, where the window has a row for each of its parts; the first row
/// stands for its item even when it is a later part.
fn item_rows(rows: &[Arc<chat::Item>]) -> impl Iterator<Item = usize> + '_ {
    // The item the rows so far belong to; a part of it continues it.
    let mut current = None;
    rows.iter().enumerate().filter_map(move |(row, item)| {
        let part = chat::TranscriptPart::parse(&item.id);
        if part.as_ref().is_some_and(|part| current == Some(part.item)) {
            return None;
        }
        current = Some(part.map_or(item.id.as_str(), |part| part.item));
        Some(row)
    })
}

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
        let page = self.page_left_to_reader()?;
        let scroll = self.parent_scroll();
        if self.selected_subagent.is_some() || !scroll.shows_space(page) {
            return None;
        }
        let history = self.snapshot.history;
        let beside = match page {
            Page::Earlier => history.before.checked_sub(1),
            Page::Newer | Page::Latest => Some(history.before + self.window_items().count() as u64),
        };
        scroll
            .unfetched_target(history)
            .or_else(|| self.history_index(scroll))
            .or(beside.map(|index| Sought::Cached { index, at: 0.0 }))
    }

    /// Why history that did not come can't be asked for again: the chat ended
    /// or was paused without it. Once a message resumes the chat, it can.
    pub(in crate::app::chat_ui) fn history_kept_back(&self) -> Option<&str> {
        let failure = self.page_failure().filter(|failure| {
            failure.not_kept() && (self.snapshot.exited || self.snapshot.provider_parked)
        })?;
        failure.reason.as_deref()
    }

    pub(in crate::app::chat_ui) fn can_retry_history_seek(&self) -> bool {
        self.can_page()
            && self.queued.is_none()
            && self.commands.is_idle()
            && self.paging().is_none()
    }

    /// The loaded item the reader asked to land on in history that was not
    /// loaded, once the window holds it.
    pub(in crate::app::chat_ui) fn landing_item(&self) -> Option<&str> {
        let row = self.landing_row(&self.snapshot)?;
        Some(self.snapshot.items[row].id.as_str())
    }

    /// The message the agent has said last, once it is drawn and while
    /// nothing follows it: neither more work nor a message to the agent. One
    /// said in several parts is named by its first.
    pub(in crate::app::chat_ui) fn newest_answer(&self) -> Option<&str> {
        let turn = self.turns.last()?;
        let worked = turn.steps.iter().map(|placed| placed.index).max();
        let said = turn.prose.last().filter(|placed| {
            placed.slot == turn::Slot::Prose && worked.is_none_or(|worked| placed.index > worked)
        })?;
        let mut first = said.index;
        while first > 0 && self.prose_layout.continuations.contains_key(&first) {
            first -= 1;
        }
        let item = self.snapshot.items.get(first)?;
        let drawn = self
            .cache
            .get(row_cache_key(&self.parent_cache_keys, item))
            .is_some_and(|cached| !cached.placeholder);
        (drawn && matches!(item.content, ItemContent::Text { .. })).then_some(item.id.as_str())
    }

    /// The row of `snapshot` that [`Self::landing_item`] is once it is shown.
    fn landing_row(&self, snapshot: &Snapshot) -> Option<usize> {
        let index = self.scroll_memory.landing()?;
        let offset = index.checked_sub(snapshot.history.before)?;
        item_rows(&snapshot.items).nth(usize::try_from(offset).ok()?)
    }

    /// The rows of `snapshot` around the item the reader is waiting to land
    /// on, which they see first: a few above it and about a screen below.
    pub(in crate::app::chat_ui) fn landing_rows(
        &self,
        snapshot: &Snapshot,
    ) -> Option<HashSet<String>> {
        const ABOVE: usize = 8;
        const BELOW: usize = 16;
        let row = self.landing_row(snapshot)?;
        let rows = row.saturating_sub(ABOVE)..(row + BELOW).min(snapshot.items.len());
        let items = &snapshot.items[rows];
        Some(items.iter().map(|item| item.id.clone()).collect())
    }

    /// The row the conversation's item at `index` starts at, if the window of
    /// `snapshot` holds it.
    pub(in crate::app::chat_ui) fn window_row(snapshot: &Snapshot, index: u64) -> Option<usize> {
        let offset = index.checked_sub(snapshot.history.before)?;
        item_rows(&snapshot.items).nth(usize::try_from(offset).ok()?)
    }

    /// The row each of the window's items starts at; see [`item_rows`].
    pub(in crate::app::chat_ui) fn window_items(&self) -> impl Iterator<Item = usize> + '_ {
        item_rows(&self.snapshot.items)
    }

    pub(in crate::app::chat_ui) fn document_link_origin(&self) -> Option<PathBuf> {
        self.selected_subagent
            .is_none()
            .then(|| self.session.launch.recipe.working_directory.join(".chat"))
    }

    // Provider descriptions can contain a whole prompt. Keep status controls
    // compact while the full transcript remains available on selection.
    pub(in crate::app) fn short_description(raw: &str, limit: usize) -> String {
        let mut chars = raw.chars();
        let text: String = chars.by_ref().take(limit).collect();
        if chars.next().is_some() {
            format!("{}…", text.trim_end())
        } else {
            text
        }
    }

    /// The most of one line of words a row or bar carries to draw: more than
    /// any has the room to show, so its fade ends the words, not a cut.
    pub(in crate::app) const SHOWN_CHARS: usize = 240;

    /// `raw` as a row or bar that fades draws it: whole, or as much as
    /// [`Self::SHOWN_CHARS`] bounds.
    pub(in crate::app) fn shown_whole(raw: &str) -> String {
        raw.chars().take(Self::SHOWN_CHARS).collect()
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
            0 => format!("{WAITING_ON}{}", Self::shown_whole(first.trim())),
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

    /// The model a child runs on, by its human name where known. An unreported
    /// model is left out rather than said to be missing; the provider is the
    /// conversation's own, so it goes unsaid.
    pub(super) fn child_model(&self, agent: &chat::Subagent) -> Option<String> {
        agent
            .model
            .as_deref()
            .map(str::trim)
            .filter(|model| !model.is_empty())
            .map(|model| {
                let named = self.model_display_name(self.session.launch.provider, model);
                format!("Model: {}", Self::short_description(&named, 80))
            })
    }

    /// What goes with a child's state: what it is doing or waits for, the
    /// start of its report, or why it failed.
    ///
    /// A blocked or failed child's provider error keeps its raw diagnostic
    /// for copying; this says what it means. A finished child's detail is its
    /// own report, whose prose may merely mention such words.
    pub(in crate::app::chat_ui) fn child_detail(&self, agent: &chat::Subagent) -> Option<String> {
        let detail = agent.detail.trim();
        if detail.is_empty() || agent.unloaded().is_some() {
            return None;
        }
        let may_be_error = agent.waiting
            || agent.status == chat::ToolStatus::Failed
            || self.child_error(agent).is_some();
        let provider = self.session.launch.provider;
        Some(
            if may_be_error && chat::failure::Failure::parse(provider, detail).is_some() {
                self.child_failure_words(agent, detail)
            } else {
                Self::short_description(detail, 120)
            },
        )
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
        if let Some(model) = self.child_model(agent) {
            identity.push_str(" · ");
            identity.push_str(&model);
        }
        if let Some(detail) = self.child_detail(agent) {
            identity.push_str(" · ");
            identity.push_str(&detail);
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
        // The tip lists every failure whole; a screen reader, which the name
        // tells how many there are, hears the start of the first.
        let detail = Self::short_description(
            &reasoning::one_line(&failed[0].detail),
            FAILURE_SPOKEN_CHARS,
        );
        let spoken = if failed.len() == 1 {
            detail
        } else {
            let task = Self::agent_failure_task(failed[0]);
            let task = Self::short_description(&task, FAILURE_SPOKEN_CHARS);
            if detail.is_empty() {
                format!("First: {task}")
            } else {
                format!("First: {task}: {detail}")
            }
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
        // With no error to tell, the tip is only the task the name gives.
        let button = if spoken.is_empty() {
            button
        } else {
            button.description(spoken)
        };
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
            || (self.disconnected && !self.reconnects_quietly())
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
                    let glyph =
                        if chat::failure::Failure::parse(self.session.launch.provider, error)
                            .is_some_and(|failure| {
                                failure.kind == chat::failure::FailureKind::AccountLimit
                            })
                        {
                            Icon::UsageLimit
                        } else {
                            Icon::AgentWorking
                        };
                    (glyph, self.child_failure_words(agent, error))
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
            // Commands go on in the background, with the turn open for them
            // or beside the finished stamp, which alone would read as all
            // being done.
            Some(Icon::AgentBackground) => Some((Icon::AgentBackground, label)),
            // A recent failed task stays actionable even after the lead finishes.
            Some(Icon::Error) if children.failed > 0 => Some((Icon::Error, label)),
            // Nothing is asked of the reader, but the finished stamp alone
            // would read as everything being done.
            _ if children.on_background_work > 0 => Some((Icon::AgentBackground, label)),
            // The turn's own failure is told by its notice.
            Some(Icon::Error | Icon::UsageLimit) => self
                .status_background()
                .map(|background| (Icon::AgentBackground, background)),
            _ => None,
        }
    }

    /// Whether the newest row of the shown transcript shows, with a spinner
    /// of its own, the work under way: a thought still streaming, or a step
    /// still running. The transcript shows one activity indicator, and it
    /// belongs there; otherwise the closing line carries it. A coordination
    /// card states its own runs in words, so the closing line spins for it, as
    /// it does for a command being written that has no row yet.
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
                    && !self.turns.last().is_some_and(|turn| turn.writing)
                    && snapshot
                        .items
                        .last()
                        .is_some_and(|item| Self::row_live(&self.cache, item, true))
            }
        }
    }

    /// What a row of the conversation says the agent waits on the person for:
    /// the step an approval is about, or the newest one.
    pub(super) fn wait_on_a_row(&self) -> Option<crate::sidebar::AttentionState> {
        self.wait_on_newest_row().or_else(|| {
            (!self.steps_asked_about().is_empty())
                .then_some(crate::sidebar::AttentionState::Approval)
        })
    }

    /// What the agent waits on the person for, where the newest row is the
    /// call that asks for it. That row says so, in place of its spinner, and
    /// the closing line leaves it to it: with the request itself above the
    /// composer, the conversation says once that it waits. A plan's own row
    /// says it already; no other coordination card does.
    pub(in crate::app::chat_ui) fn wait_on_newest_row(
        &self,
    ) -> Option<crate::sidebar::AttentionState> {
        let snapshot = &self.snapshot;
        if snapshot.requests.is_empty() || snapshot.has_later {
            return None;
        }
        let newest = snapshot
            .items
            .last()
            .filter(|item| item.content.status() == Some(chat::ToolStatus::Running))?;
        let state = self
            .lead_status(false)
            .0
            .and_then(crate::sidebar::AttentionState::of_glyph)
            .filter(|state| state.waits_on_user())?;
        let says = match self
            .cache
            .get(&newest.id)
            .and_then(|cached| cached.coordination.as_deref())
            .filter(|coordinated| coordinated.is_card())
        {
            // One of several may be asked about, and which isn't known here.
            None => {
                state != crate::sidebar::AttentionState::Approval || self.asks_for_only_running()
            }
            Some(card) => {
                state == crate::sidebar::AttentionState::Plan
                    && card.only().is_some_and(|step| {
                        matches!(step.reading.kind, chat::coordination::Kind::Plan(_))
                    })
            }
        };
        says.then_some(state)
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
                .on_press_maybe(
                    self.reaches_history()
                        .then(|| action(Action::JumpToLatest(target))),
                ),
            )
            .width(Length::Fill)
            .height(Length::Fill)
            .padding(iced::Padding::ZERO.bottom(LATEST_JUMP_GAP))
            .align_x(iced::alignment::Horizontal::Center)
            .align_y(iced::alignment::Vertical::Bottom)
            .into(),
        )
    }

    /// What a screen reader is told of the transcript as it changes. It has a
    /// place of its own: a row of the transcript would say it again each time
    /// it came back in view.
    fn said_of_transcript<'a>(
        &self,
        sign_in: Option<(auth_recovery::SignIn, String)>,
    ) -> Element<'a, Message> {
        let card = self.target.card;
        let (endings, ending) = self.said_ending(sign_in);
        let (arrivals, message) = &self.own_message_said;
        let said = [
            ("chat-find-said".to_owned(), self.find_said()),
            // One of its own for each, as two can have the same words.
            (format!("chat-ending-said-{endings}"), ending),
            (format!("chat-own-message-said-{arrivals}"), message.clone()),
        ];
        widget::column::with_children(
            said.into_iter()
                .map(|(id, words)| crate::interaction::said(card_control_id(card, &id), words)),
        )
        .into()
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
    /// beside its counting time. The strip that holds a step waiting on the
    /// person says that instead.
    pub(in crate::app::chat_ui) fn strip_status(
        &self,
        turn: &turn::Turn,
    ) -> Option<disclosure::Status> {
        let status = turn.glyph();
        if status != Some(chat::ToolStatus::Running.into()) {
            return status;
        }
        let snapshot = &self.snapshot;
        if turn
            .steps
            .last()
            .is_some_and(|step| step.index + 1 == snapshot.items.len())
            && let Some(wait) = self.wait_on_newest_row()
        {
            return Some(disclosure::Status::Waiting(wait));
        }
        let asked = self.steps_asked_about();
        if !asked.is_empty()
            && turn.steps.iter().any(|step| {
                snapshot
                    .items
                    .get(step.index)
                    .is_some_and(|item| asked.contains(&item.id))
            })
        {
            return Some(disclosure::Status::Waiting(
                crate::sidebar::AttentionState::Approval,
            ));
        }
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
    /// other turn-state row. The same holds for a row that says the agent waits
    /// on the person; see [`Self::wait_on_a_row`].
    pub(super) fn closing_line(
        &self,
        glyph: Icon,
        label: String,
        failure: bool,
        selected: Option<&chat::Subagent>,
    ) -> Option<(TurnStateGlyph, String)> {
        // What `label` says beyond `said`, where it opens with that.
        let beyond = |said: &str| -> Option<&str> {
            let rest = label.strip_prefix(said)?;
            if rest.is_empty() {
                Some(rest)
            } else {
                rest.strip_prefix(" · ")
            }
        };
        if selected.is_none()
            && let Some(rest) = self
                .wait_on_a_row()
                .and_then(|wait| beyond(wait.look().label))
        {
            if rest.is_empty() && !failure {
                return None;
            }
            let lead = if self.status_children().waiting > 0 {
                TurnStateGlyph::Icon(Icon::AgentWaiting)
            } else {
                TurnStateGlyph::WorkingDot
            };
            return Some((lead, rest.to_owned()));
        }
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
                && !self.snapshot.waits_on_background_work()
                && !chat::is_trying_again(&self.snapshot.detail)
                && !self.snapshot.detail.is_empty() =>
            {
                Some(self.snapshot.detail.as_str())
            }
            _ => None,
        };
        let rest = beyond(plain)
            .or_else(|| generic_detail.and_then(beyond))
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
        let elapsed = selected
            .is_none()
            .then(|| self.closing_elapsed(shown))
            .flatten();
        let row = activity_row(shown, words, elapsed, failure);
        Some(if named {
            crate::ui_controls::labelled(row, label)
        } else {
            row
        })
    }

    /// How long the turn under way has taken, for a closing line that alone
    /// says it is: where a step or a thought does, its own row counts.
    pub(super) fn closing_elapsed(&self, shown: TurnStateGlyph) -> Option<disclosure::Elapsed> {
        if shown != TurnStateGlyph::Spinner
            || !self.snapshot.busy
            || self.snapshot.has_later
            || self.stopping_turn()
        {
            return None;
        }
        self.turn_began
            .map(|start_ms| disclosure::Elapsed::live(start_ms, self.shared_source_clock()))
    }

    /// The settled turn-state row closing an idle transcript (e.g.
    /// `"Finished 10 min ago"`), rendered one row below the final message at
    /// normal transcript font size with its outcome icon in the 14px leading
    /// slot. While the chat runs again by itself, its `"runs again at …"`
    /// words stand inline as a quiet control opening the inspector's Scheduled
    /// section. Hovering the row reveals Copy when the turn ended on an
    /// assistant answer.
    pub(in crate::app::chat_ui) fn settled_turn_row(
        &self,
        caption: String,
        full: String,
        again: Option<String>,
    ) -> Element<'static, Message> {
        let icon = if self.finished_stamp.is_some() {
            self.closing_outcome().icon()
        } else {
            Icon::History
        };
        let base = turn_state_row(
            TurnStateGlyph::Icon(icon),
            caption,
            Some(full),
            None,
            again.map(|words| self.closing_schedule_control(words)),
        );
        if let Some(item) = self.closing_answer().and_then(|answer_id| {
            self.snapshot
                .items
                .iter()
                .rev()
                .find(|item| item.id == answer_id)
        }) {
            let mut controls = Vec::new();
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
            // The answer's own copy footer directly above already shows
            // "Copied", so omit the duplicate "Copied" word here while keeping
            // the check icon pinned and always surfacing refusal explanations
            // in case the answer itself is scrolled out of view.
            if matches!(state, super::super::text_copy::CopyState::Refused(_))
                && let Some(said) = state.said()
            {
                controls.push(said);
            }
            controls.push(small_icon(
                state.icon(),
                state.label("Copy this message"),
                copy_action,
            ));
            let telling = state.is_telling();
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
            return super::super::hover::over_pinned(base, trailing, telling);
        }
        base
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

    fn followups_send_now(&self) -> bool {
        self.followups_wait_for_reader()
            || (!self.update_holds && self.followups_wait_for_access(&self.snapshot).is_some())
            || self.send_now_skips_usage()
    }

    /// How many waiting messages Send now would hand to the running turn:
    /// those the provider holds, where it can take them early, and not on
    /// their way back to the composer. Messages this app still holds, such
    /// as follow-ups for a provider without a queue, cannot go early, unless
    /// no turn runs and they wait for the reader, or for usage.
    pub(in crate::app::chat_ui) fn send_now_count(&self) -> usize {
        let held = if self.followups_send_now() {
            self.followups
                .iter()
                .filter(|followup| !self.followup_sending(followup.id))
                .count()
        } else {
            0
        };
        if !self.snapshot.queue_can_go_early() {
            return held;
        }
        held + self.provider_waiting().count()
    }

    /// The messages the provider holds that have yet to go anywhere: neither
    /// with the agent nor on their way back to the composer.
    fn provider_waiting(&self) -> impl Iterator<Item = &chat::QueuedMessage> {
        self.snapshot.queued_messages.iter().filter(|queued| {
            !self.queue_taken_back(&queued.id)
                && !self.is_recalling(&queued.id)
                && queued.delivery != chat::QueueDelivery::WithAgent
        })
    }

    /// What becomes of what the provider holds once the turn being stopped
    /// has, while one is. A stop leaves the queue to the reader, whom the
    /// provider then says it holds it for; written since, it goes by itself.
    pub(super) fn queue_after_stop(&self) -> Option<QueueTiming> {
        self.snapshot.stopping().then(|| {
            if self.snapshot.capabilities.queue_holds {
                QueueTiming::HeldByStop
            } else {
                QueueTiming::AfterStop
            }
        })
    }

    /// [`Self::queue_after_stop`] for what this window holds.
    pub(super) fn followups_after_stop(&self) -> Option<QueueTiming> {
        self.snapshot.stopping().then(|| {
            if self.followups_go_after(&self.snapshot) {
                QueueTiming::AfterStop
            } else {
                QueueTiming::HeldByStop
            }
        })
    }

    /// Whether all that is queued is held here until the conversation's
    /// account has usage, which Send now doesn't wait for.
    pub(in crate::app::chat_ui) fn send_now_skips_usage(&self) -> bool {
        !self.update_holds
            && !self.followups_wait_for_reader()
            && self.snapshot.queued_messages.is_empty()
            && self.reported_account_limit()
            && self.followups_wait_for_usage(&self.snapshot)
    }

    /// Whether what is queued waits for the reader, as a stop or a refusal
    /// leaves it: no turn is running to send it when it ends.
    pub(in crate::app::chat_ui) fn queue_held(&self) -> bool {
        (self.snapshot.capabilities.queue_holds
            || self.followups_wait_for_reader()
            || (!self.update_holds && self.followups_wait_for_access(&self.snapshot).is_some()))
            && !self.snapshot.busy
            && !self.send_now_skips_usage()
            && self.send_now_count() > 0
    }

    /// Whether the turn takes no message, as Antigravity's doesn't, until a
    /// question or approval shown in the chat is answered.
    pub(super) fn waits_for_answer_above(&self) -> bool {
        self.waits_for_answer() && !self.snapshot.requests.is_empty()
    }

    /// Whether Antigravity says it waits for an answer, with nothing in the
    /// chat to give it to.
    pub(super) fn waits_for_unshown_answer(&self) -> bool {
        self.waits_for_answer() && self.snapshot.requests.is_empty()
    }

    fn waits_for_answer(&self) -> bool {
        self.session.launch.provider == Provider::Antigravity
            && self.snapshot.busy
            && self.snapshot.waiting
            && !self.snapshot.capabilities.steer
            && !self.snapshot.stopping()
            && !self.disconnected
            && !self.provider_stopped()
    }

    /// Whether Send now can be asked for this moment: one already on its way
    /// is not asked for twice, one Claude declined is not asked again until
    /// the queue changes, and a turn being stopped takes nothing until it
    /// has.
    pub(in crate::app::chat_ui) fn can_send_now(&self) -> bool {
        self.send_now_offered() && (self.snapshot.send_now_askable() || self.followups_send_now())
    }

    /// Whether the conversation can take what is queued at all: it is
    /// connected, running and writable, and has something to send.
    pub(super) fn send_now_offered(&self) -> bool {
        self.send_now_count() > 0
            && !self.disconnected
            && (!self.provider_stopped() || self.can_send_after_idle_resume())
            && self.snapshot.read_only_reason.is_none()
    }

    pub(in crate::app::chat_ui) fn provider_compacting(&self) -> bool {
        self.snapshot.compacting && self.connected() && !self.provider_stopped()
    }

    pub(super) fn waiting_for_compaction(&self) -> bool {
        self.provider_compacting() && !self.snapshot.stopping()
    }

    /// Whether `next` has given up waiting for the provider to say what became
    /// of a Send now, or did before: the turn goes on, without a failure of its
    /// own to report, and every message there was still waits.
    pub(in crate::app::chat_ui) fn leaves_send_now_unanswered(&self, next: &Snapshot) -> bool {
        let shown = &*self.snapshot;
        (self.send_now_unanswered || shown.send_now == Some(chat::SendNow::Requested))
            && next.send_now.is_none()
            && next.busy
            && next.turn_generation == shown.turn_generation
            && next.error == shown.error
            && shown.queued_messages.iter().all(|waiting| {
                next.queued_messages
                    .iter()
                    .any(|queued| queued.id == waiting.id)
            })
    }

    /// How a Send now asked for stands, while something is left for it to
    /// send.
    pub(super) fn send_now_standing(&self) -> Option<chat::SendNow> {
        self.snapshot.send_now.filter(|_| self.send_now_count() > 0)
    }

    /// The queue's heading: how many wait, and how a Send now stands.
    ///
    /// Send now is gone while one is under way, so the heading says when the
    /// messages go in its place. Once the provider has said that the turn
    /// takes them in without being stopped, they go at its next step, which
    /// may be a while: a turn compacting the conversation takes nothing until
    /// it has finished, which the heading says when the provider reports it. A
    /// stop under way comes first, since it decides what happens to them.
    pub(in crate::app::chat_ui) fn queue_title(&self, count: usize) -> String {
        match self.queue_heading() {
            (label, Some(status)) => format!("{label} · {count} · {status}"),
            (label, None) => format!("{label} · {count}"),
        }
    }

    /// [`Self::queue_title`] in its parts: the queue label, and what is
    /// happening to the queued messages, if anything.
    pub(in crate::app::chat_ui) fn queue_heading(&self) -> (&'static str, Option<String>) {
        let send_now = self.send_now_count();
        let provider = self.session.launch.provider.label();
        let queued = |status: &str| ("Queued", Some(status.to_owned()));
        let after_stop = if self.provider_waiting().next().is_some() {
            self.queue_after_stop()
        } else if !self.followups.is_empty() && !self.update_holds {
            self.followups_after_stop()
        } else {
            None
        };
        let access_wait = if self.followups_wait_for_reader() {
            None
        } else {
            self.followups_wait_for_access(&self.snapshot)
                .filter(|&kind| self.access_wait_recovers_automatically(kind))
        };
        match self.snapshot.send_now {
            _ if self.holds_until_connected() => {
                ("Queued", Some(format!("goes once {provider} connects")))
            }
            _ if after_stop == Some(QueueTiming::HeldByStop) => {
                queued("waits for you after the stop")
            }
            _ if after_stop.is_some() => queued("goes after the stop"),
            Some(standing)
                if standing.in_flight() && self.waiting_for_compaction() && send_now > 0 =>
            {
                queued("waiting for compaction")
            }
            Some(_) if send_now > 0 && self.send_now_overdue() => {
                ("Queued", Some(self.overdue_words()))
            }
            Some(chat::SendNow::Requested) if send_now > 0 => queued("sending now…"),
            Some(chat::SendNow::Delivering) if send_now > 0 => {
                ("Queued", Some(format!("goes in at {provider}'s next step")))
            }
            Some(chat::SendNow::Stopped) if send_now > 0 => queued("reply cut short, sending now…"),
            Some(chat::SendNow::Declined) if send_now > 0 => queued("couldn't send early"),
            None if self.send_now_unanswered && self.can_send_now() => {
                queued("not taken yet, try again")
            }
            _ if self.update_holds && !self.followups.is_empty() => queued("held for the update"),
            _ if self.waits_for_answer_above() => queued("waiting for your answer above"),
            _ if access_wait == Some(chat::failure::FailureKind::Authentication) => {
                queued("waiting for sign-in")
            }
            _ if access_wait == Some(chat::failure::FailureKind::NoAllowance) => {
                queued("waiting for usage")
            }
            _ if self.queue_held() => queued("waiting for you"),
            // Restored after an update, they may have gone already.
            _ if self.checks_restored_prompts() => queued("checking what was sent"),
            _ if self.provider_stopped()
                && !self.silently_parked()
                && !self.goes_on_after_limit()
                && !self.followups.is_empty() =>
            {
                self.waits_to_come_back()
            }
            _ if self.followups_wait_for_usage(&self.snapshot)
                || self.goes_on_after_limit() && !self.followups.is_empty() =>
            {
                queued("waiting for usage")
            }
            _ if self.provider_stopped() && !self.followups.is_empty() => self.waits_to_come_back(),
            _ => ("Queued", None),
        }
    }

    /// What waits here for a chat whose agent has ended.
    fn waits_to_come_back(&self) -> (&'static str, Option<String>) {
        let waits = if self.returns_on_send() {
            "goes with your next message"
        } else {
            "waiting for this chat to be back"
        };
        ("Queued", Some(waits.to_owned()))
    }

    /// Why what is queued can't be sent now, while Send now is under way, was
    /// declined, or waits for a stop to finish: the queue then says how that
    /// stands in place of the control.
    pub(in crate::app::chat_ui) fn send_now_waits(&self) -> Option<Cow<'static, str>> {
        let count = self.send_now_count();
        if count == 0 {
            return None;
        }
        let one = count == 1;
        let (it, they) = if one {
            ("it", "it waits")
        } else {
            ("them", "they wait")
        };
        let provider = self.session.launch.provider.label();
        Some(match self.snapshot.send_now {
            _ if self.queue_after_stop() == Some(QueueTiming::HeldByStop) => format!(
                "{provider} is stopping this turn. {} with your next message, even one you \
                 write now, or with Send now once it has stopped.",
                if one { "It goes" } else { "They go" }
            )
            .into(),
            _ if self.snapshot.stopping() => format!(
                "{provider} is stopping this turn; {} once it has stopped.",
                if one { "it goes" } else { "they go" }
            )
            .into(),
            Some(standing) if standing.in_flight() && self.waiting_for_compaction() => format!(
                "{} for {provider} to finish compacting the chat.",
                if one { "It waits" } else { "They wait" }
            )
            .into(),
            Some(chat::SendNow::Declined) => format!(
                "{provider} couldn't take {it} early, so {they} in the queue. You can try again \
                 once the queue changes."
            )
            .into(),
            Some(_) if self.send_now_overdue() => self.overdue_reason(one).into(),
            Some(chat::SendNow::Requested) => format!("Asking {provider} to take {it} now…").into(),
            Some(chat::SendNow::Delivering) => format!(
                "{} in at {provider}'s next step, which can wait for work already under way, \
                 such as compacting the chat.",
                if one { "It goes" } else { "They go" }
            )
            .into(),
            Some(chat::SendNow::Stopped) => format!(
                "{provider} cut its reply short; {} the next turn.",
                if one { "it starts" } else { "they start" }
            )
            .into(),
            None => return None,
        })
    }

    /// Why `Send {count} now` names fewer messages than the `listed` rows in
    /// the queue heading, when it does.
    fn send_now_excluded_note(&self, count: usize, listed: usize) -> Option<String> {
        let rest = listed.checked_sub(count).filter(|&rest| rest > 0)?;
        let provider = self.session.launch.provider.label();
        let held_followups = if self.followups_send_now() {
            0
        } else {
            self.followups
                .iter()
                .filter(|followup| !self.followup_sending(followup.id))
                .count()
        };
        let others = self.waiting_work.rows().len();
        let with_agent = self
            .snapshot
            .queued_messages
            .iter()
            .filter(|queued| {
                !self.queue_taken_back(&queued.id)
                    && !self.is_recalling(&queued.id)
                    && queued.delivery == chat::QueueDelivery::WithAgent
            })
            .count();
        let recalling = self
            .snapshot
            .queued_messages
            .iter()
            .filter(|queued| !self.queue_taken_back(&queued.id) && self.is_recalling(&queued.id))
            .count();
        let leaving = self
            .commands
            .unsent()
            .filter(|outgoing| !outgoing.in_transcript())
            .count()
            + self
                .followups
                .iter()
                .filter(|followup| self.followup_sending(followup.id))
                .count();
        Some(if held_followups == rest {
            if self.snapshot.busy && !self.update_holds {
                if rest == 1 {
                    "The other message is held here until this turn ends, so it can't go early."
                        .into()
                } else {
                    format!(
                        "The other {rest} are held here until this turn ends, so they can't go \
                         early."
                    )
                }
            } else if rest == 1 {
                "The other message is held here and can't go early.".into()
            } else {
                format!("The other {rest} are held here and can't go early.")
            }
        } else if others == rest {
            "What others sent stays queued.".into()
        } else if with_agent == rest {
            if rest == 1 {
                format!("The other message is already with {provider}.")
            } else {
                format!("The other {rest} are already with {provider}.")
            }
        } else if recalling == rest {
            if rest == 1 {
                "The other message is on its way back to the composer.".into()
            } else {
                format!("The other {rest} are on its way back to the composer.")
            }
        } else if leaving == rest {
            if rest == 1 {
                format!("The other message isn't with {provider} yet.")
            } else {
                format!("The other {rest} aren't with {provider} yet.")
            }
        } else {
            format!("Only {count} of the {listed} queued messages can be sent now.")
        })
    }

    /// Send now, at the end of a single message's row or of the heading over
    /// several, while the conversation can take what the provider holds of
    /// the `listed` messages. It names how many go where that is not all of
    /// them. It is quiet beside a turn that sends the queue anyway, and
    /// filled when the queue is held for the reader, whose next move it is.
    /// A narrow queue, by its `width`, drops its words. The tooltip names the
    /// key that does the same, as `enter_sends` binds it, while it would.
    pub(super) fn send_now_control(
        &self,
        transitioning: bool,
        enter_sends: bool,
        listed: usize,
        width: f32,
    ) -> Option<Element<'_, Message>> {
        // While one is under way, was declined or waits for a stop, there is
        // nothing to press: see `send_now_waits`.
        if !self.can_send_now() {
            return None;
        }
        let count = self.send_now_count();
        let one = count == 1;
        let label: Cow<'_, str> = if listed == 1 {
            "Send now".into()
        } else if count == listed {
            "Send all now".into()
        } else {
            format!("Send {count} now").into()
        };
        let name: Cow<'_, str> = if one {
            "Send the queued message now".into()
        } else {
            format!("Send the {count} queued messages now").into()
        };
        let it = if one { "it" } else { "them" };
        let provider = self.session.launch.provider.label();
        let held = self.queue_held();
        // Enabled, it says how it differs from Stop, the other way to reach
        // a working turn.
        let tooltip: Cow<'_, str> = if transitioning {
            "Wait for the chat to finish changing before sending queued messages.".into()
        } else if self.send_now_skips_usage() {
            format!(
                "Send {it} now instead of waiting for usage, on another account if this chat \
                 can use one."
            )
            .into()
        } else if held {
            let these = if one { "this one goes" } else { "these go" };
            format!(
                "Send {it} to {provider} now, starting the next turn. Or send another message, \
                 and {these} with it."
            )
            .into()
        } else {
            // Where Stop also ends background work, say so: that is the
            // difference that makes Send now worth choosing.
            let stop = if self.snapshot.capabilities.interrupt_stops_background {
                " Stop ends the turn and its background work."
            } else {
                ""
            };
            format!(
                "Send {it} to {provider} now. Subagents and background work keep running; the \
                 reply being written may be cut short.{stop}"
            )
            .into()
        };
        let tooltip: Cow<'_, str> = if !transitioning {
            match self.send_now_excluded_note(count, listed) {
                Some(excluded) => format!("{tooltip} {excluded}").into(),
                None => tooltip,
            }
        } else {
            tooltip
        };
        let tooltip: Cow<'_, str> = if !transitioning && self.send_key_sends_queue() {
            let key = send_chord(enter_sends);
            format!("{tooltip} With nothing typed, {key} does the same.").into()
        } else {
            tooltip
        };
        let press = (!transitioning).then(|| action(Action::SendQueuedNow(self.target)));
        let id = card_control_id(self.target.card, "chat-send-now");
        if FooterFit::for_width(width) == FooterFit::Tight {
            let tip = crate::interaction::RichTip::new(name).note(tooltip.clone());
            let mut control = crate::ui_controls::icon_button(Icon::Send, tip)
                .dense()
                .id(id)
                .on_press_maybe(press);
            if transitioning {
                control = control.disabled_reason(tooltip);
            }
            return Some(if held { control.soft() } else { control }.into());
        }
        let control = if held {
            crate::ui_controls::button::secondary(label)
        } else {
            crate::ui_controls::button::quiet(label)
        }
        .icon(Icon::Send)
        .id(id)
        .name(name)
        .description(tooltip.clone())
        .on_press_maybe(press);
        Some(if transitioning {
            crate::interaction::disabled_tooltip(control, tooltip)
        } else {
            crate::interaction::tooltip(control, tooltip)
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
    /// ago", or "Last active 2 days ago" where no finish was seen (and
    /// "· runs again at 01:30" while work is scheduled), and the full time
    /// for its tooltip.
    #[cfg(test)]
    pub(in crate::app::chat_ui) fn closing_caption(&self) -> Option<(String, String)> {
        self.closing().map(|(caption, full, again)| {
            let caption = match again {
                Some(again) => format!("{caption} · {again}"),
                None => caption,
            };
            (caption, full)
        })
    }

    /// The closing caption, its full time, and any `"runs again …"` clause
    /// for the inline Scheduled link, from one reading of the clock.
    pub(in crate::app::chat_ui) fn closing(&self) -> Option<(String, String, Option<String>)> {
        // The sign-in it needs, or needed, already says how the turn ended.
        if !self.settled() || self.auth_error().is_some() || self.unanswered().is_some() {
            return None;
        }
        let (caption, full) = if let Some(stamp) = &self.finished_stamp {
            (self.closing_outcome().caption(&stamp.when), &stamp.full)
        } else {
            let active = self.last_active.as_ref()?;
            (format!("Last active {}", active.when), &active.full)
        };
        // A chat the provider will run again by itself is not done.
        let again = self.runs_again();
        // What failed it is drawn right above, and says so.
        if again.is_none() && self.failure_closes() {
            return None;
        }
        Some((caption, full.clone(), again))
    }

    /// Whether the newest turn has ended with nothing sent since.
    pub(in crate::app::chat_ui) fn settled(&self) -> bool {
        self.rested()
            && self.snapshot.queued_messages.is_empty()
            && self.queued.is_none()
            && self.followups.is_empty()
            && !self.sending()
    }

    /// Whether the newest turn has ended, also where a message that waited for
    /// that is about to begin the next.
    pub(in crate::app::chat_ui) fn rested(&self) -> bool {
        let snapshot = &self.snapshot;
        // What a finished agent left running is said beside this.
        let idle = snapshot.has_finished()
            || (self.silently_parked()
                && !snapshot.busy
                && !snapshot.waiting
                && snapshot.requests.is_empty()
                && !snapshot.is_working());
        !snapshot.has_later && idle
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
        let (_, full, again) = self.closing()?;
        let when = &self.finished_stamp.as_ref()?.when;
        let severity = crate::app::NoticeSeverity::Warning;
        let own_stop = self.snapshot.unknown_turn_stopped_by_reader;
        let body = widget::tooltip(
            crate::app::notice_body(self.unknown_outcome_text_with_again(when, again.as_deref())),
            design::caption(full),
            widget::tooltip::Position::Top,
        );
        let mut actions = Vec::new();
        if again.is_some() {
            actions.push(crate::app::notice_surface_quiet_action(
                "Scheduled",
                "Show what is scheduled",
                card_control_id(self.target.card, "unknown-outcome-scheduled"),
                action(Action::ShowInInspector(
                    self.target,
                    crate::app::context_sections::Section::Scheduled,
                )),
            ));
        }
        if self.composer_is_untouched() {
            let id = card_control_id(self.target.card, "check-and-continue");
            let message = action(Action::CheckAndContinue(self.target));
            let name = "Ask the agent to check its work, then carry on";
            // After the reader's own Stop, carrying on is the lesser choice.
            actions.push(if own_stop {
                crate::app::notice_surface_quiet_action(CHECK_AND_CONTINUE_LABEL, name, id, message)
            } else {
                crate::app::notice_surface_action(CHECK_AND_CONTINUE_LABEL, name, id, message)
            });
        }
        let notice_actions = match actions.len() {
            0 => None,
            1 => actions.pop(),
            _ => Some(
                widget::row::with_children(actions)
                    .spacing(space::XS)
                    .align_y(Alignment::Center)
                    .wrap()
                    .into(),
            ),
        };
        Some(
            widget::container(crate::app::notice_surface(
                severity,
                body.into(),
                notice_actions,
            ))
            .max_width(super::super::layout::READING_COLUMN)
            .into(),
        )
    }

    /// What the unknown-outcome notice says. After the reader's own Stop it
    /// says so first, and the way on is offered as the lesser choice, so it
    /// doesn't read as a push to resume what they just stopped.
    #[cfg(test)]
    pub(in crate::app::chat_ui) fn unknown_outcome_text(&self, when: &str) -> String {
        let again = self.runs_again();
        self.unknown_outcome_text_with_again(when, again.as_deref())
    }

    pub(in crate::app::chat_ui) fn unknown_outcome_text_with_again(
        &self,
        when: &str,
        again: Option<&str>,
    ) -> String {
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
        if let Some(again) = again {
            text = format!("{text} This chat {again}.");
        }
        text
    }

    /// When the provider runs the chat again by itself, as "runs again at 9".
    pub(in crate::app::chat_ui) fn runs_again(&self) -> Option<String> {
        schedule::again(&self.snapshot.schedule, chat::now_ms().unwrap_or_default())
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

    /// [`Self::finished_outcome`] as the closing row says it. A turn that a
    /// usage limit cut short only stopped, while the chat goes on by itself.
    pub(in crate::app::chat_ui) fn closing_outcome(&self) -> TurnOutcome {
        match self.finished_outcome() {
            TurnOutcome::FinishedWithError | TurnOutcome::Failed if self.goes_on_after_limit() => {
                TurnOutcome::Stopped
            }
            outcome => outcome,
        }
    }

    /// The errors this conversation reports as its state: its own and its
    /// provider's, leaving out notices of things the agent carried on past.
    /// A chat that isn't connected says so itself; the last turn did not
    /// fail for it.
    pub(in crate::app::chat_ui) fn reported_errors(&self) -> impl Iterator<Item = &str> {
        self.own_error()
            .filter(|_| !self.pane_speaks_for_connection())
            .into_iter()
            .chain(self.provider_error())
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
            kept_previews: self.kept_previews.stamp(),
            tool_groups_expanded: self.tool_groups_expanded,
            failures: self.failure_ui.exposure(),
            queued: self
                .local_prompt()
                .map(|local| (local.source.id, local.presentation.revision)),
            unfolded: match &self.selected_subagent {
                Some(child) => self.child_unfolded.get(child).map(Revised::stamp),
                None => Some(self.unfolded.stamp()),
            },
            rows: [
                self.row_expansions.stamp(),
                self.row_unfolded.stamp(),
                self.find_expanded_rows.stamp(),
                self.find_unfolded_rows.stamp(),
            ],
            open_local_quote: self.open_local_quote,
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
            primary: None,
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

    /// Reads what is selected in the transcript shown, for `purpose`.
    pub(in crate::app::chat_ui) fn take_selection(
        &self,
        purpose: selection::Purpose,
    ) -> Task<Message> {
        // Notes that the document changed, where it has since it was shown.
        self.observe_selection_document();
        let bookmark = *self.selection_bookmark().borrow();
        selection::CopyRequest::of(
            bookmark,
            self.selected_subagent.clone(),
            self.find_navigation.document_epoch(),
            purpose,
        )
        .map_or_else(Task::none, |request| self.request_selection_copy(request))
    }

    /// Copies what `request` was made for. A chunk of a streaming answer may
    /// have arrived since, so the text is checked against the document of now
    /// rather than refused because that moved on.
    pub(in crate::app::chat_ui) fn request_selection_copy(
        &self,
        request: selection::CopyRequest,
    ) -> Task<Message> {
        let catalog = self.ready_selection_catalog();
        let Some(request) = request
            .still_for(
                self.selected_subagent.as_deref(),
                self.find_navigation.document_epoch(),
            )
            .filter(|request| request.intent.is_current())
        else {
            return Task::none();
        };
        if let Some(catalog) = catalog {
            return request.copy(self.target, move || catalog);
        }

        let key = self.selection_key();
        let task = self.start_selection_catalog();
        let mut document = self.selection_document.borrow_mut();
        let build = document.building.as_mut().expect("cold catalog worker");
        if build.key == key {
            let slot = match request.purpose {
                selection::Purpose::Copy | selection::Purpose::Quote => &mut build.copy,
                selection::Purpose::Primary => &mut build.primary,
            };
            *slot = Some(request);
            return task;
        }

        // A previous revision is still being built. This explicit copy owns
        // the current immutable source, even if the view changes again while
        // it waits for the clipboard.
        let source = self.selection_source();
        request.copy(self.target, move || source.build(None))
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
        let waiting = [build.copy, build.primary].into_iter().flatten();
        Some(Task::batch(waiting.map(|request| {
            let catalog = catalog.clone();
            request.copy(self.target, move || catalog)
        })))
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
                    // What a closed fold holds is out of view, so a selection
                    // across it takes the fold's answer and not its work.
                    Placement::Folded(_) => {}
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
                let open = self
                    .open_local_quote
                    .and_then(|(source, index)| (source == local.source.id).then_some(index));
                select_prompt(&mut builder, "queued-prompt", prepared, open, true);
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
                    let expanded = self.row_expanded(item);
                    select_prompt(builder, &item.id, prompt, self.open_quote(item), expanded);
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
            self.select_delivery_heading(builder, item);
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
                self.select_delivery_heading(builder, item);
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
                for (content, drawn) in step.drawn_contents(item, card.is_some()) {
                    if shown && drawn {
                        builder.markdown(&item.id, &[1, index as u32], content.snapshot_items());
                    }
                    index += 1;
                }
            }
            // What its agent reported, drawn there from the report's own
            // document once that is parsed, and only while a spawn step that
            // owns the report is open.
            let report_shown = match &open {
                Some(open) => coordinated.steps().iter().enumerate().any(|(place, step)| {
                    open[place]
                        && matches!(step.reading.kind, chat::coordination::Kind::Spawn(_))
                        && step
                            .reading
                            .outcome
                            .run
                            .as_ref()
                            .is_none_or(|run| run.result.is_empty())
                }),
                None => self.row_expanded(item),
            };
            if report_shown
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
            let drawn = step::drawn_call(
                &item.content,
                cached,
                &self.session.launch.recipe.working_directory,
            );
            if drawn.input
                && let Some(input) = &cached.tool_input
            {
                builder.indexed(
                    &item.id,
                    &[4],
                    input.text.clone(),
                    input.reader_source.prefixes(),
                );
            }
            if drawn.output == step::DrawnOutput::Text
                && let Some(output) = &cached.tool_output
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

    /// The items of the transcript on show, the agent's own or those of the
    /// subagent that is open, and whether that agent is still at work.
    pub(super) fn shown_items(&self) -> (&[Arc<chat::Item>], bool) {
        self.selected_subagent
            .as_ref()
            .and_then(|id| self.snapshot.subagents.iter().find(|agent| &agent.id == id))
            .map_or_else(
                || (self.snapshot.items.as_slice(), self.at_work()),
                |agent| (agent.items.as_slice(), agent.is_live()),
            )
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
                (cached.image_unreadable, cached.image_passing),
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
        Self::stops_at(&agent.items, index, turn::slot_of(item), agent.is_live())
            .hash(&mut revision);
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
        self.open_quote(item).hash(&mut revision);
        if let Some(coordinated) = cached.coordination.as_deref() {
            let mut unfolded: Vec<_> = self.row_unfolded_parts(item).collect();
            unfolded.sort_unstable();
            unfolded.hash(&mut revision);
            self.card_disclosure(item, coordinated).hash(&mut revision);
            self.model_catalogs.borrow().version().hash(&mut revision);
        }
        revision.finish()
    }

    /// Whether messages a reader opening this conversation would see first,
    /// those filling a pane from its newest up, are still being prepared.
    ///
    /// They are shown together rather than as a column of rows saying each is
    /// loading, which moves under the reader as every one arrives. The newest
    /// message of an agent at work is left out: it grows as it is read.
    fn opening_pending(&self, selected: Option<&chat::Subagent>, content_width: f32) -> bool {
        /// Taller than a pane, by estimates that leave out what makes prose
        /// taller than its length: its headings, lists and code.
        const REACH: f32 = 2_000.0;

        if self.preparation.error().is_some() {
            return false;
        }
        let (items, busy) = selected.map_or(
            (self.snapshot.items.as_slice(), self.snapshot.busy),
            |agent| (agent.items.as_slice(), agent.is_running()),
        );
        let cache = self.presentation_cache();
        let mut covered = 0.0;
        for item in items.iter().rev().skip(usize::from(busy)) {
            if covered >= REACH {
                break;
            }
            // A prompt is drawn from its own text, ready or not.
            let prompt = item.role == chat::Role::User
                && !matches!(item.content, ItemContent::Delivery { .. });
            if !prompt
                && cache
                    .get(self.cache_key(item))
                    .is_some_and(|cached| cached.placeholder)
            {
                return true;
            }
            // Finished steps fold into one line, so they may fill nothing.
            let rhythm = Rhythm::of(item, turn::slot_of(item), false);
            if rhythm != Rhythm::Line {
                covered += row_estimate(item, rhythm, 0.0, content_width);
            }
        }
        false
    }

    /// Whether the message at `id` is to be shown and still being prepared.
    fn awaits_message(&self, id: &str) -> bool {
        // One that failed to load doesn't come by itself.
        self.preparation.error().is_none()
            && self.active_item(id).is_some()
            && self
                .presentation_cache()
                .get(id)
                .is_none_or(|cached| cached.placeholder)
    }

    /// Whether messages the reader sees first as this comes into view are still
    /// being prepared: the newest, or those they were reading.
    pub(in crate::app::chat_ui) fn first_rows_pending(&self) -> bool {
        if !self.is_visible() || self.presentation_evicted {
            return false;
        }
        let context = self.selected_subagent.as_deref();
        match self.scroll_memory.edge(context) {
            Some(scroll::Edge::Start) => false,
            None if !self.scroll_memory.unread(context) => {
                self.scroll_memory
                    .restoration_pending(context, false, |id| self.awaits_message(id))
            }
            _ => {
                let selected = context
                    .and_then(|id| self.snapshot.subagents.iter().find(|agent| agent.id == id));
                self.opening_pending(selected, Self::CONTENT_WIDTH)
            }
        }
    }

    /// About a third of a wide window, for estimates made outside a view.
    const CONTENT_WIDTH: f32 = 500.0;

    /// Whether a reader who opened this conversation still waits to see it,
    /// for the UI trace. One that can be read while its agent connects has
    /// opened.
    pub(in crate::app) fn content_opening(&self) -> bool {
        self.presentation_evicted
            || self.snapshot.history_loading
            || (self.nothing_said() && self.page_is_on_its_way())
            || self.opening_pending(None, Self::CONTENT_WIDTH)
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
            None,
            fresh_available,
            None,
            MissingCliAction::for_current_device(),
            false,
            false,
            self.send_refusal(fresh_available).map(|(_, note)| note),
            true,
            None,
            Vec::new(),
            None,
            1.0,
            None,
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
        default_footer: Option<DefaultFooter>,
        reset_controls: Option<crate::app::account_ui::resets::Controls>,
        fresh_available: bool,
        provider_note: Option<String>,
        missing_cli_action: MissingCliAction,
        waiting_for_account_home: bool,
        waiting_for_workspace: bool,
        send_refusal: Option<String>,
        provider_available: bool,
        prompt_answering: Option<crate::prompt_answering_ui::SessionReview>,
        // Requests this conversation's agent made of the person outside its
        // provider's prompts, such as for scheduled work, drawn by the
        // application beside the provider's own.
        app_requests: Vec<Element<'a, Message>>,
        // What the conversation waits for since a usage limit stopped it.
        limit_wait: Option<Element<'a, Message>>,
        surface_scale: f32,
        // What the message is about, first in the composer. The composer then
        // stands under what that was chosen from, rather than in a pane.
        about: Option<Element<'a, Message>>,
    ) -> Element<'a, Message> {
        let transition = transition.into();
        let transitioning = transition.holds_pane();
        let read_only = transition.holds_draft();
        let connecting_to_page = matches!(transition, ViewTransition::ConnectingToPage { .. });
        // A page that only waits for its agent says so where the agent's
        // model will be named, so that nothing moves when it connects.
        let connecting = match transition {
            ViewTransition::ConnectingToPage {
                provider,
                sends: false,
                attaching: None,
                long,
                quiet,
            } => Some((!quiet).then(|| connecting_words(provider, long))),
            _ => None,
        };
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
        let stop_available = self.stop_available(transitioning);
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
        let markdown_settings = design::markdown_settings(&active_theme, design::text_transcript());
        let selected = self
            .selected_subagent
            .as_ref()
            .and_then(|id| snapshot.subagents.iter().find(|agent| &agent.id == id));
        // Overscan can still build a pane after its transcript was hidden.
        let show_transcript = self.is_visible();
        // Whether the transcript's own place says that the conversation is
        // opening or starting.
        let mut says_opening = show_transcript
            && selected.is_none()
            && self.nothing_said()
            && self.empty_page() == super::super::saved_view::EmptyPage::OpeningSaved;
        let says_starting = show_transcript
            && selected.is_none()
            && self.nothing_said()
            && self.empty_page() == super::super::saved_view::EmptyPage::Starting;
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
                    if chat::is_compacted_notice(&item.content) {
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
                    Self::prose_rhythm(
                        &agent.items,
                        index,
                        turn::slot_of(item),
                        card,
                        agent.is_live(),
                    )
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
            self.watch_beginning();
            main_transcript = Some(self.main_transcript_descriptors(
                content_width,
                markdown_settings,
                dark,
                unloaded,
                transitioning,
                reset_controls.as_ref(),
            ));
        }
        // The pane's tab says what the chat is called, so nothing here does: a
        // heading could only repeat the tab, or the message it is a short form
        // of, or call the chat something else. Nor is the newest notice pinned
        // here. Notices are prose in the transcript, beside the rest of what
        // the session said, and a genuine failure reaches the reader through
        // the error surface further down.
        let mut content: Vec<Element<'_, Message>> = Vec::new();
        if self.changes.open {
            content.push(self.changes_view(content_width));
        }
        // A failure is part of the conversation's record, so it is the last
        // entry in the transcript rather than a line pinned above the
        // composer: it scrolls away with what it was about instead of
        // staying on screen until the next command happens to clear it.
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
        // The bar's field names the row the list is at, so the list says
        // first how many it has room for. Both sit in one above-transcript
        // block so the dropdown shares the bar's margins and keeps its field
        // at the same tree slot as the list opens and closes.
        let find_list = self.find_list_view(pane_height, content_width);
        let covered = if let Some(bar) = self.find_bar(
            content_width,
            transitioning,
            waiting_for_account_home || waiting_for_workspace,
        ) {
            let mut find = Vec::with_capacity(2);
            find.push(bar);
            let covered = find_list.map_or(0.0, |(list, height)| {
                find.push(list);
                height + space::S
            });
            content.push(
                widget::column::with_children(find)
                    .spacing(space::S)
                    .width(Length::Fill)
                    .into(),
            );
            covered
        } else {
            0.0
        };
        // The scroll viewport spans the pane, so its scrollbar follows the
        // pane edge, while the rows keep the reading column the composer
        // shares and its leading inset. The first row rests below the pane
        // toggle where that reaches over the column. The viewport runs right up
        // to whatever is pinned above and below it, the composer included, so a
        // line scrolling past either edge meets that surface rather than a strip
        // of pane laid over it. The gap the pane keeps between its blocks
        // moves inside the viewport instead: it is the room the first and
        // last rows rest at, and scrolled content passes through it.
        let above = content;
        let has_above = !above.is_empty();
        let under_toggle = self.under_toggle.get();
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
                .top(if has_above {
                    step::GAP_M + space::S
                } else if under_toggle > 0.0 {
                    crate::app::pane_inspector::TOGGLE_INSET
                        + design::PRIMARY_CONTROL_SIZE
                        + space::S
                } else {
                    step::GAP_M
                })
                .bottom(step::GAP_L)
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
                        || (edge != scroll::Edge::Start
                            && self.scroll_memory.unread(self.selected_subagent.as_deref())
                            && self.opening_pending(selected, content_width))
                        || self.preparation.error().is_none() && {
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
                } else if !self.presentation_evicted
                    && self.scroll_memory.unread(self.selected_subagent.as_deref())
                {
                    self.opening_pending(selected, content_width)
                } else {
                    self.scroll_memory.restoration_pending(
                        self.selected_subagent.as_deref(),
                        self.presentation_evicted,
                        |id| self.awaits_message(id),
                    )
                };
            says_opening |= restoration_pending
                && (self.presentation_evicted
                    || self.scroll_memory.unread(self.selected_subagent.as_deref()));
            let request_context = Some(selection::RequestContext {
                document: self.find_navigation.document_epoch(),
                building: self.selection_document.borrow().building.is_some(),
            });
            match main_transcript {
                Some(built) => {
                    let preparing_owned: HashSet<Cow<'static, str>> =
                        if self.scroll_memory.awaits_rows(None) {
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
                    let history_answer = self.newest_answer().map(str::to_owned);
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
                        under_toggle: under_toggle > 0.0,
                        follow_end,
                        aliases: RcIdentity(std::rc::Rc::clone(&aliases)),
                        restoration_pending,
                        preparing_hash,
                        find_intent_epoch,
                        history_pages,
                        history_pivot,
                        history_unloaded: (unloaded.before.to_bits(), unloaded.after.to_bits()),
                        history_landing: history_landing.clone(),
                        history_answer: history_answer.clone(),
                        history_window_layout,
                        history_awaiting_navigation,
                        history_covered_bits: covered.to_bits(),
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
                        evictions: self.evictions,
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
                            answer: history_answer.map(Cow::Owned),
                            window_layout: history_window_layout,
                            awaiting_navigation: history_awaiting_navigation,
                            covered,
                        },
                        catalog,
                        request_context,
                        bookmark,
                        menu_link: self.selection_menu_link.clone(),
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
                        .awaits_rows(self.selected_subagent.as_deref())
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
                            (target, self.evictions, self.selected_subagent.clone()),
                            selection::with_menu(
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
                                        scroll::History {
                                            covered,
                                            ..scroll::History::default()
                                        },
                                    ),
                                    target,
                                    self.selected_subagent.as_deref().map(Cow::Borrowed),
                                    catalog,
                                    request_context,
                                    bookmark.clone(),
                                    self.selection_menu_link.clone(),
                                ),
                                target,
                                bookmark,
                                self.selection_menu_link.clone(),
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
        // The jump to new activity floats over the transcript's foot rather
        // than taking a row of its own, so neither the transcript nor the
        // strip below it moves when it comes and goes. Its slot is always
        // there, empty while it is not, so the transcript's tree never moves.
        let jump = self
            .latest_jump(selected.is_some())
            .unwrap_or_else(|| widget::Space::new().into());
        // Only drawing the transcript tells how much of it the window, the
        // list of matches and the message box leave, and Find keeps its match
        // within that.
        let front = if self.find.is_some() {
            crate::interaction::layer(
                iced::widget::sensor(
                    widget::Space::new()
                        .width(Length::Fill)
                        .height(Length::Fill),
                )
                .on_resize(move |room| action(Action::FindRoomChanged(target, room, covered)))
                .into(),
                jump,
            )
        } else {
            jump
        };
        let transcript_layer = crate::interaction::layer(transcript_layer, front);
        // Keep the transcript mounted in its original layer slot while the
        // image viewer covers it, preserving its native scroll and selection
        // state, and what arrives meanwhile, such as a message sent while
        // looking at an image. The viewer holds the slot's extent, so the
        // composer below doesn't move as it opens or closes.
        let transcript_layer = crate::interaction::exclusive_layer(
            transcript_layer,
            self.image_viewer.as_ref().map(|gallery| {
                gallery.pane_view(target, transcript_clearance, self.has_keyboard.get())
            }),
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
        if (transitioning || connecting_to_page)
            && connecting.is_none()
            && self.queued.is_none()
            && (!matches!(transition, ViewTransition::Resuming)
                || self.comes_back_on_send(fresh_available))
            && !(matches!(transition, ViewTransition::Connecting { .. }) && says_opening)
            && !(matches!(transition, ViewTransition::FirstStart) && says_starting)
        {
            content.push(transition_status(transition, target.card));
        }
        if let Some(refusal) = self.close_refusal_view() {
            content.push(refusal);
        }
        let mut shows_reopen_wait = false;
        if self.closed_elsewhere {
            content.push(self.closed_draft_controls(transitioning));
        } else if waiting_for_workspace
            && (self.view_refused.is_some() || self.capacity_refused() || self.identity_refused())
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
        } else if self.identity_refused() {
            let enabled = !transitioning && self.can_move_draft();
            content.push(
                crate::ui_controls::button::primary("Move draft to new chat")
                    .on_press_maybe(enabled.then(|| action(Action::MoveDraftToNewChat(target))))
                    .into(),
            );
        } else if let Some(provider) = self.missing_cli_provider() {
            content.push(self.missing_cli_controls(
                provider,
                transitioning,
                missing_cli_action,
                waiting_for_account_home,
                waiting_for_workspace,
            ));
        } else if !waiting_for_account_home
            // Its line above says that it is on its way.
            && !connecting_to_page
            && !self.comes_back_on_send(fresh_available)
            // Its daemon is still saying whether a message starts it again.
            && self.after_stop != AfterStop::Asked
            && (self.start_blocked.is_some()
                || ((self.disconnected || self.provider_stopped())
                    && self.auth_error().is_none()))
        {
            shows_reopen_wait = !waiting_for_workspace;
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
                    copied_body(crate::chat::subject::spelled_out(instructions)),
                    widget::button::custom(design::body("Open authorization page"))
                        .class(crate::ui_controls::control_style(false, None))
                        .on_press(action(Action::OpenUrl(url.clone())))
                        .into(),
                ])
                .spacing(step::GAP_XS)
                .into(),
            );
        }
        let mut sign_in = None;
        if !self.closed_elsewhere && !waiting_for_account_home && self.auth_error().is_some() {
            sign_in = Some((
                auth_recovery::sign_in(self, recovery.as_ref()),
                auth_recovery::heading(self, recovery.as_ref()),
            ));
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
            content.push(self.with_keys_resting(self.requests_view(
                available,
                stop_available,
                content_width,
                pane_height,
                prompt_answering.as_ref(),
            )));
        }
        // The agent's requests of the application wait in the same place as
        // its provider's: between the conversation and the composer, and
        // past the same height they scroll.
        if !app_requests.is_empty() {
            let mut request_rows: Vec<Element<'_, Message>> = Vec::new();
            if self.selected_child().is_some() {
                request_rows.push(
                    design::caption("Main chat")
                        .class(cosmic::theme::Text::Custom(design::muted_text))
                        .into(),
                );
            }
            request_rows.extend(app_requests);
            content.push(
                self.with_keys_resting(
                    widget::container(crate::interaction::overflow_fade_y(
                        widget::scrollable(
                            widget::column::with_children(request_rows)
                                .spacing(step::GAP_M)
                                .padding(design::with_vertical_rail(iced::Padding::ZERO)),
                        )
                        .direction(iced::widget::scrollable::Direction::Vertical(
                            design::scrollbar(),
                        ))
                        .height(Length::Shrink),
                        design::base,
                    ))
                    .max_height(REQUEST_CEILING),
                ),
            );
        }
        // The draft is copied out only where its text is shown or searched:
        // `text()` allocates the whole draft, and this runs on every frame.
        if let Some(provided) = self.provider_draft()
            && !provided.trim().is_empty()
            && self.placed_offer.as_deref() != Some(provided)
            && !self.composer.text().contains(provided)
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
            let show_skill_badge = token.sigil == completion::COMMAND_SIGIL && token.leading;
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
                    completion_row(row, id, index == highlighted, show_skill_badge, message)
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
        if self.parent_transcript_selected() {
            content.extend(limit_wait);
        }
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
        let attachment_tray = self.attachment_tray(target, read_only);
        let pictures = self.pictures_above(target, read_only, pane_height);
        if let Some(transfer) = self.attachment_transfer_row(target) {
            content.push(transfer);
        }
        // Keep the named composer and retained transcript in fixed sibling
        // slots as above-transcript chrome, provider controls, requests, and
        // attachments arrive. The pinned Iced child reconciler finds named
        // siblings but does not move their trees to new indices.
        // Only the transcript layer spans the pane; everything around it
        // keeps the reading column.
        // A new chat with nothing said yet is the composer and where it
        // starts, in the middle of the pane. An image opened from the draft
        // needs the transcript's room, so the composer stands below it.
        let mut place = place;
        let scope = place.scope.take().filter(|_| selected.is_none());
        let composer_alone = (scope.is_some() || about.is_some())
            && show_transcript
            && self.nothing_said()
            && self.image_viewer.is_none();
        let fitted = composer_alone && place.fitted;
        if let Some(scope) = scope {
            content.push(self.new_chat_row(scope, transitioning));
        }
        let transcript_slot = if composer_alone {
            widget::Space::new().into()
        } else {
            transcript_slot
        };
        let body_height = if composer_alone {
            Length::Shrink
        } else {
            Length::Fill
        };
        let transcript_last = content.is_empty();
        let transcript_slot_id = card_control_id(target.card, "chat-transcript-slot");
        let above_slot: Element<'_, Message> =
            widget::column::with_children(above.into_iter().enumerate().map(|(index, child)| {
                let mut padding = iced::Padding::from([0.0, step::GAP_M]).top(if index == 0 {
                    step::GAP_M
                } else {
                    space::S
                });
                // The first block sits beside the pane toggle.
                if index == 0 {
                    padding =
                        padding.right(step::GAP_M.max(transcript_clearance).max(under_toggle));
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
            widget::column![
                above_slot,
                widget::container(transcript_slot).id(transcript_slot_id.clone()),
                below_slot,
                self.said_of_transcript(sign_in)
            ]
            .align_x(Alignment::Center)
            .height(body_height)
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
                    // The pane above offers the way: Restore account, or
                    // Relink original home.
                    placeholder: "Bring this chat's account back to send",
                })
            })
            .or_else(|| self.blocked_until(fresh_available));
        // While a plan waits, what is written here asks for changes to it.
        let changes_plan =
            !transitioning && unsendable.is_none() && self.plan_to_change().is_some();
        let placeholder = if changes_plan {
            plan_changes::ASK_FOR_CHANGES
        } else {
            composer_hint(
                transitioning,
                unsendable,
                selected.is_some(),
                modes.first().copied(),
                self.turn_running(),
                snapshot.stopping(),
            )
        };
        let placeholder = match self.composer.quotes() {
            [] => placeholder,
            _ if transitioning || unsendable.is_some() || changes_plan => placeholder,
            quotes if quotes.iter().all(|quote| quote.subject() == Quoted::Lines) => {
                "Ask about these lines"
            }
            _ => "Ask about this, or say what to do",
        };
        // Key bindings must remain available while the editor changes its own
        // contents. The action handler checks the current draft before sending;
        // tying the binding to a view-time draft snapshot can leave Enter
        // inserting a newline until another pointer event redraws the pane.
        // A composer that can't send now keeps the binding too: Enter then
        // says why at the composer, rather than break the line of a draft
        // that is waiting, or do nothing.
        let key_submit = (
            modes.first().copied(),
            modes.get(1).copied().filter(|_| !changes_plan),
        );
        // The composer grows with the draft rather than holding a fixed pane:
        // a one-line message should not reserve six lines of the transcript,
        // and a long one should not be read three lines at a time through a
        // scrollbar. `Shrink` measures the editor's wrapped extent, so a
        // single long line that wraps counts as the rows it actually draws,
        // which counting newlines could not see. Past the ceiling the editor
        // scrolls.
        let chat_size = design::text_transcript();
        let composer_ceiling = if place.fitted {
            composer_lines_ceiling(chat_size).min(self.boxed_text_ceiling(pane_height))
        } else {
            composer_ceiling(chat_size, pane_height)
        };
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
        let menu_open = self.has_open_menu();
        let editor = crate::ui_controls::field::editor("Message", &self.composer)
            .id(card_control_id(target.card, "chat-composer"))
            .placeholder(placeholder)
            .font(design::chat_font())
            .size(chat_size)
            .height(Length::Shrink)
            .max_height(composer_ceiling)
            .padding(composer_editor_padding())
            .fade_into_surface(composer_text_reach(), composer_text_reach(), composer_fill)
            .class(cosmic::theme::iced::TextEditor::Custom(Box::new(
                composer_editor_style,
            )))
            .inline_chips(self.inline_chips(target, read_only));
        // Held here, an Enter or Escape does no more than its press did: an
        // Enter that was ignored or chose from a list sends nothing after it,
        // and an Escape that closed something stops no turn and cancels no
        // send. A held key still breaks lines.
        let held_press = move |press: &text_editor::KeyPress| {
            press.repeat
                && (matches!(completion_key(press), Some(CompletionKey::Dismiss))
                    || submit_chord(
                        press,
                        Some(PromptMode::Send),
                        Some(PromptMode::Send),
                        enter_sends,
                    )
                    .is_some())
        };
        // A composer that takes no typing doesn't move the highlight either.
        let editor = match suggestions.filter(|_| !read_only) {
            Some(active) => editor.suggestions(completion_listbox_id(target.card), Some(active)),
            None => editor,
        };
        // An Enter or Escape pressed twice on a card or in a dialog is no
        // message to send, line to break, turn to stop or send to cancel.
        let second_press = move |press: &text_editor::KeyPress| {
            (matches!(
                completion_key(press),
                Some(CompletionKey::Dismiss | CompletionKey::Confirm)
            ) || submit_chord(
                press,
                Some(PromptMode::Send),
                Some(PromptMode::Send),
                enter_sends,
            )
            .is_some())
                && self.composer_keys_rest()
        };
        let viewing = self.image_viewer.is_some();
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
                    | ViewTransition::ChoosingAccount
                    | ViewTransition::PreparingAutomaticDraft
                    | ViewTransition::ConnectingToPage { sends: true, .. }
                    | ViewTransition::MovingAccount {
                        send: Some(PendingSend::Waiting),
                        ..
                    }
            );
            editor
                .read_only()
                .on_action(move |event| action(Action::ReadComposer(target, event)))
                .key_binding(move |press| {
                    if second_press(&press) || held_press(&press) {
                        return Some(text_editor::Binding::Custom(action(
                            Action::RequestKeyIgnored,
                        )));
                    }
                    if cancels_send
                        && matches!(completion_key(&press), Some(CompletionKey::Dismiss))
                    {
                        return Some(text_editor::Binding::Custom(action(
                            Action::CancelAutomaticSend(target.card),
                        )));
                    }
                    // A list or menu over the box has these keys: see
                    // `Cagents::chat_menu_key`.
                    if menu_open && MenuKey::of(&press.key, press.modifiers).is_some() {
                        return None;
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
                    // Home and End stay in the draft; with Ctrl, or Cmd on
                    // macOS, they scroll the conversation, as in a box that
                    // takes typing.
                    if !viewing
                        && !press.modifiers.shift()
                        && crate::settings::primary_alone(
                            press.modifiers.control(),
                            press.modifiers.alt(),
                            press.modifiers.logo(),
                        )
                        && matches!(
                            press.key,
                            keyboard::Key::Named(
                                keyboard::key::Named::Home | keyboard::key::Named::End
                            )
                        )
                    {
                        return None;
                    }
                    // Plain Page Up/Down scrolls the conversation, and with
                    // Ctrl+Shift goes between the reader's own messages, as
                    // in a box that takes typing.
                    if (press.modifiers.is_empty() || own_message_modifiers(press.modifiers))
                        && matches!(
                            press.key,
                            keyboard::Key::Named(
                                keyboard::key::Named::PageUp | keyboard::key::Named::PageDown
                            )
                        )
                    {
                        return None;
                    }
                    text_editor::Binding::from_key_press(press)
                        // As in a box that takes typing.
                        .filter(|binding| !matches!(binding, text_editor::Binding::Unfocus))
                        .map(|binding| noting_copy(target, binding))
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
                !recall_newer && (self.newest_take_back().is_some() || self.awaits_recall());
            let take_back_all = self.take_back_all_answers();
            let side_question = self.side_question.is_some();
            let finding = self.find.is_some();
            let answers_requests = available && self.control_for_keys().is_some();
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
                    // Home and End are for the draft while there is one, and
                    // with Ctrl, or Cmd on macOS, for the conversation all the
                    // same.
                    if !viewing
                        && !press.modifiers.shift()
                        && (crate::settings::primary_alone(
                            press.modifiers.control(),
                            press.modifiers.alt(),
                            press.modifiers.logo(),
                        ) || (self.composer.is_empty()
                            && !(press.modifiers.control()
                                || press.modifiers.alt()
                                || press.modifiers.logo())))
                        && matches!(
                            press.key,
                            keyboard::Key::Named(
                                keyboard::key::Named::Home | keyboard::key::Named::End
                            )
                        )
                    {
                        return None;
                    }
                    // No key answers a request from here. This one takes the
                    // keyboard to it, onto a button the reader sees.
                    if answers_requests
                        && matches!(press.status, text_editor::Status::Focused { .. })
                        && press.modifiers == keyboard::Modifiers::SHIFT
                        && matches!(press.key, keyboard::Key::Named(keyboard::key::Named::Tab))
                    {
                        // The keyboard is here until the next frame. An
                        // Enter that comes first was for the card.
                        self.rest_composer_keys();
                        return Some(text_editor::Binding::Custom(action(Action::FocusRequest(
                            target,
                        ))));
                    }
                    if second_press(&press) {
                        return Some(text_editor::Binding::Custom(action(
                            Action::RequestKeyIgnored,
                        )));
                    }
                    if held_press(&press) {
                        return Some(text_editor::Binding::Custom(action(
                            Action::RequestKeyIgnored,
                        )));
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
                    // The other answers of a request go before the turn does.
                    if self.shows_other_answers()
                        && !menu_open
                        && matches!(completion_key(&press), Some(CompletionKey::Dismiss))
                    {
                        return Some(text_editor::Binding::Custom(action(
                            Action::RequestChoices(target, None),
                        )));
                    }
                    // A list or menu open over the box has these keys, however
                    // it was opened, and none of them sends the draft from
                    // under it: see `Cagents::chat_menu_key`.
                    if menu_open && MenuKey::of(&press.key, press.modifiers).is_some() {
                        return None;
                    }
                    if (press.modifiers.is_empty() || own_message_modifiers(press.modifiers))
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
                        || self.scope_picker.is_some()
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
                            target,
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
                    // An open Find bar sits over the conversation too, and
                    // closes before a running turn is interrupted.
                    if finding
                        && !picking
                        && matches!(completion_key(&press), Some(CompletionKey::Dismiss))
                    {
                        return Some(text_editor::Binding::Custom(action(Action::CloseFind(
                            target,
                        ))));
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
                        && stop_available
                        && !picking
                        && matches!(completion_key(&press), Some(CompletionKey::Dismiss))
                    {
                        return Some(text_editor::Binding::Custom(action(Action::Interrupt(
                            target,
                        ))));
                    }
                    // With nothing typed the key sends what waits, as Send
                    // now does. Not one still held down from sending the
                    // message, nor one that ends a composition.
                    if available
                        && !press.repeat
                        && !press.composing
                        && let Some(mode) = submit_chord(&press, key_submit.0, None, enter_sends)
                        && self.send_key_sends_queue()
                    {
                        return Some(text_editor::Binding::Custom(action(
                            Action::SendQueueByKey(target, mode),
                        )));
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
                    let selected = self.composer.selection_span().selection.is_some();
                    let binding = crate::repository_widget::text_editor::deletion(&press, selected)
                        .or_else(|| text_editor::Binding::from_key_press(press));
                    match binding {
                        Some(text_editor::Binding::Paste) => {
                            Some(text_editor::Binding::Custom(action(Action::Paste(target))))
                        }
                        // An Escape with nothing to close or stop leaves the
                        // keyboard here. Nothing else would have it.
                        Some(text_editor::Binding::Unfocus) => None,
                        binding => binding.map(|binding| noting_copy(target, binding)),
                    }
                })
                .into()
        };
        let editor = self.with_field_menu(editor, target, read_only);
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
                    if changes_plan && sends && !read_only {
                        return Some(send_changes_control(
                            target,
                            enter_sends,
                            self.submit_action(mode, true),
                        ));
                    }
                    let (name, tooltip) = submit_control(
                        shown,
                        alternate,
                        enter_sends,
                        snapshot.stopping(),
                        send_refusal.clone(),
                    );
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
                Trailing::Stop => self.stop_control(stop_available),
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
                .padding(iced::Padding::ZERO.bottom(composer_control_inset()))
                .into()
        };
        let (plus, menu) = match self.composer_actions(transitioning, waiting_for_workspace) {
            Some((plus, menu)) => (Some(plus), menu),
            None => (None, None),
        };
        let mut row: Vec<Element<'_, Message>> = Vec::new();
        row.extend(plus.map(control));
        row.push(editor);
        row.extend(
            trailing_controls
                .into_iter()
                .map(|shown| control(self.with_keys_resting(shown))),
        );
        // The editor and its controls are one object: a single raised
        // surface, so the composer reads as one place to type rather than a
        // field with a toolbar bolted under it. The `+` menu opens above it,
        // over the timeline, leaving the composer where it is.
        // While a subagent's transcript is shown, the composer's surface
        // opens with the bar that says whose it is and leads back, set off
        // from the rest by the queue's rule. Its slot is always there, empty
        // while the conversation's own transcript is shown, so going to a
        // subagent and back never moves the draft's tree.
        // What the message is about has the same place.
        let head = self
            .subagent_bar(available)
            .map(|bar| self.with_keys_resting(bar))
            .or(about);
        let subagent_bar: Element<'_, Message> = match head {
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
        let composer_editor_id = card_control_id(target.card, "chat-composer");
        content.push(crate::interaction::composer_popover(
            widget::container(
                widget::column::with_children(vec![
                    subagent_bar,
                    widget::column::with_children(
                        self.queue_view(transitioning, enter_sends, content_width)
                            .map(|queue| self.with_keys_resting(queue))
                            .into_iter()
                            .chain(self.unshown_answer_notice(transitioning))
                            .chain(self.restored_waiting_notice())
                            .chain(self.dictation_view())
                            .chain(self.side_question_view())
                            .chain(
                                submission_waits
                                    .then(|| design::caption(WAITING_FOR_WORKSPACE).into()),
                            )
                            .chain(
                                shows_reopen_wait
                                    .then(|| self.reopen_wait_note(fresh_available))
                                    .flatten()
                                    .map(|why| {
                                        widget::container(
                                            design::caption(why)
                                                .live(Live::Polite)
                                                .wrapping(iced::widget::text::Wrapping::Word)
                                                .width(Length::Fill),
                                        )
                                        .padding([step::GAP_XS, step::GAP_S])
                                        .into()
                                    }),
                            )
                            .chain(self.composer_note_view(
                                provider_note.map(|text| ProviderNote {
                                    text,
                                    action: missing_cli_action,
                                }),
                                can_copy_draft,
                            ))
                            // Above the draft, so the row with Stop keeps
                            // its place for the second press.
                            .chain(self.stop_confirmation())
                            .chain(self.message_beside_plan_view(read_only))
                            .chain(pictures)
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
            // One quiet hairline whether or not the draft has focus: the
            // caret says where typing goes, and the editor's own ring in a
            // high-contrast theme.
            .class(design::surface(
                Some(composer_fill),
                [design::RADIUS_M; 4],
                true,
            ))
            .width(Length::Fill),
            menu,
            composer_editor_id,
            action(Action::ComposerActions(target, false)),
        ));
        let usage = &snapshot.usage;
        // Model and permissions share the trailing group with usage at every
        // footer width. Branch and cost are off by default and every item can
        // be toggled in Settings or from the bar's context menu.
        let fit = FooterFit::for_width(content_width);
        let mut status: Vec<Element<'_, Message>> = Vec::new();
        // Where a pane shown in another project works, at every
        // width: it says which files the conversation edits.
        if let Some(works_in) = &place.works_in {
            // The tightest footer has room for the place alone, which the
            // folder's icon and the tooltip introduce.
            let shown = match works_in.strip_prefix("Works in ") {
                Some(place) if fit == FooterFit::Tight => place,
                _ => works_in.as_str(),
            };
            let label = crate::ui_controls::FadeText::caption(shown.to_owned()).limit(FOOTER_LABEL);
            let label: Element<'_, Message> = if fit == FooterFit::Tight {
                crate::ui_controls::labelled(label, works_in.clone())
            } else {
                label.into()
            };
            status.push(crate::interaction::tooltip_above(
                footer_cell(
                    widget::row::with_children(vec![
                        crate::ui_controls::passive_icon(Icon::Folder.handle(), 12),
                        label,
                    ])
                    .spacing(step::GAP_XS)
                    .align_y(Alignment::Center),
                ),
                if place.fitted {
                    works_in.clone()
                } else {
                    format!("{works_in}\nOnly shown here; its files and branch stay where it works")
                },
            ));
        } else if status_bar.branch
            && fit != FooterFit::Tight
            && let Some(branch) = &place.branch
        {
            let label =
                crate::ui_controls::FadeText::caption(branch.clone()).limit(fit.label_limit());
            let label = if fit == FooterFit::Narrow {
                label.least(FOOTER_NAME_LEAST)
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
        let (model_footer, permission_footer) = match default_footer {
            Some(footer) if footer.part == DefaultPart::Model => (Some(footer), None),
            footer => (None, footer),
        };
        let mut controls = SessionControls::default();
        if !self.closed_elsewhere {
            controls = self.session_controls(
                transitioning,
                accounts,
                offers,
                model_footer,
                shortcuts,
                fit,
                status_bar,
            );
            // The tightest footer sets the account with what the reader acts
            // on, whose glyphs keep their width while a project's name gives
            // way beside them.
            if fit != FooterFit::Tight {
                status.extend(controls.account.take());
            }
        }
        if let Some(words) = connecting {
            // The line is as tall with nothing to say yet.
            status.push(footer_cell(
                widget::container(words.map_or_else(
                    || widget::Space::new().into(),
                    |words| -> Element<'_, Message> {
                        crate::ui_controls::FadeText::caption(words).into()
                    },
                ))
                .height(design::line_caption()),
            ));
        }
        let notice = permissions::notice(snapshot).map(|notice| {
            // A narrow footer shows the mark alone, so the tooltip says what
            // it is waiting on.
            let tip = if fit == FooterFit::Wide {
                crate::interaction::TipBody::from("Resolve blocked permissions")
            } else {
                crate::interaction::RichTip::new("Resolve blocked permissions")
                    .note(notice.to_string())
                    .into()
            };
            let control = widget::button::custom(
                widget::row::with_children(
                    std::iter::once(crate::ui_controls::passive_icon(
                        Icon::Warning,
                        design::COMPACT_ICON_SIZE,
                    ))
                    .chain((fit == FooterFit::Wide).then(|| {
                        let warning = cosmic::theme::Text::Custom(design::warning_text);
                        match notice {
                            // A long tool name fades and "blocked" stays.
                            permissions::Notice::One(tool) => crate::ui_controls::trailing(
                                crate::ui_controls::FadeText::caption(tool)
                                    .limit(permissions::Notice::TOOL_CHARS)
                                    .class(warning),
                                design::caption("blocked")
                                    .class(warning)
                                    .wrapping(iced::widget::text::Wrapping::None),
                                space::XS,
                            ),
                            many @ permissions::Notice::Many(_) => {
                                design::caption(many.to_string())
                                    .class(warning)
                                    .wrapping(iced::widget::text::Wrapping::None)
                                    .into()
                            }
                        }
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
        // Until the provider reports a context window there is no proportion
        // to draw, and the raw counts alone are nothing a reader acts on.
        let meter = status_bar
            .context
            .then(|| {
                ContextMeter::of(usage, context_display).or_else(|| {
                    let last = self.last_run()?.usage();
                    ContextMeter::of(&last, context_display).map(ContextMeter::when_last_run)
                })
            })
            .flatten();
        if let Some(meter) = meter {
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
                crate::ui_controls::budget_radial_toned(meter.fraction, meter.tone.ring_tone()),
                detail.clone(),
            );
            spend.push(crate::interaction::tooltip_above(
                widget::row::with_children(std::iter::once(ring).chain(
                    (fit != FooterFit::Tight).then(|| {
                        let figure = design::caption(meter.figure)
                            .wrapping(iced::widget::text::Wrapping::None);
                        if meter.past {
                            figure
                                .class(cosmic::theme::Text::Custom(design::muted_text))
                                .into()
                        } else {
                            figure.into()
                        }
                    }),
                ))
                .spacing(step::GAP_XS)
                .align_y(Alignment::Center),
                detail,
            ));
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
        let spend = (!spend.is_empty()).then(|| {
            footer_cell(
                widget::row::with_children(spend)
                    .spacing(step::GAP_S)
                    .align_y(Alignment::Center),
            )
        });
        // Anchor the permissions popover directly to its trigger chip (or to
        // the blocked-permissions notice when no mode chip is shown) so it
        // aligns above the control that opened it, matching the model picker.
        // When both toggles (or neither) are present, fall back to the footer
        // row so either toggle closes cleanly while presses elsewhere dismiss.
        let mut permissions_popup = self
            .permission_picker
            .then(|| self.permissions_view(available, content_width - 32.0, permission_footer));
        let permissions_close = |toggles: &[&str]| {
            self.picker_close(
                super::super::PERMISSION_PICKER_CONTROL,
                Action::PermissionPicker(target, false),
            )
            .placed_by_anchor(
                toggles
                    .iter()
                    .map(|control| card_control_id(target.card, control)),
            )
        };
        let (permissions_control, notice, anchor_on_footer) = match (controls.permissions, notice) {
            (Some(trigger), None) => (
                Some(crate::ui_controls::scrolling_popover(
                    trigger,
                    permissions_popup.take(),
                    widget::popover::Position::Top,
                    permissions_close(&[super::super::PERMISSION_PICKER_CONTROL]),
                )),
                None,
                false,
            ),
            (None, Some(resolve)) => (
                None,
                Some(crate::ui_controls::scrolling_popover(
                    resolve,
                    permissions_popup.take(),
                    widget::popover::Position::Top,
                    permissions_close(&[super::super::PERMISSION_RESOLVE_CONTROL]),
                )),
                false,
            ),
            (permissions_control, notice) => (permissions_control, notice, true),
        };
        // What the reader acts on: a blocked permission and the schedule.
        let mut actions: Vec<Element<'_, Message>> =
            controls.account.into_iter().chain(notice).collect();
        actions.extend(self.schedule_controls(fit, status_bar.schedule));
        // Every item carries `CONTROL_PADDING` on each side, so the items
        // themselves sit only `GAP_XS` apart, as the composer's controls do.
        let trailing: Element<'_, Message> = if fit == FooterFit::Tight {
            // Here the model's name gives way first, then the permission
            // mode's; the icons, chevrons and context ring stay.
            let beside = |lead: Option<Element<'a, Message>>,
                          trail: Option<Element<'a, Message>>,
                          keep: f32|
             -> Option<Element<'a, Message>> {
                match (lead, trail) {
                    (Some(lead), Some(trail)) => Some(crate::ui_controls::trailing_keeping(
                        lead,
                        trail,
                        step::GAP_XS,
                        keep,
                    )),
                    (lead, trail) => lead.or(trail),
                }
            };
            let mode = beside(permissions_control, spend, TIGHT_PERMISSIONS_LEAST);
            beside(controls.model, mode, TIGHT_MODEL_LEAST).unwrap_or_else(|| {
                widget::row::with_children(Vec::<Element<'a, Message>>::new()).into()
            })
        } else {
            widget::row::with_children(
                [
                    // First, where the room it leaves is no gap between others.
                    controls.allow_edits,
                    controls.model,
                    permissions_control,
                    spend,
                ]
                .into_iter()
                .flatten(),
            )
            .spacing(step::GAP_XS)
            .align_y(Alignment::Center)
            .into()
        };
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
            if fit == FooterFit::Tight {
                // The leading group is little more than glyphs here, so it
                // is sure of their room while the trailing one, its model's
                // name first, is cut to the rest.
                crate::ui_controls::trailing_apart(
                    leading,
                    trailing,
                    step::GAP_S,
                    TIGHT_LEADING_LEAST,
                )
            } else {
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
            }
        };
        let footer = if anchor_on_footer {
            crate::ui_controls::scrolling_popover(
                footer_row,
                permissions_popup.take(),
                widget::popover::Position::Top,
                // The footer only places the picker above itself: a press on
                // it, such as on its spend or status, is outside the picker,
                // but for one on the chip or the blocked notice, which toggle
                // it.
                permissions_close(&[
                    super::super::PERMISSION_PICKER_CONTROL,
                    super::super::PERMISSION_RESOLVE_CONTROL,
                ]),
            )
        } else {
            footer_row
        };
        let arrange = if fitted {
            super::super::layout::fitted_pane
        } else if composer_alone {
            super::super::layout::centred_pane
        } else {
            super::super::layout::pane
        };
        let pane_height = if fitted { Length::Shrink } else { Length::Fill };
        // The first block holds the transcript, which runs on down to
        // the next block when it ends that one: see `transcript` above.
        let body: Element<'_, Message> =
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
            .height(body_height)
            .width(Length::Fill)
            .into();
        // A request answered on another device, a queued message that was
        // sent, Stop when the turn ends: whatever had the keyboard here and
        // goes leaves it in the message box. The conversation's rows come and
        // go as they scroll, and keep to themselves.
        let body = crate::interaction::region_focus_fallback_beside(
            body,
            crate::interaction::Watch::Leaving,
            card_control_id(target.card, "chat-composer"),
            transcript_slot_id,
            // The key that took the control away, pressed twice, sends no
            // draft, nor does one meant for a control that left by itself.
            // Here rather than in what each control does, so that none that
            // goes is left out.
            move |by_itself| self.rest_composer_after(by_itself),
            // By now another key may have been pressed, such as the Escape
            // after an Enter: that one isn't to rest, and counts.
            move || {
                self.composer_rests
                    .get()
                    .is_some()
                    .then(|| action(Action::ComposerRests))
            },
        );
        let pane = widget::container(arrange(
            body,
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
        .height(pane_height);
        let pane = widget::container(pane)
            .center_x(Length::Fill)
            .height(pane_height);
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
}

/// What a message of the reader's own shows, in the order it is drawn: the
/// lines of the quote that is `open`, then its words.
fn select_prompt(
    builder: &mut selection::Source,
    item: &str,
    prompt: &prompt::Prepared,
    open: Option<usize>,
    expanded: bool,
) {
    if let Some((index, quote)) = open.and_then(|index| Some((index, prompt.quotes.get(index)?))) {
        builder.plain(item, &prompt::quote_path(index), quote.code().clone());
    }
    if !prompt.only_quotes() {
        let text = prompt.shown(expanded);
        builder.indexed(item, &[2], text.plain(), text.plain_prefixes());
    }
}
