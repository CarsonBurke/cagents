//! On-demand status shared by a conversation's transcript, tab and inspector.

use super::view::OutcomeIcon as _;
use super::*;
use crate::agent::ActivityState;
use std::sync::Weak;

type Label = (Option<Icon>, String);

/// How long a stopped turn has to end before the chat says it hasn't, unless
/// its provider is [known to take longer](Runtime::stop_patience).
const STOP_PATIENCE: Duration = Duration::from_secs(10);

/// A turn that Stop was pressed for in this window.
#[derive(Clone, Copy)]
pub(super) struct StoppedTurn {
    /// The turn's generation.
    turn: u64,
    /// When Stop was last pressed for it.
    pressed: Instant,
    /// Stop was pressed for it before that too.
    again: bool,
    /// [`Runtime::stop_patience`] has passed since.
    overdue: bool,
}

/// What is left to try with a turn that hasn't ended since it was stopped.
#[derive(Clone, Copy, PartialEq, Eq)]
enum OverdueStop {
    /// Another Stop. A draft takes the button's place, leaving its key.
    Again { button: bool },
    /// Stopping it again made or would make no difference, or the Stop is
    /// still on its way.
    EndChat,
}

impl OverdueStop {
    /// Says only that the turn goes on: a provider can have heard the Stop
    /// and still be ending what the turn runs.
    fn words(self, provider: Provider) -> String {
        let provider = provider.label();
        match self {
            Self::Again { button } => {
                let press = if button { "Stop" } else { "Esc" };
                format!(
                    "{provider} hasn't stopped yet · Press {press} again, or End chat in the tab's menu"
                )
            }
            Self::EndChat => {
                format!("{provider} hasn't stopped yet · End chat in the tab's menu ends it")
            }
        }
    }
}

#[derive(Clone, Copy)]
enum Scope {
    Own,
    Children,
    ChildrenWithFailures,
    /// The lead's own work alone, where the subagents are shown apart:
    /// not even that they still work is said.
    Lead,
}

/// The fields that can change the wording or glyph. Keep the key independent
/// of transcript revisions: a new chunk of a reply can still say Responding.
#[derive(PartialEq, Eq)]
struct State {
    provider: Provider,
    closed: Option<bool>,
    starting: bool,
    reconnecting: bool,
    choosing_attachments: bool,
    sending: bool,
    /// Refused only while the daemon still reopens conversations after an
    /// update: a wait that ends by itself, not a lost connection.
    restoring_update: bool,
    disconnected: bool,
    exited: bool,
    owns_listener: bool,
    wait: Option<ActivityState>,
    /// Whether a usage limit stops the conversation, as the daemon judges
    /// it: the same judgment that marks its tab and sidebar row.
    limited: bool,
    busy: bool,
    /// Whether the turn was told to stop, by the provider's account or by a
    /// Stop of the reader's it has yet to act on.
    stopping: bool,
    overdue_stop: Option<OverdueStop>,
    activity: &'static str,
    finished: Option<view::TurnOutcome>,
    draft: bool,
    ready: bool,
    children: Children,
    /// Which commands go on in the background while the agent does nothing
    /// itself.
    background: Option<Arc<str>>,
}

/// Text is compared by value and copied only when the inputs change.
#[derive(Clone, Copy, PartialEq, Eq)]
struct Text<T> {
    error: Option<T>,
    provider_error: Option<T>,
    detail: T,
    failed_task: Option<T>,
}

impl<T> Text<T> {
    fn map<U>(self, mut f: impl FnMut(T) -> U) -> Text<U> {
        Text {
            error: self.error.map(&mut f),
            provider_error: self.provider_error.map(&mut f),
            detail: f(self.detail),
            failed_task: self.failed_task.map(f),
        }
    }
}

#[derive(Clone, Copy, Default, PartialEq, Eq)]
pub(super) struct Children {
    pub(super) working: usize,
    pub(super) waiting: usize,
    pub(super) on_background_work: usize,
    pub(super) failed: usize,
}

/// Whether status counts `agent`: at work, waiting, waiting on background
/// work, or failed.
pub(super) fn counted(agent: &chat::Subagent) -> bool {
    agent.phase().is_live() || agent.phase() == chat::SubagentPhase::Failed
}

#[derive(Default)]
struct SnapshotFacts {
    wait: Option<ActivityState>,
    children: Children,
    first_failed: Option<usize>,
    background: Option<Arc<str>>,
    asked_steps: super::asked_steps::AskedSteps,
}

impl SnapshotFacts {
    fn read(snapshot: &Snapshot, provider: Provider) -> Self {
        let mut facts = Self {
            asked_steps: super::asked_steps::AskedSteps::read(snapshot, provider),
            wait: (snapshot.waiting || !snapshot.requests.is_empty()).then(|| snapshot.activity()),
            // Without a task there is only a schedule or a subagent's own
            // wait, which are said elsewhere.
            background: snapshot
                .background()
                .filter(|background| !background.tasks.is_empty())
                .map(|background| {
                    background
                        .sentence(snapshot.activity(), chat::now_ms().unwrap_or_default())
                        .into()
                }),
            ..Self::default()
        };
        // By the phase the Agents list groups them by, so the two never
        // count a child apart.
        for (index, agent) in snapshot.subagents.iter().enumerate() {
            match agent.phase() {
                chat::SubagentPhase::Asking => facts.children.waiting += 1,
                chat::SubagentPhase::Working => facts.children.working += 1,
                chat::SubagentPhase::OnBackgroundWork => facts.children.on_background_work += 1,
                chat::SubagentPhase::Failed => {
                    facts.children.failed += 1;
                    facts.first_failed.get_or_insert(index);
                }
                chat::SubagentPhase::Finished | chat::SubagentPhase::Earlier => {}
            }
        }
        facts
    }
}

#[derive(Default)]
pub(super) struct Memo {
    source: Weak<Snapshot>,
    facts: SnapshotFacts,
    key: Option<(State, Text<String>)>,
    labels: [[Option<Label>; 4]; 2],
    #[cfg(test)]
    pub(super) builds: usize,
}

impl Memo {
    fn snapshot_facts(&mut self, snapshot: &Arc<Snapshot>, provider: Provider) -> &SnapshotFacts {
        // A weak reference pins the identity without owning the transcript.
        // Arc::make_mut dissociates it even if the runtime is the sole owner.
        if self.source.as_ptr() != Arc::as_ptr(snapshot) {
            self.facts = SnapshotFacts::read(snapshot, provider);
            self.source = Arc::downgrade(snapshot);
        }
        &self.facts
    }

    fn label(
        &mut self,
        state: State,
        text: Text<&str>,
        transitioning: bool,
        scope: Scope,
    ) -> Label {
        if !self.key.as_ref().is_some_and(|(old, strings)| {
            old == &state
                && strings.error.as_deref() == text.error
                && strings.provider_error.as_deref() == text.provider_error
                && strings.detail == text.detail
                && strings.failed_task.as_deref() == text.failed_task
        }) {
            self.key = Some((state, text.map(str::to_owned)));
            self.labels = Default::default();
        }
        let slot = &mut self.labels[usize::from(transitioning)][scope as usize];
        slot.get_or_insert_with(|| {
            #[cfg(test)]
            {
                self.builds += 1;
            }
            let (state, _) = self.key.as_ref().unwrap();
            state.label(text, transitioning, scope)
        })
        .clone()
    }
}

impl Runtime {
    pub(super) fn status_children(&self) -> Children {
        self.status
            .borrow_mut()
            .snapshot_facts(&self.snapshot, self.session.launch.provider)
            .children
    }

    /// Which commands go on while the agent does nothing itself.
    pub(super) fn status_background(&self) -> Option<String> {
        self.status
            .borrow_mut()
            .snapshot_facts(&self.snapshot, self.session.launch.provider)
            .background
            .as_deref()
            .map(str::to_owned)
    }

    /// The running steps that the pending approvals are about.
    pub(super) fn asked_steps(&self) -> super::asked_steps::AskedSteps {
        self.status
            .borrow_mut()
            .snapshot_facts(&self.snapshot, self.session.launch.provider)
            .asked_steps
            .clone()
    }

    /// Whether the turn under way was told to stop. Not every provider says
    /// so itself, and none does before the Stop reaches it.
    pub(in crate::app) fn stopping_turn(&self) -> bool {
        self.snapshot.busy
            && (self.snapshot.stopping()
                || self.commands.stopping()
                || self.stop_of_this_turn().is_some())
    }

    /// The Stop pressed here for the turn the snapshot shows.
    fn stop_of_this_turn(&self) -> Option<StoppedTurn> {
        self.stopped_turn
            .filter(|stop| stop.turn == self.snapshot.turn_generation)
    }

    /// Notes that Stop was pressed for `turn`, and looks once more when it
    /// has had time to end.
    pub(super) fn stop_pressed(&mut self, turn: u64) -> Task<Message> {
        let pressed = Instant::now();
        self.stopped_turn = Some(StoppedTurn {
            turn,
            pressed,
            again: self.stopped_turn.is_some_and(|stop| stop.turn == turn),
            overdue: false,
        });
        let target = self.target;
        let patience = self.stop_patience();
        cosmic::task::future(async move {
            tokio::time::sleep(patience).await;
            Message::ChatUi(Action::StopOverdue(target, pressed))
        })
    }

    /// How long the turn under way has to end once it is stopped. Oh My Pi
    /// hears no Stop while it prepares a message, and the turn lasts until it
    /// is known that nothing comes of that.
    pub(super) fn stop_patience(&self) -> Duration {
        let preparing = self.session.launch.provider == Provider::Omp
            && self.commands.outgoing().any(|message| {
                chat::omp_rpc::slash_name(message.prompt.text()).is_some()
                    || message.prompt.attachments.iter().any(|attachment| {
                        attachment.reference.is_some() || chat::is_image_path(&attachment.path)
                    })
            });
        if preparing {
            chat::omp_rpc::STOPPED_PREPARATION_GRACE + STOP_PATIENCE
        } else {
            STOP_PATIENCE
        }
    }

    /// The Stop made at `pressed` has had its time, unless its turn ended or
    /// Stop was pressed again since.
    pub(super) fn stop_overdue(&mut self, pressed: Instant) {
        if let Some(stop) = &mut self.stopped_turn
            && stop.pressed == pressed
        {
            stop.overdue = true;
        }
    }

    /// When Stop was last pressed for the turn under way.
    #[cfg(test)]
    pub(super) fn stop_pressed_at(&self) -> Option<Instant> {
        self.stopped_turn.map(|stop| stop.pressed)
    }

    fn overdue_stop(&self) -> Option<OverdueStop> {
        let stop = self.stop_of_this_turn().filter(|stop| stop.overdue)?;
        // Claude Code is sent no further Stop once it has accepted one, which
        // reads the same as one it is yet to answer.
        let accepted = self.session.launch.provider == Provider::Claude && self.snapshot.stopping();
        Some(if stop.again || accepted || self.commands.stopping() {
            OverdueStop::EndChat
        } else {
            OverdueStop::Again {
                button: !self.composer_has_draft(),
            }
        })
    }

    pub(super) fn status_is_working(&self) -> bool {
        self.snapshot.busy || {
            let children = self.status_children();
            children.working > 0 || children.waiting > 0
        }
    }

    /// Completion requires provider evidence. An unstarted conversation is a
    /// draft; an idle attached one is ready, while an attachment is connecting.
    pub(super) fn conversation_status(&self, transitioning: bool) -> Label {
        self.conversation_status_with_failures(transitioning, true)
    }

    pub(super) fn conversation_status_with_failures(
        &self,
        transitioning: bool,
        include_failures: bool,
    ) -> Label {
        let scope = if include_failures {
            Scope::ChildrenWithFailures
        } else {
            Scope::Children
        };
        self.status_label(transitioning, scope)
    }

    /// The conversation's status for surfaces that list delegated work
    /// separately.
    pub(super) fn own_conversation_status(&self) -> Label {
        self.status_label(false, Scope::Own)
    }

    /// The lead's own status, saying nothing of its subagents, beside rows
    /// or a list that show how they stand.
    pub(super) fn lead_status(&self, transitioning: bool) -> Label {
        self.status_label(transitioning, Scope::Lead)
    }

    fn status_label(&self, transitioning: bool, scope: Scope) -> Label {
        let mut memo = self.status.borrow_mut();
        let (state, text) = self.status_inputs(&mut memo);
        memo.label(state, text, transitioning, scope)
    }

    #[cfg(test)]
    pub(super) fn conversation_status_base(&self, transitioning: bool) -> (Option<Icon>, String) {
        let (state, text) = self.status_inputs(&mut self.status.borrow_mut());
        let (glyph, label) = state.base(
            text,
            transitioning,
            state.errs(text, state.failure(text).as_ref()),
            state.children,
        );
        (glyph, label.to_owned())
    }

    fn status_inputs(&self, memo: &mut Memo) -> (State, Text<&str>) {
        let snapshot = &self.snapshot;
        let &SnapshotFacts {
            wait,
            children,
            first_failed,
            ref background,
            asked_steps: _,
        } = memo.snapshot_facts(snapshot, self.session.launch.provider);
        let working = snapshot.busy || children.working + children.waiting > 0;
        let choosing_attachments = self.choosing_attachments();
        let silently_parked = self.silently_parked();
        let state = State {
            provider: self.session.launch.provider,
            closed: self
                .closed_elsewhere
                .then(|| self.has_unsent_text() || !self.attachments.is_empty()),
            starting: self.queued.is_some(),
            reconnecting: self.disconnected && self.rejoin.follows() && !choosing_attachments,
            choosing_attachments,
            sending: self.on_its_way() && !(working && self.queue_sending()),
            restoring_update: self.start_blocked
                == Some(super::blocked_recovery::Reopen::UpdateRecovery)
                && self.update_wait == super::update_recovery::UpdateWait::Restoring,
            disconnected: self.disconnected,
            exited: snapshot.exited && !silently_parked,
            owns_listener: snapshot.exited
                && !silently_parked
                && self.session.owns_codex_listener(),
            wait,
            limited: self.usage_limit.is_some() || self.goes_on_after_limit(),
            busy: snapshot.busy,
            stopping: self.stopping_turn(),
            overdue_stop: self.overdue_stop(),
            activity: view::activity_label(snapshot),
            finished: snapshot.finished_at.map(|at| {
                self.finished_stamp
                    .as_ref()
                    .filter(|stamp| stamp.at == at)
                    .map_or_else(|| view::TurnOutcome::of(snapshot), |stamp| stamp.outcome)
            }),
            draft: self.is_draft(),
            ready: snapshot.ready || silently_parked,
            children,
            background: background.clone(),
        };
        let text = Text {
            error: diagnostic_key(self.own_error()),
            provider_error: diagnostic_key(snapshot.error.as_deref()),
            detail: snapshot.detail.as_str(),
            failed_task: first_failed
                .filter(|_| children.failed == 1)
                .map(|index| Self::agent_failure_source(&snapshot.subagents[index])),
        };
        (state, text)
    }
}

/// `one` for a single subagent, `many` otherwise.
fn one_or_many(count: usize, one: &'static str, many: &'static str) -> &'static str {
    if count == 1 { one } else { many }
}

/// Status only reads the kind from Failure::parse, which classifies the first
/// 8,192 characters. Keep enough bytes for those characters even in UTF-8, and
/// check notice framing on the entire message before bounding the key.
fn diagnostic_key(message: Option<&str>) -> Option<&str> {
    const MAX_BYTES: usize = 8_192 * 4;
    message
        .filter(|message| !chat::failure::is_notice(message))
        .map(|message| &message[..message.floor_char_boundary(MAX_BYTES)])
}

impl<'a> Text<&'a str> {
    fn reported_errors(self) -> impl Iterator<Item = &'a str> {
        self.error.into_iter().chain(self.provider_error)
    }
}

impl State {
    /// The first failure the conversation reports that status can name.
    fn failure<'a>(&self, text: Text<&'a str>) -> Option<chat::failure::Failure<'a>> {
        text.reported_errors()
            .find_map(|message| chat::failure::Failure::parse(self.provider, message))
    }

    /// Whether the conversation reports an error that still stands: a usage
    /// limit the daemon says has lifted no longer does, though the provider's
    /// report stays until the next turn.
    fn errs(&self, text: Text<&str>, failure: Option<&chat::failure::Failure<'_>>) -> bool {
        text.reported_errors().next().is_some()
            && (self.limited
                || failure
                    .is_none_or(|failure| failure.kind != chat::failure::FailureKind::AccountLimit))
    }

    fn base<'a>(
        &'a self,
        text: Text<&'a str>,
        transitioning: bool,
        errs: bool,
        children: Children,
    ) -> (Option<Icon>, &'a str) {
        // How the conversation's own last turn ended, once it is at rest.
        let settled = match self.finished {
            Some(outcome) => {
                let outcome = outcome.with_error(errs);
                Some((Some(outcome.icon()), outcome.label()))
            }
            None if errs => Some((Some(Icon::Error), "Error")),
            None => None,
        };
        if let Some(retained) = self.closed {
            (
                Some(Icon::Close),
                if retained {
                    "Closed · draft kept"
                } else {
                    "Closed"
                },
            )
        } else if self.starting {
            (Some(Icon::AgentWorking), "Starting")
        } else if self.reconnecting {
            (Some(Icon::AgentWorking), "Reconnecting")
        } else if transitioning {
            (Some(Icon::AgentWorking), "Switching chat")
        } else if self.choosing_attachments {
            (Some(Icon::AgentWorking), "Choosing attachments")
        } else if self.sending {
            (Some(Icon::AgentWorking), "Sending")
        } else if self.restoring_update {
            // As the pane's own notice says it.
            (
                Some(Icon::AgentWorking),
                super::update_recovery::RESTORING_TITLE,
            )
        } else if self.disconnected {
            (Some(Icon::Warning), "Disconnected")
        } else if self.exited && self.owns_listener {
            (Some(Icon::Warning), "Unavailable")
        } else if self.exited {
            (Some(Icon::Warning), "Exited")
        } else if let Some(wait) = self.wait {
            // Said as the tab and sidebar say it.
            let state = crate::sidebar::AttentionState::of_activity(wait)
                .filter(|state| state.waits_on_user())
                .unwrap_or(crate::sidebar::AttentionState::Waiting);
            (state.glyph(), state.look().label)
        } else if self.busy && self.stopping {
            (Some(Icon::AgentWorking), chat::TURN_STOPPING)
        } else if self.busy && chat::is_trying_again(text.detail) {
            // Whatever it was doing waits for this.
            (Some(Icon::AgentWorking), text.detail)
        } else if self.busy && text.detail == chat::WAITING_ON_BACKGROUND_WORK {
            (
                Some(Icon::AgentBackground),
                self.background
                    .as_deref()
                    .unwrap_or(chat::WAITING_ON_BACKGROUND_WORK),
            )
        } else if self.busy {
            (
                Some(Icon::AgentWorking),
                if self.activity != "Working" || text.detail.is_empty() {
                    self.activity
                } else {
                    text.detail
                },
            )
        } else if let Some(failed) = settled.filter(|(glyph, _)| *glyph == Some(Icon::Error)) {
            // The conversation's own failure outranks what its subagents are
            // still doing: their tabs say that.
            failed
        } else if children.waiting > 0 && children.working == 0 {
            (
                Some(Icon::AgentWaiting),
                one_or_many(children.waiting, "Subagent waiting", "Subagents waiting"),
            )
        } else if children.working > 0 {
            (
                Some(Icon::AgentWorking),
                one_or_many(children.working, "Subagent working", "Subagents working"),
            )
        } else if let Some(background) = self.background.as_deref() {
            // At rest, but not done: neither ready nor finished.
            (Some(Icon::AgentBackground), background)
        } else if children.on_background_work > 0 {
            // As its tab, sidebar row and Work card say.
            (
                Some(Icon::AgentBackground),
                one_or_many(
                    children.on_background_work,
                    "Subagent waiting on background work",
                    "Subagents waiting on background work",
                ),
            )
        } else if let Some(settled) = settled {
            settled
        } else if self.draft {
            (None, "Draft")
        } else if self.ready {
            (None, "Ready")
        } else {
            (Some(Icon::AgentWorking), "Connecting")
        }
    }

    fn label(&self, text: Text<&str>, transitioning: bool, scope: Scope) -> Label {
        let active = self.failure(text);
        let children = if matches!(scope, Scope::Lead) {
            Children::default()
        } else {
            self.children
        };
        let (glyph, label) = self.base(
            text,
            transitioning,
            self.errs(text, active.as_ref()),
            children,
        );
        if self.closed.is_some()
            || self.starting
            || transitioning
            || self.choosing_attachments
            || self.sending
            || self.restoring_update
            || self.disconnected
            || self.exited
        {
            return (glyph, label.to_owned());
        }
        // The way back from a subagent has room only for the state itself.
        let label = match self.overdue_stop {
            Some(overdue) if label == chat::TURN_STOPPING && !matches!(scope, Scope::Own) => {
                Cow::Owned(overdue.words(self.provider))
            }
            _ => Cow::Borrowed(label),
        };
        let Children {
            working,
            waiting,
            on_background_work,
            failed,
        } = if matches!(scope, Scope::Own) {
            Children::default()
        } else if self.background.is_some() {
            // Naming the commands says what those subagents wait for.
            Children {
                on_background_work: 0,
                ..children
            }
        } else {
            children
        };
        // A usage limit is said as the tab says it, and only while it holds
        // as the daemon judges it, so the two never disagree. A wait outranks
        // it there, so it does here too. When it resets is said where the
        // conversation says what it waits for.
        let limited = self.limited && self.wait.is_none();
        let limit_label = limited.then(|| {
            crate::sidebar::AttentionState::Limited
                .look()
                .label
                .to_owned()
        });
        // The person is asked for something, which a failure doesn't hide,
        // but for one that their answer can't go anywhere past.
        let named = active.as_ref().filter(|failure| {
            self.wait.is_none() || failure.kind == chat::failure::FailureKind::Authentication
        });
        let failure_label = named.and_then(|failure| match failure.kind {
            // Said above while it holds; one that has lifted is no failure.
            chat::failure::FailureKind::AccountLimit => None,
            chat::failure::FailureKind::Authentication => Some("Sign-in required"),
            chat::failure::FailureKind::NoAllowance => Some("No usage allowance"),
            chat::failure::FailureKind::Capacity => Some("Provider at capacity"),
            chat::failure::FailureKind::Connection => Some("Connection interrupted"),
            chat::failure::FailureKind::Interrupted => Some("Interrupted"),
            chat::failure::FailureKind::OutOfMemory => Some("Stopped: out of memory"),
            // The agent carried on; its notice is in the transcript.
            chat::failure::FailureKind::CommandOutOfMemory => None,
            chat::failure::FailureKind::Exited => Some("Stopped unexpectedly"),
            chat::failure::FailureKind::Unresponsive => Some("Not responding"),
        });
        let mut parts = Vec::new();
        if let Some(label) = limit_label.or(failure_label.map(str::to_owned)) {
            parts.push(label);
        } else if self.busy
            || self.wait.is_some()
            || (working == 0 && waiting == 0 && on_background_work == 0 && failed == 0)
        {
            parts.push(label.into_owned());
        }
        // Neither a failure nor a subagent's hides that commands go on.
        if let Some(background) = self.background.as_deref()
            && parts.iter().all(|part| part != background)
        {
            parts.push(background.to_owned());
        }
        let mut agent_parts = Vec::new();
        if working > 0 {
            agent_parts.push(format!(
                "{working} {} working",
                if working == 1 {
                    "subagent"
                } else {
                    "subagents"
                }
            ));
        }
        if waiting > 0 {
            agent_parts.push(if agent_parts.is_empty() {
                format!(
                    "{waiting} {} waiting",
                    if waiting == 1 {
                        "subagent"
                    } else {
                        "subagents"
                    }
                )
            } else {
                format!("{waiting} waiting")
            });
        }
        if on_background_work > 0 {
            agent_parts.push(if agent_parts.is_empty() {
                format!(
                    "{on_background_work} {} waiting on background work",
                    if on_background_work == 1 {
                        "subagent"
                    } else {
                        "subagents"
                    }
                )
            } else {
                format!("{on_background_work} waiting on background work")
            });
        }
        parts.extend(agent_parts);
        if matches!(scope, Scope::ChildrenWithFailures) && failed > 0 {
            parts.push(match text.failed_task {
                Some(task) => format!("1 failed: {}", reasoning::one_line(task)),
                None => format!("{failed} failed"),
            });
        }
        if working + waiting + on_background_work + failed > 0 || failure_label.is_some() || limited
        {
            return (
                if limited {
                    // A usage limit waits on a reset or another account,
                    // not on a fix: the limit's own mark, not a failure's,
                    // and the tab's, which a limit outranks work on too.
                    crate::sidebar::AttentionState::Limited.glyph()
                } else if working > 0 || self.busy {
                    Some(Icon::AgentWorking)
                } else if failure_label.is_some() || failed > 0 {
                    Some(Icon::Error)
                } else if waiting > 0 {
                    // The conversation's own wait says what it waits for;
                    // a subagent's alone is unnamed.
                    glyph
                        .filter(|glyph| {
                            crate::sidebar::AttentionState::of_glyph(*glyph)
                                .is_some_and(crate::sidebar::AttentionState::waits_on_user)
                        })
                        .or(Some(Icon::AgentWaiting))
                } else {
                    None
                },
                parts.join(" · "),
            );
        }
        (glyph, parts.join(" · "))
    }
}
