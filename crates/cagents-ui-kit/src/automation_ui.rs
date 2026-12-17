//! Window-local drafts and paged views of daemon-owned automations. Every
//! mutation carries the revision shown to the reader; confirmation retains an
//! immutable launch description, never a reference to a changing editor.
use crate::question::Question;
use crate::{
    account::AccountId,
    agent::Provider,
    agent_execution::{Agent, Origin, Spec, Surface, Target},
    automations::{
        Automation, Definition, Firing, HistoryCursor, PromptScope, Request, Response, RunDetail,
        Schedule, SchedulePattern, SessionMode, Summary, Visibility, When, builtin,
        prompts::{Decision, Outcome},
    },
    design::space,
    ui_controls::Calendar,
};
use cosmic::{
    Element,
    iced::{Alignment, Length, widget::text_editor},
    widget,
};
use std::{
    borrow::Cow,
    collections::{BTreeMap, BTreeSet, HashMap},
};
use uuid::Uuid;

const PAGE: usize = 50;
/// How many of an automation's newest lifecycle receipts are read to find
/// why it was paused: enough to reach past the edits made since.
const PAUSE_CAUSE_EVENTS: usize = 20;
/// Narrower than this, the header's primary command is drawn as an icon so
/// the header keeps one row.
const COMPACT_HEADER_WIDTH: f32 = 440.0;
/// From this width the automation list sits beside the selection.
const SIDE_BY_SIDE_WIDTH: f32 = 700.0;
const LIST_WIDTH: f32 = 240.0;
/// The most of a narrow pane's height the stacked list takes from the
/// selection below it, including short split panes.
const STACKED_LIST_SHARE: f32 = 0.4;
const SCHEDULES: [&str; 5] = ["Hourly", "Daily", "Weekdays", "Weekly", "Cron"];
/// What can start an automation's runs, as the editor offers it.
const TRIGGERS: [&str; 2] = ["On a schedule", "When an agent asks for permission"];
/// The editor's index of a run started by a permission prompt.
const PERMISSION_PROMPT: usize = 1;
const SCOPES: [PromptScope; 2] = [PromptScope::Everywhere, PromptScope::Project];
/// The reuse times the editor offers, in minutes; `None` keeps the agent for
/// as long as it stays open. A saved time not among them is offered too.
const REUSE_TIMES: [Option<u32>; 7] = [
    None,
    Some(15),
    Some(30),
    Some(60),
    Some(4 * 60),
    Some(24 * 60),
    Some(7 * 24 * 60),
];

/// A reuse time as the editor and an automation's page say it.
pub fn reuse_time_label(minutes: Option<u32>) -> String {
    const DAY: u32 = 24 * 60;
    let plural =
        |count: u32, unit: &str| format!("{count} {unit}{}", if count == 1 { "" } else { "s" });
    match minutes {
        None => "Never".into(),
        Some(minutes) if minutes % (7 * DAY) == 0 => plural(minutes / (7 * DAY), "week"),
        Some(minutes) if minutes % DAY == 0 => plural(minutes / DAY, "day"),
        Some(minutes) if minutes % 60 == 0 => plural(minutes / 60, "hour"),
        Some(minutes) => plural(minutes, "minute"),
    }
}
/// The decisions an answering automation's page shows until all are asked
/// for.
const RECENT_DECISIONS: usize = 10;
const WEEKDAYS: [&str; 7] = [
    "Monday",
    "Tuesday",
    "Wednesday",
    "Thursday",
    "Friday",
    "Saturday",
    "Sunday",
];

#[derive(Debug, Clone)]
pub struct TargetChoice {
    pub label: String,
    pub target: Target,
    /// The account each provider's new work in this directory uses: the
    /// project's own choice, or else the application default.
    pub defaults: BTreeMap<Provider, AccountId>,
}
#[derive(Debug, Clone)]
pub struct AccountChoice {
    pub label: String,
    pub provider: Provider,
    pub id: AccountId,
}

pub use crate::launch_form::{ModelChoice, Models};
use crate::launch_form::{ModelSelection, PROVIDERS as AUTOMATION_PROVIDERS};

#[derive(Debug, Clone, Copy)]
pub enum Field {
    Name,
    Model,
    Permission,
    Timezone,
    Hour,
    Minute,
    Cron,
    Timeout,
}

#[derive(Debug, Clone)]
pub enum Action {
    Browse,
    /// Leaves the open run for the automation or history it was opened from.
    CloseRun,
    /// Reads what is shown again, in the background: the daemon said
    /// automations changed, or a read failed and is tried again.
    Tick,
    /// Reads what is shown again at once, where a read failed: it is tried
    /// again by itself too, but the person is waiting on it.
    Refresh,
    More,
    Search(String),
    New,
    Select(Uuid),
    Edit,
    CancelEdit,
    KeepDraft(u64),
    DiscardDraft(u64),
    Save,
    Field(Field, String),
    Provider(usize),
    Account(usize),
    Model(ModelChoice),
    Effort(Option<String>),
    Target(usize),
    /// Chooses what starts its runs, from [`TRIGGERS`].
    Trigger(usize),
    /// Chooses whose prompts it answers, from [`SCOPES`].
    Scope(usize),
    Schedule(usize),
    Weekday(usize),
    ShowAgent(bool),
    Reuse(bool),
    /// Chooses how long its agent stays for the next run, from
    /// [`Draft::reuse_times`].
    ReuseTime(usize),
    Precheck(bool),
    ToggleAdvanced,
    /// Shows or hides the selected automation's instructions and launch
    /// settings, which fold beneath its actions.
    ToggleLaunchSettings,
    Prompt(text_editor::Action),
    PromptCursor(text_editor::Cursor),
    Shell(text_editor::Action),
    ShellCursor(text_editor::Cursor),
    Enable,
    Pause,
    RunNow,
    Remove,
    /// Opens the selected built-in in the editor with its current default
    /// filled in, to save over the person's edits.
    RestoreDefault,
    /// Opens a new automation from the built-in with this key, to add it
    /// back after it was removed.
    AddBuiltin(&'static str),
    /// Shows every decision the selected automation kept about prompts, or
    /// only the latest again.
    AllDecisions(bool),
    /// Opens the session a decision answered. The application handles it.
    OpenPromptSession(crate::model::TerminalId),
    Confirm(u64),
    CancelConfirmation,
    History,
    AllHistory,
    MoreHistory,
    /// Shows or hides the open automation's lifecycle receipts, which are
    /// read as they open and kept current while they show.
    Lifecycle,
    MoreLifecycle,
    Run(Uuid),
    InspectRun(crate::model::RunId),
    CancelRun,
    OpenSession,
    /// Shows the pane's Commands view, which the application draws.
    ShowCommands,
    Received {
        sequence: u64,
        result: std::sync::Arc<Result<Response, String>>,
    },
}

impl Action {
    pub fn answers_draft_dialog(&self) -> bool {
        matches!(self, Self::KeepDraft(_) | Self::DiscardDraft(_))
    }
    pub fn background(&self) -> bool {
        matches!(self, Self::Received { .. } | Self::Tick)
    }
}

// Returned by `update` and consumed at once, so boxing would only add allocations.
#[allow(clippy::large_enum_variant)]
pub enum Effect {
    Request { sequence: u64, request: Request },
    OpenRun(RunDetail),
    ReadRun(RunRead),
}

/// Run history can reopen a retained chat or a live terminal.
pub fn openable_run_agent(detail: &RunDetail) -> Option<&Agent> {
    run_agent_for_open(detail).ok()
}

fn run_agent_for_open(detail: &RunDetail) -> Result<&Agent, &'static str> {
    use crate::agent_execution::HostedSession;

    let active = detail.firing.state.is_active();
    let finished = !active
        || detail
            .run
            .as_ref()
            .is_some_and(|run| run.state.is_terminal());
    let agent = detail.agent.as_ref().ok_or(if active {
        "The agent is still starting."
    } else {
        "This run has no conversation."
    })?;
    if agent.closed {
        return Err("The agent was closed.");
    }
    if agent.origin
        != (Origin::Automation {
            id: detail.firing.automation,
        })
    {
        return Err("The agent is unavailable.");
    }
    if agent.spec.surface == Surface::Terminal {
        if detail.definition.session_mode == SessionMode::Fresh && finished {
            return Err("This run's terminal has ended.");
        }
        if agent
            .console
            .as_ref()
            .and_then(|console| console.continuity.live_proof())
            .is_none_or(|proof| !proof.is_complete())
        {
            return Err(if active {
                "The terminal is still starting."
            } else {
                "The terminal is unavailable."
            });
        }
    } else {
        let Some(source) = agent
            .session
            .as_ref()
            .filter(|source| source.has_complete_proof())
        else {
            return Err(if active {
                "The conversation is still starting."
            } else {
                "This run has no saved conversation."
            });
        };
        if let HostedSession::Chat(session) = source
            && session.launch.provider.keeps_history_by_session_id()
            && session.launch.session_id.is_none()
            && finished
        {
            return Err("This run has no saved conversation.");
        }
    }
    Ok(agent)
}

fn can_cancel_run(detail: &RunDetail) -> bool {
    detail.firing.state.is_active() && !detail.chat_detached
}

/// The execution state shown by an explicit receipt open.
#[derive(Clone, Copy, PartialEq, Eq)]
pub struct RunRead {
    firing: Uuid,
    pub id: crate::model::RunId,
    pub revision: u64,
    pub state: crate::agent_execution::State,
}

impl RunRead {
    fn from_detail(detail: &RunDetail) -> Option<Self> {
        use crate::{agent_execution::State as RunState, automations::FiringState};

        let run = detail.run.as_ref()?;
        // History's status can lag execution. This receipt has only shown
        // an outcome edge once the firing displays that state.
        let displayed = matches!(
            (run.state, detail.firing.state),
            (RunState::Accepted, FiringState::Accepted)
                | (RunState::Running, FiringState::Running)
                | (RunState::Waiting, FiringState::Waiting)
                | (RunState::Succeeded, FiringState::Succeeded)
                | (RunState::Failed, FiringState::Failed)
                | (RunState::Cancelled, FiringState::Cancelled)
                | (RunState::Interrupted, FiringState::Interrupted)
        );
        (displayed && detail.firing.run == Some(run.id)).then_some(Self {
            firing: detail.firing.id,
            id: run.id,
            revision: run.revision,
            state: run.state,
        })
    }
}

/// A request in flight. `Reload` rereads the open automation for a retry,
/// then replaces its history with the newest page.
#[derive(Clone, Copy)]
enum Pending {
    List {
        append: bool,
    },
    Show,
    Reload,
    Save,
    Mutate,
    History {
        append: bool,
    },
    Lifecycle {
        id: Uuid,
        append: bool,
    },
    /// The open automation's newest lifecycle receipts, read by themselves
    /// to say why the system paused it; see [`State::read_pause_cause`].
    PauseCause {
        id: Uuid,
        updated_ms: u64,
    },
    RefreshList,
    RefreshLoadedList(LoadedListRefresh),
    RefreshAutomation,
    RefreshHistory {
        scope: Option<Uuid>,
    },
    /// The newest lifecycle receipts of the open automation whose receipts
    /// show, read again by the poll.
    RefreshLifecycle {
        id: Uuid,
    },
    RefreshRun {
        background: bool,
    },
    RefreshOlderHistory {
        refresh: HistoryRefresh,
        before: Option<HistoryKey>,
    },
    ViewRun,
    OpenRun,
    /// What the selected automation decided about permission prompts.
    Decisions {
        id: Uuid,
    },
}

impl Pending {
    fn command(self) -> bool {
        matches!(self, Self::Save | Self::Mutate | Self::OpenRun)
    }

    fn background_read(self) -> bool {
        matches!(
            self,
            Self::RefreshList
                | Self::RefreshLoadedList(_)
                | Self::PauseCause { .. }
                | Self::RefreshAutomation
                | Self::RefreshHistory { .. }
                | Self::RefreshLifecycle { .. }
                | Self::RefreshRun { background: true }
                | Self::RefreshOlderHistory { .. }
                | Self::Decisions { .. }
        )
    }
}

/// What an automation that answers permission prompts decided, as its page
/// shows it.
struct Decisions {
    automation: Uuid,
    /// Every decision kept is shown, rather than the latest.
    all: bool,
    /// `None` until read.
    list: Option<Vec<Decision>>,
    /// Why the last read failed.
    error: Option<String>,
}

/// One bounded read through the UUID range the reader explicitly loaded.
/// This is a cursor, not a snapshot or a promise about refresh latency.
#[derive(Clone, Copy)]
struct LoadedListRefresh {
    after: Option<Uuid>,
    through: Uuid,
}

type HistoryKey = (u64, Uuid);

/// A finite read through the reader's loaded history, not a server snapshot.
/// Both endpoints are actual firing keys; neither is a manual paging cursor.
#[derive(Clone, Copy)]
struct HistoryRefresh {
    scope: Option<Uuid>,
    before: HistoryKey,
    through: HistoryKey,
}

fn history_key(firing: &Firing) -> HistoryKey {
    (firing.created_ms, firing.id)
}

fn history_cursor(key: HistoryKey) -> HistoryCursor {
    HistoryCursor {
        created_ms: key.0,
        id: key.1,
    }
}

/// History's public cursor is a structured exclusive key, not a capability.
/// Canonical UUID text order equals its unsigned 128-bit order. Derive the
/// tight inclusive bound for a real loaded candidate, skipping unrequested
/// newer history. None is the unbounded upper end for the maximal SQL key.
fn including_history_key(key: HistoryKey) -> Result<Option<HistoryKey>, &'static str> {
    i64::try_from(key.0)
        .map_err(|_| "The loaded run history timestamp is outside the supported range")?;
    Ok(if let Some(id) = key.1.as_u128().checked_add(1) {
        Some((key.0, Uuid::from_u128(id)))
    } else if key.0 < i64::MAX as u64 {
        Some((key.0 + 1, Uuid::nil()))
    } else {
        None
    })
}

struct Confirmation {
    generation: u64,
    automation: Automation,
    request: Request,
    question: Question,
}

#[derive(PartialEq, Eq)]
struct DraftValues {
    name: String,
    model: String,
    effort: Option<String>,
    permission: String,
    timezone: String,
    hour: String,
    minute: String,
    cron: String,
    timeout: String,
    provider: usize,
    account: Option<usize>,
    target: Option<usize>,
    trigger: usize,
    scope: PromptScope,
    schedule: usize,
    weekday: usize,
    visibility: Visibility,
    reuse: bool,
    reuse_minutes: Option<u32>,
    precheck: bool,
    prompt: String,
    shell: String,
}

pub struct Draft {
    baseline: Option<DraftValues>,
    base: Option<(Uuid, u64)>,
    name: String,
    /// The model and reasoning effort, for the chosen provider.
    launch: ModelSelection,
    permission: String,
    timezone: String,
    /// The saved automation's timezone exactly as stored. The daemon treats
    /// any change in its spelling as a material edit, so the same zone typed
    /// in another case saves this string unchanged.
    loaded_timezone: Option<String>,
    /// Zones suggested for the typed timezone, or `None` once it resolves;
    /// recomputed when the timezone changes rather than on every redraw.
    timezone_matches: Option<Vec<&'static str>>,
    hour: String,
    minute: String,
    cron: String,
    timeout: String,
    provider: usize,
    account: Option<usize>,
    /// Whether the account was picked, or saved, rather than preselected as
    /// the target's default; a preselection follows the provider and target.
    account_chosen: bool,
    target: Option<usize>,
    /// What starts its runs: an index into [`TRIGGERS`].
    trigger: usize,
    /// Whose prompts it answers, when a permission prompt starts it.
    scope: PromptScope,
    schedule: usize,
    weekday: usize,
    visibility: Visibility,
    reuse: bool,
    /// How long its agent stays for the next run, when it reuses one.
    reuse_minutes: Option<u32>,
    precheck: bool,
    advanced: bool,
    /// The built-in it began as, which saving keeps.
    builtin: Option<builtin::Reference>,
    prompt: text_editor::Content<cosmic::Renderer>,
    shell: text_editor::Content<cosmic::Renderer>,
    // Indices are frozen against the options with which this draft opened.
    targets: Vec<TargetChoice>,
    accounts: Vec<AccountChoice>,
    /// The editor creates chat automations and offers no choice of surface;
    /// a saved terminal automation keeps its own, so editing it here neither
    /// converts it nor counts as a change to how it launches.
    surface: Surface,
}

impl Draft {
    fn new(
        targets: &[TargetChoice],
        accounts: &[AccountChoice],
        existing: Option<&Automation>,
    ) -> Self {
        let mut value = Self {
            baseline: None,
            base: None,
            name: String::new(),
            launch: ModelSelection::default(),
            permission: String::new(),
            timezone: crate::automations::schedule::system_timezone()
                .unwrap_or_else(|| "UTC".into()),
            loaded_timezone: None,
            timezone_matches: None,
            hour: "9".into(),
            minute: "0".into(),
            cron: "0 9 * * 1-5".into(),
            timeout: "30".into(),
            provider: 0,
            account: None,
            account_chosen: false,
            target: (!targets.is_empty()).then_some(0),
            trigger: 0,
            scope: PromptScope::default(),
            builtin: None,
            schedule: 1,
            weekday: 0,
            visibility: Visibility::Headfull,
            reuse: false,
            reuse_minutes: None,
            precheck: false,
            advanced: false,
            prompt: text_editor::Content::new(),
            shell: text_editor::Content::new(),
            targets: targets.to_vec(),
            accounts: accounts.to_vec(),
            surface: Surface::Chat,
        };
        if let Some(automation) = existing {
            value.base = Some((automation.id, automation.revision));
            value.fill(&automation.definition);
        }
        value.preselect_account();
        value.refresh_timezone_matches();
        value.baseline = Some(value.values());
        value
    }

    /// Shows `definition` in the draft's fields.
    fn fill(&mut self, definition: &Definition) {
        self.surface = definition.agent.surface;
        self.name = definition.name.clone();
        self.launch = ModelSelection::saved(
            definition.agent.model.as_deref(),
            definition.agent.reasoning_effort.as_deref(),
        );
        self.permission = definition.agent.permission_mode.clone().unwrap_or_default();
        self.advanced = (!self.permission.is_empty() && !definition.when.is_event())
            || definition.precheck.is_some();
        self.provider = provider_index(definition.agent.provider).unwrap_or_default();
        self.account = self
            .accounts
            .iter()
            .position(|entry| Some(&entry.id) == definition.agent.account.as_ref());
        // A saved account is never replaced by a default, even when absent;
        // a built-in's default names none, so the target's is chosen.
        self.account_chosen = definition.agent.account.is_some();
        self.target = self
            .targets
            .iter()
            .position(|entry| entry.target == definition.agent.target);
        // A removed worktree remains visible as the old choice, but its
        // next save/enable is revalidated by the daemon and can fail.
        if self.target.is_none() {
            self.target = Some(self.targets.len());
            self.targets.push(TargetChoice {
                label: format!(
                    "{} (saved target)",
                    crate::ui_controls::display_path(&definition.agent.target.directory)
                ),
                target: definition.agent.target.clone(),
                defaults: BTreeMap::new(),
            });
        }
        self.visibility = definition.visibility.unwrap_or_default();
        self.reuse = definition.session_mode == SessionMode::Reuse;
        self.reuse_minutes = definition.reuse_minutes;
        self.prompt = text_editor::Content::with_text(&definition.prompt);
        self.builtin = definition.builtin.clone();
        self.precheck = definition.precheck.is_some();
        if let Some(precheck) = &definition.precheck {
            self.shell = text_editor::Content::with_text(&precheck.command);
            self.timeout = precheck.timeout_seconds.to_string();
        }
        let schedule = match &definition.when {
            When::Schedule(schedule) => schedule,
            When::PermissionPrompt { scope } => {
                self.trigger = PERMISSION_PROMPT;
                self.scope = *scope;
                return;
            }
        };
        self.trigger = 0;
        self.timezone = schedule.timezone.clone();
        self.loaded_timezone = Some(schedule.timezone.clone());
        match &schedule.pattern {
            SchedulePattern::Hourly { minute } => {
                self.schedule = 0;
                self.minute = minute.to_string();
            }
            SchedulePattern::Daily { hour, minute } => {
                self.schedule = 1;
                self.hour = hour.to_string();
                self.minute = minute.to_string();
            }
            SchedulePattern::Weekdays { hour, minute } => {
                self.schedule = 2;
                self.hour = hour.to_string();
                self.minute = minute.to_string();
            }
            SchedulePattern::Weekly {
                weekday,
                hour,
                minute,
            } => {
                self.schedule = 3;
                self.weekday = usize::from(*weekday).saturating_sub(1);
                self.hour = hour.to_string();
                self.minute = minute.to_string();
            }
            SchedulePattern::Cron { expression } => {
                self.schedule = 4;
                self.cron = expression.clone();
            }
        }
    }

    /// Starts a new draft on the provider at `index` rather than the first,
    /// as though it had opened there: nothing is yet changed.
    fn start_on(&mut self, index: usize, models: &Models) {
        self.provider = index;
        self.preselect_account();
        self.choose_model(ModelChoice::Default, models);
        self.baseline = Some(self.values());
    }

    /// The indices of the providers the editor offers. One turned off stays
    /// listed for the automation saved on it, so editing it neither silently
    /// changes it nor loses the way back, and while it is the one chosen.
    fn offered_providers(&self, turned_off: &BTreeSet<Provider>) -> Vec<usize> {
        let saved = self
            .base
            .and(self.baseline.as_ref())
            .map(|baseline| baseline.provider);
        (0..AUTOMATION_PROVIDERS.len())
            .filter(|index| {
                *index == self.provider
                    || Some(*index) == saved
                    || !turned_off.contains(&AUTOMATION_PROVIDERS[*index])
                        // One that answers prompts runs read-only, which only
                        // some providers can.
                        && (!self.answers_prompts()
                            || crate::automations::prompts::read_only_mode(
                                AUTOMATION_PROVIDERS[*index],
                            )
                            .is_some())
            })
            .collect()
    }

    fn values(&self) -> DraftValues {
        DraftValues {
            name: self.name.clone(),
            model: self.launch.model.clone(),
            effort: self.launch.effort.clone(),
            permission: self.permission.clone(),
            timezone: self.timezone.clone(),
            hour: self.hour.clone(),
            minute: self.minute.clone(),
            cron: self.cron.clone(),
            timeout: self.timeout.clone(),
            provider: self.provider,
            account: self.account,
            target: self.target,
            trigger: self.trigger,
            scope: self.scope,
            schedule: self.schedule,
            weekday: self.weekday,
            visibility: self.visibility,
            reuse: self.reuse,
            reuse_minutes: self.reuse_minutes,
            precheck: self.precheck,
            prompt: self.prompt.text(),
            shell: self.shell.text(),
        }
    }
    /// The reuse times offered: [`REUSE_TIMES`], with the saved and chosen
    /// times when neither is among them, shortest first after "Never".
    fn reuse_times(&self) -> Vec<Option<u32>> {
        let mut times = REUSE_TIMES.to_vec();
        let saved = self
            .baseline
            .as_ref()
            .and_then(|values| values.reuse_minutes);
        for time in [saved, self.reuse_minutes] {
            if !times.contains(&time) {
                times.push(time);
            }
        }
        times.sort();
        times
    }

    /// Whether a permission prompt starts its runs, rather than a schedule.
    fn answers_prompts(&self) -> bool {
        self.trigger == PERMISSION_PROMPT
    }

    /// A new automation from the built-in `key`'s current default, in the
    /// first target offered.
    fn from_builtin(
        targets: &[TargetChoice],
        accounts: &[AccountChoice],
        key: &str,
    ) -> Option<Self> {
        let mut draft = Self::new(targets, accounts, None);
        let target = targets.first()?.target.clone();
        draft.fill(&builtin::default(key, target)?);
        draft.preselect_account();
        draft.baseline = Some(draft.values());
        Some(draft)
    }

    /// Shows the built-in's current default in place of the person's edits,
    /// keeping where it runs, its account, how it is shown and a reuse time
    /// the person chose, as an upgrade would. Saving it is the restore.
    fn restore_default(&mut self) -> bool {
        let Some(reference) = self.builtin.clone() else {
            return false;
        };
        let Some(target) = self
            .target
            .and_then(|index| self.targets.get(index))
            .map(|target| target.target.clone())
        else {
            return false;
        };
        let Some(default) = builtin::default(&reference.key, target.clone()) else {
            return false;
        };
        let reuse_minutes =
            builtin::chose_reuse_time(&reference, target, self.reuse, self.reuse_minutes)
                .then_some(self.reuse_minutes);
        let (account, chosen, visibility) = (self.account, self.account_chosen, self.visibility);
        self.fill(&default);
        self.account = account;
        self.account_chosen = chosen;
        self.visibility = visibility;
        if let Some(minutes) = reuse_minutes
            && self.reuse
        {
            self.reuse_minutes = minutes;
        }
        self.preselect_account();
        true
    }

    fn dirty(&self) -> bool {
        self.baseline
            .as_ref()
            .is_some_and(|baseline| self.values() != *baseline)
    }

    /// Suggestions for the typed timezone; none once it names a zone.
    fn refresh_timezone_matches(&mut self) {
        let query = self.timezone.trim();
        self.timezone_matches = jiff::tz::db()
            .get(query)
            .is_err()
            .then(|| timezone_matches(query, 6));
    }

    /// Unless the reader picked one, the account is the target's default for
    /// the provider, as a new conversation there would use, or the provider's
    /// only account.
    fn preselect_account(&mut self) {
        if self.account_chosen {
            return;
        }
        let provider = provider(self.provider);
        let default = self
            .target
            .and_then(|index| self.targets.get(index))
            .and_then(|target| target.defaults.get(&provider));
        let mut candidates = self
            .accounts
            .iter()
            .enumerate()
            .filter(|(_, account)| account.provider == provider);
        let only = candidates.clone().nth(1).is_none();
        self.account = candidates
            .clone()
            .find(|(_, account)| Some(&account.id) == default)
            .or_else(|| candidates.next().filter(|_| only))
            .map(|(index, _)| index);
    }

    #[cfg(test)]
    fn custom(&self, models: &Models) -> bool {
        self.launch.is_custom(provider(self.provider), models)
    }

    #[cfg(test)]
    fn efforts(&self, models: &Models) -> Vec<String> {
        self.launch.efforts(provider(self.provider), models)
    }

    fn choose_model(&mut self, choice: ModelChoice, models: &Models) {
        self.launch.choose(choice, provider(self.provider), models);
    }

    /// The schedule as entered, with a timezone the database knows. The daemon
    /// checks the same again when saving.
    fn schedule(&self) -> Result<Schedule, String> {
        let parse = |text: &str, label: &str| {
            text.trim()
                .parse::<u8>()
                .map_err(|_| format!("Enter a valid {label}"))
        };
        let pattern = match self.schedule {
            0 => SchedulePattern::Hourly {
                minute: parse(&self.minute, "minute")?,
            },
            1 => SchedulePattern::Daily {
                hour: parse(&self.hour, "hour")?,
                minute: parse(&self.minute, "minute")?,
            },
            2 => SchedulePattern::Weekdays {
                hour: parse(&self.hour, "hour")?,
                minute: parse(&self.minute, "minute")?,
            },
            3 => SchedulePattern::Weekly {
                weekday: self.weekday as u8 + 1,
                hour: parse(&self.hour, "hour")?,
                minute: parse(&self.minute, "minute")?,
            },
            _ => SchedulePattern::Cron {
                expression: self.cron.clone(),
            },
        };
        pattern.expression()?;
        let typed = self.timezone.trim();
        // The daemon resolves the zone the same way, ignoring case; the saved
        // name is the database's own spelling of it, except that the saved
        // automation's zone keeps its stored spelling so an unchanged zone is
        // not a material edit.
        let zone = jiff::tz::db()
            .get(typed)
            .map_err(|_| format!("Choose a timezone from the list; {typed:?} is not one"))?;
        let timezone = match &self.loaded_timezone {
            Some(loaded) if loaded.trim().eq_ignore_ascii_case(typed) => loaded.clone(),
            _ => zone.iana_name().unwrap_or(typed).into(),
        };
        Ok(Schedule { pattern, timezone })
    }

    fn definition(&self, models: &Models) -> Result<Definition, String> {
        self.launch.check(provider(self.provider), models)?;
        let when = if self.answers_prompts() {
            When::PermissionPrompt { scope: self.scope }
        } else {
            When::Schedule(self.schedule()?)
        };
        let account = self
            .account
            .and_then(|index| self.accounts.get(index))
            .filter(|account| account.provider == provider(self.provider))
            .ok_or("Choose an explicit provider account")?;
        let target = self
            .target
            .and_then(|index| self.targets.get(index))
            .ok_or("Choose an open project and working directory")?;
        let value = Definition {
            name: self.name.trim().into(),
            prompt: self.prompt.text(),
            agent: Spec {
                provider: provider(self.provider),
                account: Some(account.id.clone()),
                target: target.target.clone(),
                surface: self.surface,
                model: self.launch.model(),
                // One that answers prompts runs in the provider's read-only
                // mode, which the editor shows rather than offers.
                permission_mode: if self.answers_prompts() {
                    crate::automations::prompts::read_only_mode(provider(self.provider))
                        .map(Into::into)
                } else {
                    optional(&self.permission)
                },
                reasoning_effort: self.launch.effort.clone(),
            },
            when,
            visibility: Some(self.visibility),
            session_mode: if self.reuse {
                SessionMode::Reuse
            } else {
                SessionMode::Fresh
            },
            reuse_minutes: self.reuse_minutes.filter(|_| self.reuse),
            precheck: if self.precheck && !self.answers_prompts() {
                Some(crate::automations::Precheck {
                    command: self.shell.text(),
                    timeout_seconds: self
                        .timeout
                        .parse()
                        .map_err(|_| "Enter a valid precheck timeout")?,
                })
            } else {
                None
            },
            builtin: self.builtin.clone(),
        };
        value.validate()?;
        Ok(value)
    }
}

#[derive(Default, Debug, PartialEq, Eq)]
enum HistoryStatus {
    #[default]
    Unrequested,
    Loading,
    Loaded,
    /// Keeps its message, so the history states its own failure.
    Failed(String),
}

/// Whether the automation list has been read. A failure keeps its message,
/// so the list states its own failure and not a later one's.
#[derive(Default, Debug, PartialEq, Eq)]
enum ListStatus {
    #[default]
    Unread,
    Loaded,
    Failed(String),
}

/// The pane's three peer views. A run opened from Automations or Run history
/// stays inside it, so leaving the run returns there. Commands is drawn by
/// [`crate::command_ui`], which heads it with the same [`section_tabs`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Section {
    Automations,
    RunHistory,
    Commands,
}

impl Section {
    const ALL: [Self; 3] = [Self::Automations, Self::RunHistory, Self::Commands];

    fn label(self) -> &'static str {
        match self {
            Self::Automations => "Automations",
            Self::RunHistory => "Run history",
            Self::Commands => "Commands",
        }
    }

    /// The tab's accessible name and tooltip, given how many commands agents
    /// asked to save are waiting for approval.
    fn description(self, waiting: usize) -> Cow<'static, str> {
        match self {
            Self::Automations => "Automations and their schedules".into(),
            Self::RunHistory => "Runs of every automation, including removed ones".into(),
            Self::Commands if waiting > 0 => {
                format!("Saved commands, {waiting} waiting for approval").into()
            }
            Self::Commands => "Saved commands".into(),
        }
    }

    /// The current tab's accessible name and tooltip while something is open
    /// beneath it, which choosing the tab leaves.
    fn back(self) -> &'static str {
        match self {
            Self::Automations => "Back to the automation list",
            Self::RunHistory => "Back to Run history",
            Self::Commands => "Back to commands",
        }
    }

    /// What shows this view, raised to this pane; the application answers
    /// [`Action::ShowCommands`] by swapping in the Commands view.
    pub fn enter(self) -> Action {
        match self {
            Self::Automations => Action::Browse,
            Self::RunHistory => Action::AllHistory,
            Self::Commands => Action::ShowCommands,
        }
    }
}

/// The pane's view switcher, the same from every view. `current` is selected,
/// and choosing it raises `root`, which returns from whatever is open beneath
/// it; any other tab raises what `enter` gives for it. While `busy`, no tab
/// publishes. Commands counts `waiting`, the commands agents asked to save
/// that wait for approval.
pub fn section_tabs<A: Clone>(
    current: Section,
    waiting: usize,
    root: Option<A>,
    busy: bool,
    enter: impl Fn(Section) -> A,
) -> Vec<crate::ui_controls::ViewTab<'static, A>> {
    Section::ALL
        .into_iter()
        .map(|section| {
            let returns = section == current && root.is_some();
            let on_press = if section == current {
                root.clone()
            } else {
                Some(enter(section))
            };
            crate::ui_controls::ViewTab {
                label: section.label().into(),
                description: if returns {
                    section.back().into()
                } else {
                    section.description(waiting)
                },
                count: (section == Section::Commands && waiting > 0).then(|| {
                    (
                        waiting.to_string().into(),
                        crate::ui_controls::CountTone::Warning,
                    )
                }),
                selected: section == current,
                id: None,
                on_press: on_press.filter(|_| !busy),
            }
        })
        .collect()
}

/// A list row's status for a pause the system made that nobody has looked
/// at, in the words the Automations control counts it in.
const UNSEEN_PAUSE: &str = "Paused until you act";

struct LifecycleNotice {
    id: Uuid,
    sequence: u64,
    event: Option<crate::automations::LifecycleEvent>,
}

#[derive(Default)]
pub struct State {
    /// The clock and zone a test reads the pane against, in place of the
    /// computer's.
    #[cfg(test)]
    calendar: Option<Calendar>,
    lifecycle_notice: Option<LifecycleNotice>,
    manual_requests: std::collections::BTreeMap<Uuid, (u64, Uuid)>,
    sequence: u64,
    pending: Option<(u64, Pending)>,
    rows: Vec<Summary>,
    list_status: ListStatus,
    // The newest firing learned from an authoritative first history page.
    // Older pages and detail reads may update it, but cannot replace it.
    last_firings: BTreeMap<Uuid, (u64, Uuid)>,
    // Automations whose newest firing read, still accepted, waits for an
    // agent slot. The list's summaries carry only the state, so a row reads
    // the wait from here until its state moves on.
    awaiting_slot: BTreeSet<Uuid>,
    more: bool,
    after: Option<Uuid>,
    loaded_list_refresh: Option<LoadedListRefresh>,
    search: String,
    selected: Option<Automation>,
    /// The automation whose instructions and launch settings are shown. Any
    /// other automation opens with them folded.
    launch_settings_open: Option<Uuid>,
    draft: Option<Draft>,
    discard_draft: Option<(u64, Action)>,
    /// The list is to be read by the next background read, behind an
    /// automation opened from elsewhere before it; see
    /// [`State::read_list_later`].
    list_wanted: bool,
    /// What is shown may be out of date: the daemon said automations
    /// changed, a read failed, or one was set aside, since the last
    /// background read began; see [`State::read_owed`].
    changed: bool,
    /// The list's loaded rows past those a background read just read are
    /// owed, and read by the next [`Action::Tick`] before anything else, so
    /// a long list doesn't read the open automation again for each page. A
    /// change told meanwhile stays in `changed`, for a read from the top.
    list_pages_owed: bool,
    /// Passes that failed in a row, for how long to wait before trying
    /// again. A pass is the chain of reads that ends with nothing more
    /// asked, as one [`Action::Tick`] starts, so a later read in it
    /// succeeding doesn't hide an earlier one failing.
    read_failures: u32,
    /// A read in the current pass failed.
    pass_failed: bool,
    discard_generation: u64,
    confirmation: Option<Confirmation>,
    history: Vec<Firing>,
    lifecycle: Option<crate::automations::LifecyclePage>,
    /// The automation whose lifecycle receipts are shown.
    lifecycle_open: Option<Uuid>,
    /// Why the system paused an automation, as of its last change, read
    /// from its newest lifecycle receipts by themselves; `None` inside when
    /// they named no system cause or couldn't be read, so each pause is read
    /// for once however the read turns out. The Lifecycle list stays as the
    /// user left it.
    pause_cause: Option<PauseCause>,
    history_status: HistoryStatus,
    history_next: Option<HistoryCursor>,
    history_refresh: Option<HistoryRefresh>,
    all_history: bool,
    run: Option<RunDetail>,
    error: Option<String>,
    /// A command failure belongs to the user's action, not to later reads.
    error_is_command: bool,
    notice: Option<String>,
    /// A poll of the open automation still owes a read of the list beside
    /// it, at the end of its own reads.
    list_owed: bool,
    targets: Vec<TargetChoice>,
    accounts: Vec<AccountChoice>,
    models: Models,
    archived_accounts: Vec<AccountChoice>,
    /// Providers turned off in the settings, which the editor does not offer.
    turned_off: BTreeSet<Provider>,
    /// The commands agents asked to save, counted on the Commands tab.
    command_requests: usize,
    /// The automations the system paused that the user hasn't looked at
    /// since, which Automations counts. Their rows carry the unread mark
    /// until one is opened.
    unseen_pauses: BTreeSet<Uuid>,
    /// The automation the user last opened from the list, until the
    /// application takes it; see [`State::take_opened`].
    opened: Option<Uuid>,
    /// The selected automation's decisions about permission prompts, when
    /// one starts it.
    decisions: Option<Decisions>,
    /// The titles of the sessions open in the window, which name the
    /// sessions decisions answered.
    session_titles: HashMap<crate::model::TerminalId, String>,
}

impl State {
    /// Whether the receipt still displays the evidence captured by its explicit open.
    pub fn shows_run_read(&self, read: RunRead) -> bool {
        self.run.as_ref().and_then(RunRead::from_detail) == Some(read)
    }

    /// Has the next background read read the list, unless one already has:
    /// for an automation opened from elsewhere in the window, whose own read
    /// goes first so that the list cannot hold it back.
    pub fn read_list_later(&mut self) {
        if matches!(self.list_status, ListStatus::Unread) {
            self.list_wanted = true;
            self.changed = true;
        }
    }

    /// Automations may have changed while nothing could say so, such as
    /// while the window couldn't watch the daemon, so what is shown is read
    /// again once nothing holds that back, as soon as failed reads allow.
    pub fn changed(&mut self) {
        self.changed = true;
    }

    /// The daemon says automations, their runs or their receipts changed,
    /// so what is shown is read again once nothing holds that back. The
    /// daemon answering is reason to read now rather than wait out earlier
    /// failures.
    pub fn told_changed(&mut self) {
        self.changed = true;
        self.read_failures = 0;
    }

    /// Whether what is shown is to be read again with [`Action::Tick`] now:
    /// it may be out of date, and no read is in flight, nor an editor or a
    /// question open, which a read would wait for anyway.
    pub fn read_owed(&self) -> bool {
        (self.changed || self.list_pages_owed)
            && self.pending.is_none()
            && self.draft.is_none()
            && self.discard_draft.is_none()
            && self.confirmation.is_none()
    }

    /// Background passes that failed in a row since the last that read
    /// everything it asked for.
    pub fn read_failures(&self) -> u32 {
        self.read_failures
    }
    pub fn has_draft(&self) -> bool {
        self.draft.is_some()
    }
    pub fn draft_dirty(&self) -> bool {
        self.draft.as_ref().is_some_and(Draft::dirty)
    }
    pub fn draft_close_blocker(&self) -> Option<&'static str> {
        if self.draft.is_some() && matches!(self.pending, Some((_, Pending::Save))) {
            Some("Wait for the automation save to finish.")
        } else if self.draft_dirty() {
            Some("The automation has unsaved changes. Save your changes or discard the draft.")
        } else {
            None
        }
    }
    pub fn can_discard_draft(&self) -> bool {
        self.draft.is_some() && !matches!(self.pending, Some((_, Pending::Save)))
    }
    pub fn discard_draft_before_close(&mut self) -> bool {
        if !self.can_discard_draft() {
            return false;
        }
        self.draft = None;
        self.discard_draft = None;
        true
    }
    /// The question the pane asks in place of its content, and which asking
    /// of it this is.
    pub fn question(&self) -> Option<(u64, Question)> {
        self.confirmation
            .as_ref()
            .map(|confirmation| (confirmation.generation, confirmation.question))
    }
    pub fn draft_dialog_open(&self) -> bool {
        self.discard_draft.is_some()
    }
    pub fn keep_draft_action(&self) -> Option<Action> {
        self.discard_draft
            .as_ref()
            .map(|(generation, _)| Action::KeepDraft(*generation))
    }
    pub fn draft_dialog(&self) -> Option<Element<'_, Action>> {
        let (generation, _) = self.discard_draft.as_ref()?;
        Some(crate::question::confirmation_surface(
            crate::question::Question::DiscardAutomationDraft,
            widget::column::with_children(vec![
                crate::design::title("Discard automation changes?").into(),
                crate::design::body("Your unsaved changes will be lost.").into(),
            ])
            .spacing(space::M),
            widget::row::with_children(vec![
                crate::ui_controls::button::secondary("Keep editing")
                    .id(draft_dialog_keep_id())
                    .on_press(Action::KeepDraft(*generation))
                    .into(),
                crate::ui_controls::button::destructive("Discard changes")
                    .id(draft_dialog_discard_id())
                    .on_press(Action::DiscardDraft(*generation))
                    .into(),
            ])
            .spacing(space::S),
            560.0,
        ))
    }

    /// Archived homes remain usable by definitions that already selected them,
    /// but are never choices when creating a new automation.
    pub fn set_archived_accounts(&mut self, accounts: Vec<AccountChoice>) {
        self.archived_accounts = accounts;
    }
    pub fn can_open_run(&self) -> bool {
        self.draft.is_none()
            && self.confirmation.is_none()
            && !matches!(
                self.pending,
                Some((_, Pending::Save | Pending::Mutate | Pending::OpenRun))
            )
    }

    /// Notification reads may supersede background polling, never a draft,
    /// confirmation or foreground request owned by the user.
    pub fn can_open_lifecycle(&self) -> bool {
        self.can_open_run()
            && self
                .pending
                .is_none_or(|(_, pending)| pending.background_read())
    }

    /// Adopt only the exact authorized historical receipt. No definition or
    /// latest-row fallback is needed, including for a removed automation.
    pub fn show_lifecycle_receipt(
        &mut self,
        id: Uuid,
        sequence: u64,
        result: Result<crate::automations::LifecyclePage, ()>,
    ) -> bool {
        if !self.can_open_lifecycle() || id.is_nil() || sequence == 0 || sequence > i64::MAX as u64
        {
            return false;
        }
        let event = result.ok().and_then(|mut page| {
            if page.events.len() != 1 || page.next.is_some_and(|next| next != sequence) {
                return None;
            }
            let event = page.events.pop()?;
            (event.automation == id
                && event.sequence == sequence
                && event.actor == crate::automations::LifecycleActor::System
                && matches!(
                    event.cause,
                    crate::automations::LifecycleCause::ProjectClosed
                        | crate::automations::LifecycleCause::ProjectUnavailable
                        | crate::automations::LifecycleCause::StartPaused
                        | crate::automations::LifecycleCause::PrecheckInterrupted
                        | crate::automations::LifecycleCause::PrecheckPaused
                )
                && !event.enabled
                && event.revision > 0
                && event.revision <= i64::MAX as u64
                && event.occurred_ms <= i64::MAX as u64
                && !event.firing.is_some_and(|id| id.is_nil()))
            .then_some(event)
        });
        self.sequence = self.sequence.wrapping_add(1);
        self.pending = None;
        self.history_refresh = None;
        self.selected = None;
        self.run = None;
        self.forget_lifecycle();
        self.all_history = false;
        self.clear_error();
        self.notice = None;
        self.lifecycle_notice = Some(LifecycleNotice {
            id,
            sequence,
            event,
        });
        true
    }

    pub fn set_choices(
        &mut self,
        targets: Vec<TargetChoice>,
        accounts: Vec<AccountChoice>,
        models: Models,
    ) {
        self.targets = targets;
        self.accounts = accounts;
        self.models = models;
    }

    /// The providers the settings turn off, which the editor no longer
    /// offers for an automation that does not already run on one.
    pub fn set_turned_off(&mut self, turned_off: BTreeSet<Provider>) {
        self.turned_off = turned_off;
    }

    fn clear_error(&mut self) {
        self.error = None;
        self.error_is_command = false;
    }

    fn set_error(&mut self, error: String, command: bool) {
        if command || !self.error_is_command {
            self.error = Some(error);
            self.error_is_command = command;
        }
    }

    fn acknowledges_error(&self, action: &Action) -> bool {
        match action {
            Action::Browse
            | Action::Refresh
            | Action::New
            | Action::Select(_)
            | Action::AllHistory
            | Action::Run(_) => true,
            Action::Edit
            | Action::Enable
            | Action::Pause
            | Action::RunNow
            | Action::Remove
            | Action::RestoreDefault => self.selected.is_some(),
            Action::AddBuiltin(_) => true,
            Action::Trigger(index) => self.draft.is_some() && *index < TRIGGERS.len(),
            Action::Scope(index) => self.draft.is_some() && *index < SCOPES.len(),
            Action::CloseRun => self.run.is_some(),
            Action::CancelRun => self.run.as_ref().is_some_and(can_cancel_run),
            Action::OpenSession => self.run.as_ref().and_then(openable_run_agent).is_some(),
            Action::CancelEdit
            | Action::Save
            | Action::Field(..)
            | Action::Account(..)
            | Action::Model(..)
            | Action::Effort(..)
            | Action::ShowAgent(..)
            | Action::Reuse(..)
            | Action::Precheck(..) => self.draft.is_some(),
            Action::ReuseTime(index) => self
                .draft
                .as_ref()
                .is_some_and(|draft| *index < draft.reuse_times().len()),
            Action::Provider(index) => self.draft.as_ref().is_some_and(|draft| {
                *index < AUTOMATION_PROVIDERS.len() && *index != draft.provider
            }),
            Action::Target(index) => self
                .draft
                .as_ref()
                .is_some_and(|draft| *index < draft.targets.len()),
            Action::Schedule(index) => self.draft.is_some() && *index < SCHEDULES.len(),
            Action::Weekday(index) => self.draft.is_some() && *index < WEEKDAYS.len(),
            Action::Prompt(action) | Action::Shell(action) => {
                self.draft.is_some() && action.is_edit()
            }
            _ => false,
        }
    }

    fn request(&mut self, pending: Pending, request: Request) -> Option<Effect> {
        self.sequence = self.sequence.wrapping_add(1);
        if !pending.background_read() {
            self.history_refresh = None;
        }
        self.pending = Some((self.sequence, pending));
        // A successful poll (including its automatic history continuation)
        // cannot acknowledge a rejected command on the user's behalf.
        if !self.error_is_command {
            self.error = None;
        }
        if matches!(pending, Pending::History { .. }) {
            self.history_status = HistoryStatus::Loading;
        }
        Some(Effect::Request {
            sequence: self.sequence,
            request,
        })
    }
    fn refresh_last_outcome(&mut self, firing: &Firing, newest_page: bool) {
        let key = (firing.created_ms, firing.id);
        let known = self.last_firings.get(&firing.automation).copied();
        if known.is_some_and(|latest| key < latest) || (!newest_page && known != Some(key)) {
            return;
        }
        if let Some(row) = self.rows.iter_mut().find(|row| row.id == firing.automation) {
            row.last_state = Some(firing.state);
            self.last_firings.insert(firing.automation, key);
            if firing.awaits_agent_slot() {
                self.awaiting_slot.insert(firing.automation);
            } else {
                self.awaiting_slot.remove(&firing.automation);
            }
        }
    }

    /// Forgets a slot wait read earlier once the list says the automation's
    /// newest run is no longer accepted and active: the wait ended, and a later
    /// run must be read again before it reads as one.
    fn forget_slot_wait(&mut self, row: &Summary) {
        if row.last_state != Some(crate::automations::FiringState::Accepted)
            || row.active_firing.is_none()
        {
            self.awaiting_slot.remove(&row.id);
        }
    }

    /// How a list row's newest run reads: a wait for an agent slot this pane
    /// has read says so; otherwise the summary's state.
    fn last_label(&self, row: &Summary) -> &'static str {
        match row.last_state {
            Some(crate::automations::FiringState::Accepted)
                if row.active_firing.is_some() && self.awaiting_slot.contains(&row.id) =>
            {
                crate::automations::AWAITING_AGENT_SLOT
            }
            Some(state) => state.label(),
            None => "No runs",
        }
    }

    fn refresh_loaded_list(&mut self, refresh: LoadedListRefresh, rows: Vec<Summary>) {
        // Validate the whole page before changing any row or advancing a
        // cursor. Canonical UUID order is the daemon's immutable List order.
        if rows.len() > PAGE
            || rows
                .first()
                .is_some_and(|row| refresh.after.is_some_and(|after| row.id <= after))
            || rows.windows(2).any(|pair| pair[0].id >= pair[1].id)
        {
            self.list_status =
                ListStatus::Failed("The automation list reply was inconsistent".into());
            self.set_error("The automation list reply was inconsistent".into(), false);
            return;
        }
        let last = rows.last().map(|row| row.id);
        let complete = rows.len() < PAGE || last.is_some_and(|last| last >= refresh.through);
        let covered = if complete {
            refresh.through
        } else {
            last.expect("a full page has a final UUID")
        };
        // The reply lists every automation in (after, covered], so a loaded
        // row in that range it leaves out was removed. Foreground Save/More
        // can leave a non-prefix display order; rows keep their slots.
        let in_range = |id: Uuid| refresh.after.is_none_or(|after| id > after) && id <= covered;
        let listed: std::collections::HashSet<Uuid> = rows.iter().map(|row| row.id).collect();
        self.rows
            .retain(|row| !in_range(row.id) || listed.contains(&row.id));
        for row in rows {
            self.forget_slot_wait(&row);
            if let Some(current) = self.rows.iter_mut().find(|loaded| loaded.id == row.id) {
                self.last_firings.remove(&row.id);
                *current = row;
                continue;
            }
            // An automation the reader would have loaded is new, and joins
            // the list in order: within the pages read, or anywhere once
            // every page has been. One beyond them belongs to a page not yet
            // read, whatever a Show reply added past it.
            if self.more && self.after.is_none_or(|after| row.id > after) {
                continue;
            }
            let at = self
                .rows
                .iter()
                .position(|loaded| loaded.id > row.id)
                .unwrap_or(self.rows.len());
            self.rows.insert(at, row);
        }
        self.last_firings
            .retain(|id, _| self.rows.iter().any(|row| row.id == *id));
        self.list_status = ListStatus::Loaded;
        self.loaded_list_refresh = (!complete).then_some(LoadedListRefresh {
            after: last,
            through: refresh.through,
        });
    }

    /// Drops the settled runs a complete page through their range no longer
    /// lists, which the daemon compacted or let expire. A run still active,
    /// or releasing its agent, stays until a read says how it ended.
    fn drop_missing_settled_history(
        &mut self,
        before: Option<HistoryKey>,
        page: &crate::automations::HistoryPage,
    ) {
        let returned: std::collections::HashSet<_> =
            page.firings.iter().map(|firing| firing.id).collect();
        let through = page
            .next
            .as_ref()
            .map(|cursor| (cursor.created_ms, cursor.id));
        self.history.retain(|firing| {
            firing.state.is_active()
                || firing.release_pending
                || before.is_some_and(|before| history_key(firing) >= before)
                || through.is_some_and(|through| history_key(firing) < through)
                || returned.contains(&firing.id)
        });
    }

    /// Takes the newest page of runs into the loaded history: each run it
    /// lists replaces the one shown, and a run new since joins it in order,
    /// so the runs already loaded keep their pages beneath. When more runs
    /// arrived than one page holds, the page no longer reaches the runs
    /// shown, and it replaces them.
    fn merge_newest_history(&mut self, page: crate::automations::HistoryPage) {
        let newest = self.history.iter().map(history_key).max();
        let reaches = page.next.is_none()
            || page
                .firings
                .iter()
                .map(history_key)
                .min()
                .zip(newest)
                .is_none_or(|(oldest, newest)| oldest <= newest);
        if !reaches {
            self.history = page.firings;
            self.history_next = page.next;
            return;
        }
        // Runs the person paged in stay; only runs joining at the top push
        // older ones out, so a pane left open doesn't grow without end.
        let retained = self
            .history
            .len()
            .max(crate::automations::HISTORY_RETAINED_ROWS);
        let indices: HashMap<_, _> = self
            .history
            .iter()
            .enumerate()
            .map(|(index, firing)| (firing.id, index))
            .collect();
        // A page with nothing after it is every run there is.
        if page.next.is_none() {
            self.history_next = None;
        }
        for firing in page.firings {
            match indices.get(&firing.id) {
                Some(&index) => self.history[index] = firing,
                None => self.history.push(firing),
            }
        }
        self.history
            .sort_unstable_by_key(|firing| std::cmp::Reverse(history_key(firing)));
        // The runs pushed out stay a press of "Older runs" away.
        if self.history.len() > retained {
            self.history.truncate(retained);
            self.history_next = self
                .history
                .last()
                .map(|firing| history_cursor(history_key(firing)));
            self.history_refresh = None;
        }
    }

    fn refresh_older_history(&mut self, newest: Option<HistoryKey>, more: bool) -> Option<Effect> {
        let scope = self.selected.as_ref().map(|automation| automation.id);
        if (!self.all_history && scope.is_none()) || !more {
            self.history_refresh = None;
            return None;
        }
        let Some(newest) = newest else {
            self.history_refresh = None;
            return None;
        };
        let through = self.history.iter().map(history_key).min()?;
        let mut refresh = self
            .history_refresh
            .filter(|refresh| refresh.scope == scope)
            .unwrap_or(HistoryRefresh {
                scope,
                before: newest,
                through,
            });
        // Compaction can extend the newest page past our old resume point.
        // Never reread the page whose metadata just arrived.
        refresh.before = refresh.before.min(newest);
        let next = self
            .history
            .iter()
            .filter(|firing| {
                firing.state.is_active()
                    || firing.release_pending
                    || firing.skipped_occurrences.is_some()
                    || (firing.state == crate::automations::FiringState::Skipped
                        && matches!(
                            firing.trigger,
                            crate::automations::Trigger::Scheduled { .. }
                        )
                        && firing.skip.is_some()
                        && firing.skip != Some(crate::automations::SkipReason::MissedDeadline))
            })
            .map(history_key)
            .filter(|key| *key < refresh.before && *key >= refresh.through)
            .max();
        let Some(next) = next else {
            self.history_refresh = None;
            return None;
        };
        let before = match including_history_key(next) {
            Ok(before) => before,
            Err(error) => {
                self.history_status = HistoryStatus::Failed(error.into());
                self.set_error(error.into(), false);
                return None;
            }
        };
        // Only one older page is issued per Tick; the next Tick follows
        // while loaded runs remain to be read. If it fails or foreground
        // input supersedes it, resume below this actual loaded candidate on a
        // later Tick. It stays visible/unconfirmed and is revisited on wrap;
        // a persistently failing first row cannot starve every later row.
        self.history_refresh = (next > refresh.through).then_some(HistoryRefresh {
            before: next,
            ..refresh
        });
        self.request(
            Pending::RefreshOlderHistory { refresh, before },
            Request::History {
                id: scope,
                before: before.map(history_cursor),
                limit: PAGE,
            },
        )
    }

    fn valid_history_page(
        &self,
        scope: Option<Uuid>,
        before: Option<HistoryKey>,
        page: &crate::automations::HistoryPage,
    ) -> bool {
        let indices: HashMap<_, _> = self
            .history
            .iter()
            .enumerate()
            .map(|(index, firing)| (firing.id, index))
            .collect();
        let mut seen = std::collections::HashSet::new();
        page.firings.len() <= PAGE
            && page.firings.iter().all(|firing| {
                firing.created_ms <= i64::MAX as u64
                    && before.is_none_or(|before| history_key(firing) < before)
                    && scope.is_none_or(|id| firing.automation == id)
                    && seen.insert(firing.id)
                    && indices.get(&firing.id).is_none_or(|&index| {
                        let previous = &self.history[index];
                        previous.automation == firing.automation
                            && previous.created_ms == firing.created_ms
                    })
            })
            && page
                .firings
                .windows(2)
                .all(|pair| history_key(&pair[0]) > history_key(&pair[1]))
            && page.next.as_ref().is_none_or(|cursor| {
                page.firings.len() == PAGE
                    && page
                        .firings
                        .last()
                        .is_some_and(|firing| history_key(firing) == (cursor.created_ms, cursor.id))
            })
    }

    fn accept_older_history(
        &mut self,
        refresh: HistoryRefresh,
        before: Option<HistoryKey>,
        page: crate::automations::HistoryPage,
    ) {
        let current_scope = self.selected.as_ref().map(|automation| automation.id);
        if current_scope != refresh.scope || (!self.all_history && current_scope.is_none()) {
            return;
        }
        let valid = self.valid_history_page(refresh.scope, before, &page);
        if !valid {
            let error = "The older run history reply was inconsistent".to_owned();
            self.history_status = HistoryStatus::Failed(error.clone());
            self.set_error(error, false);
            return;
        }
        self.history_status = HistoryStatus::Loaded;
        self.drop_missing_settled_history(before, &page);
        // A valid response replaces the failure fallback with its actual
        // strict cursor. Empty/exhausted/past-horizon responses end this pass;
        // absent loaded rows never become terminal or disappear.
        self.history_refresh = page
            .next
            .as_ref()
            .filter(|cursor| (cursor.created_ms, cursor.id) > refresh.through)
            .map(|cursor| HistoryRefresh {
                before: (cursor.created_ms, cursor.id),
                ..refresh
            });
        for firing in &page.firings {
            self.refresh_last_outcome(firing, false);
        }
        let indices: HashMap<_, _> = self
            .history
            .iter()
            .enumerate()
            .map(|(index, firing)| (firing.id, index))
            .collect();
        for firing in page.firings {
            if let Some(&index) = indices.get(&firing.id) {
                self.history[index] = firing;
            }
        }
    }

    /// How many commands agents asked to save are waiting for approval.
    /// Whether the selected automation's decisions are shown, so the
    /// application keeps the titles of the sessions they name current.
    pub fn shows_decisions(&self) -> bool {
        self.decisions.is_some()
    }

    pub fn set_session_titles(&mut self, titles: HashMap<crate::model::TerminalId, String>) {
        self.session_titles = titles;
    }

    /// Reads the loaded list again: the first page wholesale while that is
    /// all there is, otherwise the next page of a pass over the pages read.
    fn read_list(&mut self) -> Option<Effect> {
        if self.rows.len() <= PAGE {
            return self.request(
                Pending::RefreshList,
                Request::List {
                    after: None,
                    limit: PAGE,
                },
            );
        }
        let refresh = self.loaded_list_refresh.unwrap_or(LoadedListRefresh {
            after: None,
            through: self.rows.iter().map(|row| row.id).max()?,
        });
        self.request(
            Pending::RefreshLoadedList(refresh),
            Request::List {
                after: refresh.after,
                limit: PAGE,
            },
        )
    }

    /// The list beside an open automation, read last in each poll of it, so
    /// automations added, removed or run elsewhere show there too.
    fn read_list_beside(&mut self) -> Option<Effect> {
        if !std::mem::take(&mut self.list_owed)
            || self.selected.is_none()
            || self.run.is_some()
            || self.all_history
            || self.draft.is_some()
            || self.confirmation.is_some()
        {
            return None;
        }
        self.read_list()
    }

    /// The poll's reads of an open automation after its runs: decisions,
    /// lifecycle receipts while shown, why the system paused it, then the
    /// list beside it.
    fn read_after_history(&mut self) -> Option<Effect> {
        self.read_decisions()
            .or_else(|| self.read_after_decisions())
    }

    /// The rest of the poll after the open automation's decisions.
    fn read_after_decisions(&mut self) -> Option<Effect> {
        self.read_lifecycle()
            .or_else(|| {
                (!matches!(self.history_status, HistoryStatus::Failed(_)))
                    .then(|| self.read_pause_cause())
                    .flatten()
            })
            .or_else(|| self.read_list_beside())
    }

    /// When a read of the list no longer holds the open automation where it
    /// would be, it was removed elsewhere: close it and say so.
    fn notice_selected_removed(&mut self, listed_through: Option<Uuid>, complete: bool) {
        let Some(selected) = &self.selected else {
            return;
        };
        let id = selected.id;
        if self.rows.iter().any(|row| row.id == id)
            || !(complete || listed_through.is_some_and(|through| id <= through))
        {
            return;
        }
        let name = selected.definition.name.clone();
        self.forget_lifecycle();
        self.lifecycle_open = None;
        self.selected = None;
        self.decisions = None;
        self.history.clear();
        self.history_next = None;
        self.history_refresh = None;
        self.history_status = HistoryStatus::Unrequested;
        self.last_firings.remove(&id);
        self.clear_error();
        self.notice = Some(format!(
            "\u{201c}{name}\u{201d} was removed. Past runs remain in history."
        ));
    }

    /// Reads the newest lifecycle receipts again while they show, after the
    /// poll's other reads of the open automation.
    fn read_lifecycle(&mut self) -> Option<Effect> {
        let id = self.selected.as_ref()?.id;
        if self.lifecycle_open != Some(id)
            || self.lifecycle_notice.is_some()
            || self.draft.is_some()
            || self.confirmation.is_some()
        {
            return None;
        }
        self.request(
            Pending::RefreshLifecycle { id },
            Request::Audit {
                id,
                before: None,
                limit: PAGE,
            },
        )
    }

    /// Takes the newest lifecycle receipts into those shown: a receipt new
    /// since joins them at the top, so older pages read stay beneath. When
    /// more arrived than one page holds, the page replaces them.
    fn merge_newest_lifecycle(&mut self, page: crate::automations::LifecyclePage) {
        let Some(current) = &mut self.lifecycle else {
            self.lifecycle = Some(page);
            return;
        };
        let newest = current.events.iter().map(|event| event.sequence).max();
        let reaches = page.next.is_none()
            || page
                .events
                .iter()
                .map(|event| event.sequence)
                .min()
                .zip(newest)
                .is_none_or(|(oldest, newest)| oldest <= newest);
        if !reaches {
            *current = page;
            return;
        }
        if page.next.is_none() {
            current.earlier_events_unavailable = page.earlier_events_unavailable;
            current.next = None;
        }
        for event in page.events {
            if !current
                .events
                .iter()
                .any(|existing| existing.sequence == event.sequence)
            {
                current.events.push(event);
            }
        }
        current
            .events
            .sort_unstable_by_key(|event| std::cmp::Reverse(event.sequence));
        current
            .events
            .truncate(crate::automations::MAX_LIFECYCLE_EVENTS);
    }

    /// Reads the selected automation's latest decisions about permission
    /// prompts, or all it kept, if a permission prompt starts it.
    fn read_decisions(&mut self) -> Option<Effect> {
        let id = self
            .selected
            .as_ref()
            .filter(|selected| selected.definition.when.is_event())?
            .id;
        let decisions = match &mut self.decisions {
            Some(decisions) if decisions.automation == id => decisions,
            decisions => decisions.insert(Decisions {
                automation: id,
                all: false,
                list: None,
                error: None,
            }),
        };
        // One more than is shown says whether there are more.
        let limit = if decisions.all {
            crate::automations::prompts::MAX_HISTORY
        } else {
            RECENT_DECISIONS + 1
        };
        self.request(
            Pending::Decisions { id },
            Request::PromptDecisions {
                automation: Some(id),
                session: None,
                limit,
            },
        )
    }

    pub fn set_command_requests(&mut self, count: usize) {
        self.command_requests = count;
    }

    /// The automations the system paused until the user acts, whose pause
    /// nobody has looked at yet: each is marked in the list until it is
    /// opened.
    pub fn set_unseen_pauses(&mut self, automations: BTreeSet<Uuid>) {
        self.unseen_pauses = automations;
    }

    /// The automation the user opened since the last call, if any: one they
    /// selected, not one a poll read again, and not a selection held back
    /// while they decide about an unsaved draft.
    pub fn take_opened(&mut self) -> Option<Uuid> {
        self.opened.take()
    }

    pub fn update(&mut self, action: Action) -> Option<Effect> {
        // The open automation's runs are the last of its reads, whether it
        // was opened, refreshed or polled.
        let completes_detail = matches!(
            (&action, self.pending),
            (
                Action::Received { sequence, result },
                Some((
                    expected,
                    Pending::History { append: false }
                        | Pending::RefreshHistory { scope: Some(_) }
                        | Pending::RefreshOlderHistory {
                            refresh: HistoryRefresh { scope: Some(_), .. },
                            ..
                        }
                ))
            ) if *sequence == expected && result.is_ok()
        );
        // Only a background read reads the list beside an open automation;
        // anything the person does in between settles what it owed.
        if !matches!(action, Action::Tick | Action::Received { .. }) {
            self.list_owed = false;
        }
        // A read that failed is tried again by itself, later each time it
        // fails again; nothing else would tell the pane to.
        let read_answered = match (&action, self.pending) {
            (Action::Received { sequence, result }, Some((expected, pending)))
                if *sequence == expected && !pending.command() =>
            {
                Some(result.is_ok())
            }
            _ => None,
        };
        if read_answered == Some(false) {
            self.pass_failed = true;
            self.changed = true;
        }
        let effect = self.apply(action);
        // A reply the view refused leaves its error to be read, not
        // replaced by a read of its own.
        let effect = if !completes_detail
            || effect.is_some()
            || self.pending.is_some()
            || matches!(self.history_status, HistoryStatus::Failed(_))
        {
            effect
        } else {
            self.read_pause_cause()
        };
        // A read answered with nothing asked after it ends the pass.
        if read_answered.is_some() && self.pending.is_none() {
            self.read_failures = if std::mem::take(&mut self.pass_failed) {
                self.read_failures.saturating_add(1)
            } else {
                0
            };
        }
        effect
    }

    /// Reads, once the open automation's own reads are done, why the system
    /// paused it when the receipts at hand don't say: the header names the
    /// cause, which acknowledging its notice on opening would otherwise
    /// leave only in the Lifecycle list (#7955).
    fn read_pause_cause(&mut self) -> Option<Effect> {
        if self.lifecycle_notice.is_some()
            || self.discard_draft.is_some()
            || self.draft.is_some()
            || self.confirmation.is_some()
        {
            return None;
        }
        let selected = self
            .selected
            .as_ref()
            .filter(|selected| !selected.enabled)?;
        let (id, updated_ms) = (selected.id, selected.updated_ms);
        if self.current_lifecycle().is_some()
            || self
                .pause_cause
                .is_some_and(|read| read.id == id && read.updated_ms == updated_ms)
        {
            return None;
        }
        self.request(
            Pending::PauseCause { id, updated_ms },
            Request::Audit {
                id,
                before: None,
                limit: PAUSE_CAUSE_EVENTS,
            },
        )
    }

    /// The loaded lifecycle receipts when they reach the open automation's
    /// last change, and so already say why it is paused.
    fn current_lifecycle(&self) -> Option<&[crate::automations::LifecycleEvent]> {
        let selected = self.selected.as_ref()?;
        let events = &self.lifecycle.as_ref()?.events;
        events
            .first()
            .is_some_and(|newest| {
                newest.automation == selected.id && newest.occurred_ms >= selected.updated_ms
            })
            .then_some(events.as_slice())
    }

    /// Why the system paused the open automation: from the Lifecycle list
    /// when it is current, otherwise from the receipts read for the purpose.
    /// Nothing when it is enabled, the user paused it, or the receipts don't
    /// reach back to the pause.
    fn pause_cause(&self) -> Option<crate::automations::LifecycleCause> {
        let selected = self
            .selected
            .as_ref()
            .filter(|selected| !selected.enabled)?;
        match self.current_lifecycle() {
            Some(events) => system_pause(events),
            None => {
                self.pause_cause
                    .filter(|read| {
                        read.id == selected.id && read.updated_ms == selected.updated_ms
                    })?
                    .cause
            }
        }
    }

    /// Drops the open automation's lifecycle receipts, and with them what
    /// was read of its pause, so both are read again when it is shown.
    fn forget_lifecycle(&mut self) {
        self.lifecycle = None;
        self.pause_cause = None;
    }

    fn apply(&mut self, action: Action) -> Option<Effect> {
        // The application answers it before this view sees it.
        if matches!(action, Action::ShowCommands) {
            return None;
        }
        if self.lifecycle_notice.is_some() {
            // This surface is historical only. Retained callbacks from the
            // previous editor cannot mutate or open a different run behind it.
            if !matches!(action, Action::Browse | Action::InspectRun(_)) {
                return None;
            }
            self.lifecycle_notice = None;
        }

        if self.discard_draft.is_some() && !action.background() && !action.answers_draft_dialog() {
            return None;
        }
        if let Action::KeepDraft(generation) | Action::DiscardDraft(generation) = &action {
            if self
                .discard_draft
                .as_ref()
                .is_none_or(|(expected, _)| expected != generation)
            {
                return None;
            }
            let (_, next) = self.discard_draft.take().expect("checked draft intent");
            if matches!(action, Action::DiscardDraft(_)) {
                self.draft = None;
                return self.apply(next);
            }
            return None;
        }
        if let Action::Received { sequence, result } = action {
            let (expected, pending) = self.pending?;
            if expected != sequence {
                return None;
            }
            self.pending = None;
            let result =
                std::sync::Arc::try_unwrap(result).unwrap_or_else(|result| (*result).clone());
            if let Pending::RefreshHistory { scope } = pending {
                let current_scope = self.selected.as_ref().map(|automation| automation.id);
                if scope != current_scope || (scope.is_none() && !self.all_history) {
                    return None;
                }
                match &result {
                    Ok(Response::History(page)) if self.valid_history_page(scope, None, page) => {}
                    Err(_) => {}
                    _ => {
                        let error = "The newest run history reply was inconsistent".to_owned();
                        self.history_status = HistoryStatus::Failed(error.clone());
                        self.set_error(error, false);
                        return None;
                    }
                }
            }
            if let Pending::RefreshOlderHistory { refresh, before } = pending {
                match result {
                    Ok(Response::History(page)) => {
                        self.accept_older_history(refresh, before, page);
                        // The rest of the loaded runs still settling are read
                        // by the next background read, which nothing else
                        // would ask for.
                        if self.history_refresh.is_some() {
                            self.changed = true;
                        }
                    }
                    result => {
                        let error = result.err().unwrap_or_else(|| {
                            "The older run history reply was inconsistent".into()
                        });
                        self.history_status = HistoryStatus::Failed(error.clone());
                        self.set_error(error, false);
                    }
                }
                return self.read_after_history();
            }
            if let Pending::Decisions { id } = pending {
                if let Some(decisions) = self
                    .decisions
                    .as_mut()
                    .filter(|decisions| decisions.automation == id)
                {
                    match result {
                        Ok(Response::PromptDecisions(list)) => {
                            decisions.list = Some(list);
                            decisions.error = None;
                        }
                        Ok(_) => {
                            decisions.error = Some("The decisions reply was inconsistent".into())
                        }
                        Err(error) => decisions.error = Some(error),
                    }
                }
                return self.read_after_decisions();
            }
            if let Pending::PauseCause { id, updated_ms } = pending {
                // A cause that couldn't be read leaves the header as it was;
                // the Lifecycle list can still be read on request.
                let cause = match result {
                    Ok(Response::Audit(page))
                        if page.events.iter().all(|event| event.automation == id) =>
                    {
                        system_pause(&page.events)
                    }
                    _ => None,
                };
                if self
                    .selected
                    .as_ref()
                    .is_some_and(|selected| selected.id == id)
                {
                    self.pause_cause = Some(PauseCause {
                        id,
                        updated_ms,
                        cause,
                    });
                }
                return self.read_list_beside();
            }
            if let Pending::RefreshLoadedList(refresh) = pending {
                match result {
                    Ok(Response::Listed(rows)) => {
                        self.refresh_loaded_list(refresh, rows);
                        // The pass removes a listed range's missing rows, the
                        // open automation's among them.
                        self.notice_selected_removed(None, true);
                        // The rest of the loaded rows are read next, by
                        // themselves, which nothing else would ask for.
                        self.list_pages_owed = self.loaded_list_refresh.is_some();
                    }
                    result => {
                        let error = result
                            .err()
                            .unwrap_or_else(|| "The automation list reply was inconsistent".into());
                        self.list_status = ListStatus::Failed(error.clone());
                        self.set_error(error, false);
                    }
                }
                return None;
            }
            match result {
                Err(error) => {
                    if matches!(
                        pending,
                        Pending::History { .. } | Pending::RefreshHistory { .. }
                    ) {
                        self.history_status = HistoryStatus::Failed(error.clone());
                    }
                    if matches!(
                        pending,
                        Pending::List { append: false } | Pending::RefreshList
                    ) {
                        self.list_status = ListStatus::Failed(error.clone());
                    }
                    // No poll retries a run the person asked for and could not
                    // open, so a poll's success must not erase why it did not.
                    let opening_run = matches!(pending, Pending::ViewRun) && self.run.is_none();
                    self.set_error(error, pending.command() || opening_run);
                    // An open automation that can't be read may have been
                    // removed elsewhere, which the list beside it shows.
                    // Its error stays until the list says it was removed.
                    if matches!(pending, Pending::RefreshAutomation) {
                        let error = self.error.clone();
                        let read = self.read_list_beside();
                        self.error = error;
                        return read;
                    }
                }
                Ok(Response::Listed(rows)) => {
                    self.list_status = ListStatus::Loaded;
                    self.more = rows.len() == PAGE;
                    self.after = rows.last().map(|row| row.id);
                    let open_row = self.selected.as_ref().and_then(|selected| {
                        self.rows.iter().find(|row| row.id == selected.id).cloned()
                    });
                    if !matches!(pending, Pending::List { append: true }) {
                        self.rows.clear();
                    }
                    self.loaded_list_refresh = None;
                    self.list_pages_owed = false;
                    for row in rows {
                        // The list is authoritative but does not carry the latest
                        // firing identity. Retire our earlier detail-read fence.
                        self.last_firings.remove(&row.id);
                        self.forget_slot_wait(&row);
                        if let Some(current) =
                            self.rows.iter_mut().find(|current| current.id == row.id)
                        {
                            *current = row;
                        } else {
                            self.rows.push(row);
                        }
                    }
                    self.last_firings
                        .retain(|id, _| self.rows.iter().any(|row| row.id == *id));
                    if matches!(pending, Pending::RefreshList) {
                        let complete = !self.more;
                        let through = self.after;
                        self.notice_selected_removed(through, complete);
                        // An open automation past the page read keeps its row.
                        if let Some(row) = open_row.filter(|row| {
                            self.selected
                                .as_ref()
                                .is_some_and(|selected| selected.id == row.id)
                                && !self.rows.iter().any(|listed| listed.id == row.id)
                        }) {
                            self.rows.push(row);
                        }
                    }
                    // Refreshing with an automation open also reads it and its
                    // newest runs; its poll keeps a stable page instead.
                    if matches!(pending, Pending::List { append: false })
                        && let Some(id) = self.selected.as_ref().map(|selected| selected.id)
                    {
                        return self.request(Pending::Reload, Request::Show { id });
                    }
                }
                Ok(Response::Automation(automation)) => {
                    let id = automation.id;
                    if self.selected.as_ref().map(|selected| selected.id) != Some(id) {
                        self.forget_lifecycle();
                    }
                    if let Some(row) = self.rows.iter_mut().find(|row| row.id == id) {
                        *row = automation.summary(row.last_state);
                    } else {
                        self.rows.push(automation.summary(None));
                        self.rows.sort_by_key(|row| row.id);
                    }
                    self.selected = Some(*automation);
                    if matches!(pending, Pending::Save) {
                        self.draft = None;
                        self.all_history = false;
                        self.history.clear();
                        self.history_status = HistoryStatus::Unrequested;
                        self.history_next = None;
                        self.notice = Some(
                            "Saved. Review the launch settings before enabling or running.".into(),
                        );
                    }
                    // The loaded page stays until this read succeeds, so a
                    // failed reload leaves the poll refreshing it in place.
                    return self.request(
                        if self.history_status == HistoryStatus::Unrequested
                            || matches!(pending, Pending::Reload)
                        {
                            Pending::History { append: false }
                        } else {
                            Pending::RefreshHistory { scope: Some(id) }
                        },
                        Request::History {
                            id: Some(id),
                            before: None,
                            limit: PAGE,
                        },
                    );
                }
                Ok(Response::History(page)) => {
                    let newest_page = !matches!(pending, Pending::History { append: true });
                    for firing in &page.firings {
                        self.refresh_last_outcome(firing, newest_page);
                    }
                    self.history_status = HistoryStatus::Loaded;
                    if matches!(pending, Pending::RefreshHistory { .. }) {
                        // New runs join the loaded pages at the top; older
                        // pages are read again below for runs still settling.
                        let newest = page.firings.iter().map(history_key).min();
                        let more = page.next.is_some();
                        self.drop_missing_settled_history(None, &page);
                        if self.history.is_empty() {
                            self.history = page.firings;
                            self.history_next = page.next;
                        } else {
                            self.merge_newest_history(page);
                        }
                        return self
                            .refresh_older_history(newest, more)
                            .or_else(|| self.read_after_history());
                    }
                    if !matches!(pending, Pending::History { append: true }) {
                        self.history.clear();
                    }
                    for firing in page.firings {
                        if let Some(current) = self
                            .history
                            .iter_mut()
                            .find(|current| current.id == firing.id)
                        {
                            *current = firing;
                        } else {
                            self.history.push(firing);
                        }
                    }
                    self.history.sort_unstable_by_key(|firing| {
                        std::cmp::Reverse((firing.created_ms, firing.id))
                    });
                    self.history_next = page.next;
                    if matches!(pending, Pending::History { append: false }) {
                        return self.read_after_history();
                    }
                }
                Ok(Response::Audit(page))
                    if matches!(pending, Pending::RefreshLifecycle { id }
                        if self.lifecycle_open == Some(id)
                            && self.selected.as_ref().is_some_and(|selected| selected.id == id)
                            && page.events.iter().all(|event| event.automation == id)) =>
                {
                    self.merge_newest_lifecycle(page);
                    return self.read_list_beside();
                }
                Ok(Response::Audit(mut page)) => {
                    if let Pending::Lifecycle { id, append } = pending
                        && self
                            .selected
                            .as_ref()
                            .is_some_and(|selected| selected.id == id)
                        && page.events.iter().all(|event| event.automation == id)
                    {
                        if append && let Some(previous) = self.lifecycle.take() {
                            let mut events = previous.events;
                            for event in page.events {
                                if !events
                                    .iter()
                                    .any(|existing| existing.sequence == event.sequence)
                                {
                                    events.push(event);
                                }
                            }
                            events.truncate(crate::automations::MAX_LIFECYCLE_EVENTS);
                            page.events = events;
                        }
                        self.lifecycle = Some(page);
                    }
                }
                Ok(Response::Detail(detail)) => {
                    let detail = *detail;
                    self.refresh_last_outcome(&detail.firing, false);
                    if matches!(pending, Pending::OpenRun) {
                        self.run = Some(detail.clone());
                        return Some(Effect::OpenRun(detail));
                    }
                    let read = if matches!(pending, Pending::ViewRun) {
                        RunRead::from_detail(&detail).map(Effect::ReadRun)
                    } else {
                        None
                    };
                    self.run = Some(detail);
                    return read;
                }
                Ok(Response::Firing(firing)) => {
                    self.refresh_last_outcome(&firing, true);
                    if let crate::automations::Trigger::Manual { request } = firing.trigger
                        && self
                            .manual_requests
                            .get(&firing.automation)
                            .is_some_and(|(_, previous)| *previous == request)
                    {
                        self.manual_requests.remove(&firing.automation);
                    }
                    // A run waiting for an agent slot says what holds it.
                    self.notice = Some(match &firing.diagnostic {
                        Some(diagnostic) if firing.awaits_agent_slot() => {
                            format!("Run requested. {diagnostic}")
                        }
                        _ => format!("Run requested: {}", firing.state_label()),
                    });
                    if let Some(current) = self
                        .history
                        .iter_mut()
                        .find(|current| current.id == firing.id)
                    {
                        *current = firing;
                    } else {
                        self.history.insert(0, firing);
                    }
                }
                Ok(Response::Removed) => {
                    self.forget_lifecycle();
                    if let Some(selected) = self.selected.take() {
                        self.rows.retain(|row| row.id != selected.id);
                        self.last_firings.remove(&selected.id);
                    }
                    self.notice = Some("Automation removed. Past runs remain in history.".into());
                }
                Ok(Response::CancellationRequested) => self.notice = Some(
                    "Cancellation requested. The run updates when the cancellation is confirmed."
                        .into(),
                ),
                Ok(Response::Proposal(_) | Response::Proposals(_)) => {
                    self.set_error(
                        "Unexpected automation approval response".into(),
                        pending.command(),
                    );
                }
                Ok(Response::PromptAnswering(_) | Response::PromptDecisions(_)) => {
                    self.set_error(
                        "Unexpected permission prompt response".into(),
                        pending.command(),
                    );
                }
            }
            return None;
        }
        if let Action::InspectRun(run) = action {
            if !self.can_open_run() {
                return None;
            }
            self.clear_error();
            if self
                .run
                .as_ref()
                .and_then(|detail| detail.run.as_ref())
                .map(|current| current.id)
                != Some(run)
            {
                self.notice = None;
            }
            // Notification activation can race a restored card's initial list
            // read. Supersede reads using the request sequence; never discard
            // a user's draft, consent, or an in-flight mutation.
            self.selected = None;
            self.forget_lifecycle();
            self.all_history = false;
            self.run = None;
            self.history.clear();
            self.history_next = None;
            return self.request(Pending::ViewRun, Request::ShowRun { run });
        }
        // Hiding the receipts reads nothing, so it is never held up by a
        // request in flight; one still reading them is dropped.
        if matches!(action, Action::Lifecycle)
            && let Some(id) = self.selected.as_ref().map(|selected| selected.id)
            && self.lifecycle_open == Some(id)
        {
            self.lifecycle_open = None;
            if matches!(
                self.pending,
                Some((
                    _,
                    Pending::Lifecycle { .. } | Pending::RefreshLifecycle { .. }
                ))
            ) {
                self.pending = None;
            }
            return None;
        }
        if let Some((_, pending)) = self.pending {
            if !pending.background_read() || matches!(action, Action::Tick) {
                return None;
            }
            // User input owns the next request. Its sequence (or no pending
            // request) fences off the superseded read's eventual response;
            // what that read was for is read once the input's own is done.
            self.pending = None;
            self.changed = true;
        }
        if matches!(action, Action::Tick) {
            if self.draft.is_some() || self.confirmation.is_some() {
                return None;
            }
            self.pass_failed = false;
            if std::mem::take(&mut self.list_pages_owed) && self.loaded_list_refresh.is_some() {
                return self.read_list();
            }
            self.changed = false;
            // An automation opened from elsewhere in the window is read
            // before the list, which the next poll reads once, so the list
            // beside it holds every automation rather than that one.
            if std::mem::take(&mut self.list_wanted)
                && matches!(self.list_status, ListStatus::Unread)
                && !self.all_history
            {
                return self.request(
                    Pending::RefreshList,
                    Request::List {
                        after: None,
                        limit: PAGE,
                    },
                );
            }
            if let Some(run) = &self.run {
                return self.request(
                    Pending::RefreshRun { background: true },
                    Request::ShowFiring { id: run.firing.id },
                );
            }
            if let Some(automation) = &self.selected {
                self.list_owed = true;
                return self.request(
                    Pending::RefreshAutomation,
                    Request::Show { id: automation.id },
                );
            }
            if self.all_history {
                return self.request(
                    Pending::RefreshHistory { scope: None },
                    Request::History {
                        id: None,
                        before: None,
                        limit: PAGE,
                    },
                );
            }
            return self.read_list();
        }
        if let Action::Confirm(generation) = action {
            let confirmation = self.confirmation.take()?;
            if confirmation.generation != generation {
                self.confirmation = Some(confirmation);
                return None;
            }
            self.clear_error();
            if let Request::RunNow {
                id,
                execution_revision,
                request,
                ..
            } = &confirmation.request
            {
                self.manual_requests
                    .insert(*id, (*execution_revision, *request));
            }
            return self.request(Pending::Mutate, confirmation.request);
        }
        if matches!(
            action,
            Action::New
                | Action::Select(_)
                | Action::Edit
                | Action::CancelEdit
                | Action::AddBuiltin(_)
                | Action::RestoreDefault
        ) && self.draft_dirty()
        {
            self.discard_generation = self.discard_generation.wrapping_add(1);
            self.discard_draft = Some((self.discard_generation, action));
            return None;
        }
        // Reading more context or moving an editor cursor is not an
        // acknowledgment. Navigation, a new command, or a form edit is.
        if self.acknowledges_error(&action) {
            self.clear_error();
        }
        self.confirmation = None;
        match action {
            Action::Browse => {
                if self.selected.is_some() || self.run.is_some() || self.all_history {
                    self.notice = None;
                }
                self.run = None;
                self.selected = None;
                self.forget_lifecycle();
                self.decisions = None;
                self.all_history = false;
                return self.request(
                    Pending::List { append: false },
                    Request::List {
                        after: None,
                        limit: PAGE,
                    },
                );
            }
            Action::Refresh => {
                if let Some(run) = &self.run {
                    return self.request(
                        Pending::RefreshRun { background: false },
                        Request::ShowFiring { id: run.firing.id },
                    );
                }
                if self.all_history {
                    return self.request(
                        Pending::History { append: false },
                        Request::History {
                            id: None,
                            before: None,
                            limit: PAGE,
                        },
                    );
                }
                return self.request(
                    Pending::List { append: false },
                    Request::List {
                        after: None,
                        limit: PAGE,
                    },
                );
            }
            Action::More if self.more => {
                return self.request(
                    Pending::List { append: true },
                    Request::List {
                        after: self.after,
                        limit: PAGE,
                    },
                );
            }
            Action::Search(value) => self.search = value,
            Action::New => {
                self.notice = None;
                let mut draft = Draft::new(&self.targets, &self.accounts, None);
                // A new automation starts on the first provider still in use.
                if let Some(index) = AUTOMATION_PROVIDERS
                    .iter()
                    .position(|provider| !self.turned_off.contains(provider))
                    && index != draft.provider
                {
                    draft.start_on(index, &self.models);
                }
                self.draft = Some(draft);
                self.run = None;
            }
            Action::AddBuiltin(key) => {
                self.notice = None;
                match Draft::from_builtin(&self.targets, &self.accounts, key) {
                    Some(draft) => {
                        self.draft = Some(draft);
                        self.run = None;
                    }
                    None => self.set_error("Open a project to add this automation to".into(), true),
                }
            }
            Action::RestoreDefault => {
                if let Some(selected) = &self.selected {
                    let mut draft = Draft::new(&self.targets, &self.accounts, Some(selected));
                    if draft.restore_default() {
                        self.notice = None;
                        self.draft = Some(draft);
                    }
                }
            }
            Action::AllDecisions(all) => {
                if let Some(decisions) = &mut self.decisions {
                    decisions.all = all;
                    if all {
                        return self.read_decisions();
                    }
                }
            }
            Action::Trigger(index) if index < TRIGGERS.len() => {
                if let Some(draft) = &mut self.draft {
                    draft.trigger = index;
                    // An answering automation runs on a provider that can
                    // read only; the first that can replaces one that can't.
                    if draft.answers_prompts()
                        && crate::automations::prompts::read_only_mode(provider(draft.provider))
                            .is_none()
                        && let Some(index) = AUTOMATION_PROVIDERS.iter().position(|provider| {
                            crate::automations::prompts::read_only_mode(*provider).is_some()
                        })
                    {
                        draft.provider = index;
                        draft.account_chosen = false;
                        draft.preselect_account();
                        draft.choose_model(ModelChoice::Default, &self.models);
                    }
                }
            }
            Action::Scope(index) => {
                if let (Some(draft), Some(scope)) = (&mut self.draft, SCOPES.get(index)) {
                    draft.scope = *scope;
                }
            }
            Action::Select(id) => {
                if self.selected.as_ref().map(|automation| automation.id) != Some(id)
                    || self.run.is_some()
                    || self.all_history
                {
                    self.notice = None;
                }
                self.draft = None;
                self.all_history = false;
                self.selected = None;
                self.forget_lifecycle();
                if self
                    .decisions
                    .as_ref()
                    .is_some_and(|decisions| decisions.automation != id)
                {
                    self.decisions = None;
                }
                self.history.clear();
                self.history_status = HistoryStatus::Unrequested;
                self.history_next = None;
                self.run = None;
                self.opened = Some(id);
                return self.request(Pending::Show, Request::Show { id });
            }
            Action::Edit => {
                self.draft = self.selected.as_ref().map(|value| {
                    let mut accounts = self.accounts.clone();
                    if let Some(saved) = self.archived_accounts.iter().find(|account| {
                        Some(&account.id) == value.definition.agent.account.as_ref()
                            && account.provider == value.definition.agent.provider
                    }) {
                        accounts.push(saved.clone());
                    }
                    Draft::new(&self.targets, &accounts, Some(value))
                });
                if self.draft.is_some() {
                    self.notice = None;
                }
            }
            Action::CancelEdit => self.draft = None,
            Action::KeepDraft(_) | Action::DiscardDraft(_) => {}
            Action::Save => {
                if let Some(draft) = &self.draft {
                    match draft.definition(&self.models) {
                        Ok(definition) => {
                            let request = match draft.base {
                                Some((id, revision)) => Request::Edit {
                                    id,
                                    revision,
                                    definition,
                                },
                                None => Request::Create { definition },
                            };
                            return self.request(Pending::Save, request);
                        }
                        Err(error) => self.set_error(error, true),
                    }
                }
            }
            Action::Field(field, value) => {
                if let Some(draft) = &mut self.draft {
                    *match field {
                        Field::Name => &mut draft.name,
                        Field::Model => &mut draft.launch.model,
                        Field::Permission => &mut draft.permission,
                        Field::Timezone => &mut draft.timezone,
                        Field::Hour => &mut draft.hour,
                        Field::Minute => &mut draft.minute,
                        Field::Cron => &mut draft.cron,
                        Field::Timeout => &mut draft.timeout,
                    } = value;
                    if matches!(field, Field::Timezone) {
                        draft.refresh_timezone_matches();
                    }
                }
            }
            Action::Provider(index) if index < AUTOMATION_PROVIDERS.len() => {
                if let Some(draft) = &mut self.draft
                    && draft.provider != index
                {
                    draft.provider = index;
                    // An account belongs to one provider; the new one's default
                    // replaces it, even one picked for the previous provider.
                    draft.account_chosen = false;
                    draft.preselect_account();
                    // Model IDs and effort names belong to one provider.
                    draft.choose_model(ModelChoice::Default, &self.models);
                }
            }
            Action::Model(choice) => {
                if let Some(draft) = &mut self.draft {
                    draft.choose_model(choice, &self.models);
                }
            }
            Action::Effort(effort) => {
                if let Some(draft) = &mut self.draft {
                    draft.launch.effort = effort;
                }
            }
            Action::Account(index) => {
                if let Some(draft) = &mut self.draft {
                    draft.account = draft
                        .accounts
                        .iter()
                        .enumerate()
                        .filter(|(_, account)| account.provider == provider(draft.provider))
                        .nth(index)
                        .map(|(index, _)| index);
                    draft.account_chosen = true;
                }
            }
            Action::Target(index) => {
                if let Some(draft) = &mut self.draft
                    && index < draft.targets.len()
                {
                    draft.target = Some(index);
                    draft.preselect_account();
                }
            }
            Action::Schedule(index) if index < SCHEDULES.len() => {
                if let Some(draft) = &mut self.draft {
                    draft.schedule = index;
                }
            }
            Action::Weekday(index) if index < WEEKDAYS.len() => {
                if let Some(draft) = &mut self.draft {
                    draft.weekday = index;
                }
            }
            Action::ShowAgent(show) => {
                if let Some(draft) = &mut self.draft {
                    draft.visibility = if show {
                        Visibility::Headfull
                    } else {
                        Visibility::Headless
                    };
                }
            }
            Action::Reuse(value) => {
                if let Some(draft) = &mut self.draft {
                    draft.reuse = value;
                }
            }
            Action::ReuseTime(index) => {
                if let Some(draft) = &mut self.draft
                    && let Some(time) = draft.reuse_times().get(index).copied()
                {
                    draft.reuse_minutes = time;
                }
            }
            Action::Precheck(value) => {
                if let Some(draft) = &mut self.draft {
                    draft.precheck = value;
                }
            }
            Action::ToggleAdvanced => {
                if let Some(draft) = &mut self.draft {
                    draft.advanced = !draft.advanced;
                }
            }
            Action::ToggleLaunchSettings => {
                let selected = self.selected.as_ref().map(|automation| automation.id);
                self.launch_settings_open = if self.launch_settings_open == selected {
                    None
                } else {
                    selected
                };
            }
            Action::PromptCursor(cursor) => {
                if let Some(draft) = &mut self.draft {
                    draft.prompt.move_to(cursor);
                }
            }
            Action::ShellCursor(cursor) => {
                if let Some(draft) = &mut self.draft {
                    draft.shell.move_to(cursor);
                }
            }
            Action::Prompt(action) => {
                if let Some(draft) = &mut self.draft {
                    draft.prompt.perform(action);
                }
            }
            Action::Shell(action) => {
                if let Some(draft) = &mut self.draft {
                    draft.shell.perform(action);
                }
            }
            Action::Enable | Action::RunNow | Action::Remove => {
                if let Some(automation) = &self.selected {
                    self.sequence = self.sequence.wrapping_add(1);
                    let (request, question) = match action {
                        Action::Enable => (
                            Request::SetEnabled {
                                id: automation.id,
                                revision: automation.revision,
                                enabled: true,
                                confirmed: true,
                            },
                            Question::EnableAutomation,
                        ),
                        Action::RunNow => (
                            Request::RunNow {
                                id: automation.id,
                                execution_revision: automation.execution_revision,
                                request: self
                                    .manual_requests
                                    .get(&automation.id)
                                    .filter(|(revision, _)| {
                                        *revision == automation.execution_revision
                                    })
                                    .map(|(_, request)| *request)
                                    .unwrap_or_else(Uuid::new_v4),
                                confirmed: true,
                            },
                            Question::RunAutomationNow,
                        ),
                        _ => (
                            Request::Remove {
                                id: automation.id,
                                revision: automation.revision,
                            },
                            Question::RemoveAutomation,
                        ),
                    };
                    self.confirmation = Some(Confirmation {
                        generation: self.sequence,
                        automation: automation.clone(),
                        request,
                        question,
                    });
                }
            }
            Action::Pause => {
                if let Some(automation) = &self.selected {
                    return self.request(
                        Pending::Mutate,
                        Request::SetEnabled {
                            id: automation.id,
                            revision: automation.revision,
                            enabled: false,
                            confirmed: false,
                        },
                    );
                }
            }
            Action::Lifecycle | Action::MoreLifecycle => {
                if let Some(selected) = &self.selected {
                    let id = selected.id;
                    let append = matches!(action, Action::MoreLifecycle);
                    if !append {
                        if self.lifecycle_open == Some(id) {
                            self.lifecycle_open = None;
                            return None;
                        }
                        self.lifecycle_open = Some(id);
                    }
                    let before = if append {
                        self.lifecycle.as_ref().and_then(|page| page.next)
                    } else {
                        None
                    };
                    if append && before.is_none() {
                        return None;
                    }
                    return self.request(
                        Pending::Lifecycle { id, append },
                        Request::Audit {
                            id,
                            before,
                            limit: PAGE,
                        },
                    );
                }
            }
            Action::History | Action::MoreHistory | Action::AllHistory => {
                if matches!(action, Action::AllHistory) {
                    if !self.all_history || self.selected.is_some() || self.run.is_some() {
                        self.notice = None;
                    }
                    self.all_history = true;
                    self.history.clear();
                    self.history_next = None;
                    self.history_status = HistoryStatus::Unrequested;
                    self.selected = None;
                    self.forget_lifecycle();
                    self.run = None;
                }
                if self.all_history || self.selected.is_some() {
                    let append = matches!(action, Action::MoreHistory);
                    return self.request(
                        Pending::History { append },
                        Request::History {
                            id: self.selected.as_ref().map(|automation| automation.id),
                            before: if append {
                                self.history_next.clone()
                            } else {
                                None
                            },
                            limit: PAGE,
                        },
                    );
                }
            }
            Action::Run(id) => {
                if self.run.as_ref().map(|detail| detail.firing.id) != Some(id) {
                    self.notice = None;
                }
                return self.request(Pending::ViewRun, Request::ShowFiring { id });
            }
            Action::CloseRun => {
                if self.run.is_some() {
                    self.notice = None;
                }
                self.run = None;
            }
            Action::CancelRun => {
                if let Some(run) = self.run.as_ref().filter(|run| can_cancel_run(run)) {
                    return self.request(
                        Pending::Mutate,
                        Request::Cancel {
                            id: run.firing.automation,
                            firing: run.firing.id,
                        },
                    );
                }
            }
            Action::OpenSession => {
                if let Some(run) = self
                    .run
                    .as_ref()
                    .filter(|run| openable_run_agent(run).is_some())
                {
                    return self
                        .request(Pending::OpenRun, Request::ShowFiring { id: run.firing.id });
                }
            }
            _ => {}
        }
        None
    }

    pub fn view(&self) -> Element<'_, Action> {
        crate::ui_controls::responsive(move |size| self.view_layout(size)).into()
    }

    /// Which of the pane's views this state draws: Automations or Run
    /// history, as Commands is the application's to swap in. A run keeps the
    /// view it was opened from.
    fn section(&self) -> Section {
        if self.all_history {
            Section::RunHistory
        } else {
            Section::Automations
        }
    }

    /// What returns the view on screen to its root, while something is open
    /// beneath it: a run, or a selected automation.
    fn section_root(&self) -> Option<Action> {
        match self.section() {
            Section::RunHistory => self.run.is_some().then_some(Action::CloseRun),
            Section::Automations => {
                (self.run.is_some() || self.selected.is_some()).then_some(Action::Browse)
            }
            Section::Commands => None,
        }
    }

    /// The view switcher's tabs; while a command is in flight no tab
    /// publishes.
    fn view_tabs(&self, busy: bool) -> Vec<crate::ui_controls::ViewTab<'static, Action>> {
        section_tabs(
            self.section(),
            self.command_requests,
            self.section_root(),
            busy,
            Section::enter,
        )
    }

    /// The levels above the open run: the view it was opened from, then its
    /// automation. A level still loaded behind the run is returned to as it
    /// was rather than read again.
    ///
    /// The name leads only to an automation that can be shown. Inside Run
    /// history it stays plain: the run may outlive its automation, and
    /// leaving for the other view would discard the loaded page. Opened from
    /// an alert, only a listed automation is linked.
    fn run_trail<'a>(&self, run: &'a RunDetail) -> [(&'a str, Option<Action>); 2] {
        let section = self.section();
        let automation = run.firing.automation;
        let name = match section {
            Section::RunHistory | Section::Commands => None,
            Section::Automations
                if self
                    .selected
                    .as_ref()
                    .is_some_and(|selected| selected.id == automation) =>
            {
                Some(Action::CloseRun)
            }
            Section::Automations => self
                .rows
                .iter()
                .any(|row| row.id == automation)
                .then_some(Action::Select(automation)),
        };
        [
            (
                section.label(),
                Some(match section {
                    Section::RunHistory => Action::CloseRun,
                    Section::Automations | Section::Commands => section.enter(),
                }),
            ),
            (run.definition.name.as_str(), name),
        ]
    }

    /// The pane's one header row, above every layout so its controls keep
    /// their place at every width.
    ///
    /// The view switcher leads it: the tab strip already names the pane, and
    /// a title beside an "Automations" tab would say it twice. A draft or a
    /// confirmation takes the switcher's place with its own trail, since each
    /// carries its own way out and its own primary action.
    fn header(&self, busy: bool, width: f32) -> Element<'_, Action> {
        let compact = width < COMPACT_HEADER_WIDTH;
        let view = self.section().label();
        let mut row = widget::row::with_capacity(4)
            .spacing(space::S)
            .align_y(Alignment::Center)
            .height(Length::Fixed(crate::design::PRIMARY_CONTROL_SIZE));
        let opened = |id: Uuid| {
            self.selected
                .as_ref()
                .filter(|selected| selected.id == id)
                .map(|selected| selected.definition.name.as_str())
        };
        let trail = if let Some(draft) = &self.draft {
            // An edit returns to the automation it changes; a new draft to
            // the view it was started from.
            Some(match draft.base.and_then(|(id, _)| opened(id)) {
                Some(name) => breadcrumb(
                    [(view, None), (name, Some(Action::CancelEdit))],
                    "Edit",
                    Some(1),
                    busy,
                ),
                None => breadcrumb(
                    [(view, Some(Action::CancelEdit))],
                    if draft.base.is_some() {
                        "Edit automation"
                    } else {
                        "New automation"
                    },
                    None,
                    busy,
                ),
            })
        } else {
            self.confirmation.as_ref().map(|confirmation| {
                breadcrumb(
                    [
                        (view, None),
                        (
                            confirmation.automation.definition.name.as_str(),
                            Some(Action::CancelConfirmation),
                        ),
                    ],
                    match confirmation.request {
                        Request::SetEnabled { .. } => "Enable",
                        Request::RunNow { .. } => "Run now",
                        _ => "Remove",
                    },
                    Some(1),
                    busy,
                )
            })
        };
        let progress = self
            .pending
            .filter(|_| busy)
            .map(|(_, pending)| progress_label(pending));
        let Some(trail) = trail else {
            let new = (!busy).then_some(Action::New);
            // A narrow pane keeps one row by naming the command in its
            // tooltip instead of its label.
            let button: Element<'_, Action> = if compact {
                crate::ui_controls::icon_button(crate::ui_controls::Icon::Plus, "New automation")
                    .on_press_maybe(new)
                    .into()
            } else {
                crate::ui_controls::button::primary("New automation")
                    .on_press_maybe(new)
                    .into()
            };
            // Tabs that need the room keep it: the controls move beneath.
            let mut toolbar = crate::ui_controls::pane_toolbar(
                crate::ui_controls::nested_view_tabs(self.view_tabs(busy), compact),
            );
            if let Some(progress) = progress {
                toolbar = toolbar.push(progress_indicator(progress));
            }
            let toolbar = toolbar
                .push(button)
                .spacing(space::S)
                .line_spacing(space::XS)
                .line_height(crate::design::PRIMARY_CONTROL_SIZE);
            return widget::container(toolbar)
                .padding([space::S, space::L])
                .width(Length::Fill)
                .into();
        };
        row = row.push(trail);
        if let Some(progress) = progress {
            row = row.push(progress_indicator(progress));
        }
        widget::container(row)
            .padding([space::S, space::L])
            .width(Length::Fill)
            .into()
    }

    fn view_layout(&self, size: cosmic::iced::Size) -> Element<'_, Action> {
        // One reading of the clock and zones per frame, shared by every row.
        #[cfg(test)]
        let calendar = &self.calendar.clone().unwrap_or_else(Calendar::now);
        #[cfg(not(test))]
        let calendar = &Calendar::now();
        let selected_zone = self.selected.as_ref().and_then(|selected| {
            jiff::tz::db()
                .get(&selected.definition.when.schedule()?.timezone)
                .ok()
        });
        if let Some(receipt) = &self.lifecycle_notice {
            let mut content = widget::column::with_children(vec![
                button("Back to automations", Action::Browse, true),
                crate::design::title("Automation lifecycle receipt").into(),
                crate::design::body(format!(
                    "Automation {} · Receipt {}",
                    receipt.id, receipt.sequence
                ))
                .into(),
            ])
            .spacing(space::M)
            .width(Length::Fill);
            if let Some(event) = &receipt.event {
                content = content
                    .push(crate::design::heading(event.cause.label()))
                    .push(crate::design::body(format!("{} · {} · Revision {}",
                        moment(calendar, event.occurred_ms), event.actor.label(), event.revision)))
                    .push(crate::design::body("This records a past system event. It does not describe the automation's current status."));
            } else {
                content = content
                    .push(crate::design::heading("This exact receipt is unavailable"))
                    .push(crate::design::body("It may have expired from retained history or no longer be available on this backend. The automation's current state is in the Automations list."));
            }
            return crate::interaction::overflow_fade_y(
                widget::scrollable(content.padding(crate::design::with_vertical_rail(
                    cosmic::iced::Padding::from(space::L),
                )))
                .direction(cosmic::iced::widget::scrollable::Direction::Vertical(
                    crate::design::scrollbar(),
                ))
                .width(Length::Fill)
                .height(Length::Fill),
                crate::design::base,
            );
        }

        let width = size.width;
        let busy = self
            .pending
            .is_some_and(|(_, pending)| !pending.background_read());
        let mut listing: Vec<Element<'_, Action>> = Vec::new();
        // A pane that only states it is empty centers that statement rather
        // than scrolling it.
        let mut scrolls = true;
        let mut content = widget::column::with_capacity(8)
            .spacing(space::M)
            .width(Length::Fill);
        // A failed read that left nothing to show is stated in place, beside
        // its retry, rather than above it as well.
        let browsing = self.draft.is_none() && self.confirmation.is_none() && self.run.is_none();
        // The list's own failure, while it is the list's whole content.
        let list_failure = match &self.list_status {
            ListStatus::Failed(error)
                if browsing
                    && !self.all_history
                    && self.selected.is_none()
                    && self.rows.is_empty()
                    && !busy =>
            {
                Some(error.as_str())
            }
            _ => None,
        };
        // The history's own failure, while it has nothing else to show.
        let history_failure = match &self.history_status {
            HistoryStatus::Failed(error)
                if browsing
                    && (self.all_history || self.selected.is_some())
                    && self.history.is_empty() =>
            {
                Some(error.as_str())
            }
            _ => None,
        };
        if let Some(error) = &self.error
            && self.draft.is_none()
            && list_failure != Some(error.as_str())
            && history_failure != Some(error.as_str())
        {
            content = content.push(
                crate::design::body(error).class(cosmic::theme::Text::Custom(|theme| {
                    cosmic::iced::widget::text::Style {
                        color: Some(crate::design::destructive_color(theme)),
                        ..Default::default()
                    }
                })),
            );
        }
        if let Some(notice) = &self.notice {
            content = content.push(crate::design::body(notice));
        }
        if let Some(confirmation) = &self.confirmation {
            let question = confirmation.question;
            let remove = question == Question::RemoveAutomation;
            let answers = confirmation.automation.definition.when.is_event();
            let confirm = if remove {
                crate::ui_controls::button::destructive("Remove automation")
            } else {
                crate::ui_controls::button::secondary("Confirm")
            };
            content = content.push(crate::question::inline_question(
                question,
                widget::column::with_children(vec![
                    crate::design::title(match question {
                        Question::EnableAutomation if answers => {
                            "Let this automation answer permission prompts?"
                        }
                        Question::EnableAutomation => "Enable scheduled execution?",
                        Question::RunAutomationNow => "Run this automation now?",
                        _ => "Remove this automation?",
                    })
                    .into(),
                    // Removal launches nothing, so it names what goes rather
                    // than reviewing the launch settings again.
                    if remove {
                        crate::design::body(format!(
                            "{} · {}",
                            confirmation.automation.definition.name,
                            crate::ui_controls::display_path(&confirmation.automation.definition.agent.target.directory)
                        ))
                        .into()
                    } else {
                        launch_description(
                            &confirmation.automation,
                            self.accounts.iter().chain(&self.archived_accounts),
                        )
                    },
                    crate::design::body(if remove {
                        format!(
                            "{} Its finished runs stay in history for {} days. Active or uncertain work must be closed before removal.",
                            if answers {
                                "It stops answering permission prompts."
                            } else {
                                "It stops running on its schedule."
                            },
                            crate::automations::REMOVED_HISTORY_RETENTION_DAYS
                        )
                    } else if answers {
                        format!(
                            "{}. Its agent reads each waiting prompt and the session's recent conversation, then approves, denies or answers it as you would, or leaves it for you. It runs read-only. A prompt it hasn't answered within a minute stays yours, and you can turn it off for any session from its prompt.",
                            confirmation
                                .automation
                                .definition
                                .when
                                .event_summary()
                                .unwrap_or_default()
                        )
                    } else {
                        "The agent may change files and use tools allowed by these permissions. Confirm only this displayed launch configuration.".to_owned()
                    })
                    .into(),
                    widget::row::with_children(vec![
                        crate::ui_controls::button::secondary("Cancel")
                            .id(confirmation_cancel_id())
                            .on_press_maybe((!busy).then_some(Action::CancelConfirmation))
                            .into(),
                        confirm
                            .id(confirmation_confirm_id())
                            .on_press_maybe(
                                (!busy).then_some(Action::Confirm(confirmation.generation)),
                            )
                            .into(),
                    ])
                    .spacing(space::S)
                    .wrap()
                    .into(),
                ])
                .spacing(space::M)
                .width(Length::Fill),
            ));
        } else if let Some(draft) = &self.draft {
            content = content.push(draft.view(
                busy,
                &self.models,
                &self.turned_off,
                self.error.as_deref(),
                width,
            ));
        } else {
            if self.run.is_none() {
                if !self.all_history {
                    let query = self.search.to_lowercase();
                    for row in self.rows.iter().filter(|row| {
                        row.name.to_lowercase().contains(&query)
                            || [row.directory.to_string_lossy(), scope_label(row)]
                                .iter()
                                .any(|path| path.to_lowercase().contains(&query))
                    }) {
                        // An event says what starts it; a schedule, when.
                        let next = match row.event.as_ref().and_then(When::event_summary) {
                            Some(event) => event.to_owned(),
                            None => format!(
                                "Next: {}",
                                row.next.as_ref().map_or_else(
                                    || "—".to_owned(),
                                    |next| moment(calendar, next.due_ms)
                                )
                            ),
                        };
                        let selected = self
                            .selected
                            .as_ref()
                            .is_some_and(|selected| selected.id == row.id);
                        // A pause the system made and nobody has looked at
                        // is what Automations counts: it says so, with the
                        // unread mark, until the row is opened.
                        let unseen_pause = !row.enabled && self.unseen_pauses.contains(&row.id);
                        let status: Element<'_, Action> = if unseen_pause {
                            widget::row::with_children(vec![
                                crate::sidebar::attention_mark(
                                    crate::sidebar::AttentionState::Unread,
                                    crate::design::ROW_ICON_SIZE,
                                ),
                                crate::design::caption(UNSEEN_PAUSE).into(),
                            ])
                            .spacing(space::XXS)
                            .align_y(cosmic::iced::Alignment::Center)
                            .into()
                        } else {
                            crate::design::caption(match (row.enabled, &row.builtin) {
                                (true, None) => "Enabled",
                                (false, None) => "Paused",
                                (true, Some(_)) => "Enabled · Built-in",
                                (false, Some(_)) => "Paused · Built-in",
                            })
                            .into()
                        };
                        let mut row_content = widget::column::with_children(vec![
                            widget::button::custom(
                                widget::column::with_children(vec![
                                    crate::design::heading(&row.name).into(),
                                    status,
                                    crate::design::caption(scope_label(row)).into(),
                                    crate::design::caption(next).into(),
                                    crate::design::caption(format!(
                                        "Last: {}",
                                        self.last_label(row)
                                    ))
                                    .into(),
                                ])
                                .spacing(space::XS),
                            )
                            .name(if unseen_pause {
                                format!(
                                    "Select automation {}, {}",
                                    row.name,
                                    UNSEEN_PAUSE.to_lowercase()
                                )
                            } else {
                                format!("Select automation {}", row.name)
                            })
                            .class(crate::sidebar::sidebar_button_style(selected))
                            .selected(selected)
                            .padding(space::S)
                            .height(Length::Shrink)
                            .width(Length::Fill)
                            .on_press_maybe((!busy).then_some(Action::Select(row.id)))
                            .into(),
                        ])
                        .spacing(space::XS)
                        .width(Length::Fill);
                        if let Some(blocked) = &row.blocked {
                            row_content = row_content.push(crate::design::caption(blocked));
                        }
                        listing.push(crate::ui_controls::owned(row.id, row_content));
                    }
                    if listing.is_empty() && !self.rows.is_empty() {
                        listing.push(
                            crate::design::caption(if self.more {
                                "No loaded automations match."
                            } else {
                                "No automations match."
                            })
                            .into(),
                        );
                    }
                    if self.more {
                        listing.push(button("Load more automations", Action::More, !busy));
                    }
                    // A built-in the person removed can be added back, once
                    // every automation is loaded and none began as it.
                    let removed_builtins: Vec<&'static str> =
                        if self.more || !matches!(self.list_status, ListStatus::Loaded) {
                            Vec::new()
                        } else {
                            builtin::KEYS
                                .iter()
                                .copied()
                                .filter(|key| {
                                    !self.rows.iter().any(|row| {
                                        row.builtin
                                            .as_ref()
                                            .is_some_and(|reference| reference.key == *key)
                                    })
                                })
                                .collect()
                        };
                    if !removed_builtins.is_empty() && !self.rows.is_empty() {
                        listing.push(crate::design::section_heading("Built-in").into());
                        for key in &removed_builtins {
                            listing.push(button_owned(
                                format!("Add {}", builtin::name(key).unwrap_or(key)),
                                Action::AddBuiltin(key),
                                !busy && !self.targets.is_empty(),
                            ));
                        }
                    }
                    // A read in flight is announced by the header's progress,
                    // so no statement anticipates the list or selection it is
                    // about to replace. Rows already on screen keep theirs.
                    let empty = if self.selected.is_some()
                        || matches!(self.pending, Some((_, Pending::Show | Pending::Reload)))
                    {
                        None
                    } else if !self.rows.is_empty() {
                        Some(
                            crate::ui_controls::placeholder("Select an automation").detail(
                                "What starts it, its launch settings and its runs appear here.",
                            ),
                        )
                    } else if busy {
                        None
                    } else if let Some(error) = list_failure {
                        Some(
                            crate::ui_controls::placeholder("Couldn't load automations")
                                .icon(crate::ui_controls::Icon::Warning.handle())
                                .detail(error)
                                .action(
                                    crate::ui_controls::button::secondary("Retry")
                                        .on_press(Action::Refresh),
                                ),
                        )
                    } else if self.list_status == ListStatus::Unread {
                        // Another read, such as an alert's run, took the
                        // list's place before it was read; the next poll
                        // reads it.
                        Some(
                            crate::ui_controls::placeholder("Loading automations…")
                                .icon(crate::ui_controls::Icon::Alarm.handle()),
                        )
                    } else {
                        let placeholder = crate::ui_controls::placeholder("No automations yet")
                            .icon(crate::ui_controls::Icon::Alarm.handle())
                            .detail(
                                "Run an agent on a schedule, or when an agent asks for permission, in an open project. Automations keep running while this window is closed.",
                            );
                        Some(match removed_builtins.first() {
                            Some(key) => placeholder.action(
                                crate::ui_controls::button::secondary(format!(
                                    "Add {}",
                                    builtin::name(key).unwrap_or(key)
                                ))
                                .on_press_maybe(
                                    (!busy && !self.targets.is_empty())
                                        .then_some(Action::AddBuiltin(key)),
                                ),
                            ),
                            None => placeholder,
                        })
                    };
                    if let Some(empty) = empty {
                        scrolls = false;
                        content = content.push(empty);
                    }
                    if let Some(selected) = &self.selected {
                        // Status and actions lead; the instructions and launch
                        // settings, which can run long, unfold on request.
                        // Opening it acknowledges the pause's notice, so the
                        // header says what the notice did.
                        let state = if selected.enabled {
                            "Enabled".to_owned()
                        } else {
                            self.pause_cause()
                                .and_then(|cause| cause.pause_reason())
                                .map_or_else(
                                    || "Paused".to_owned(),
                                    |reason| format!("Paused · {reason}"),
                                )
                        };
                        let answers = selected.definition.when.is_event();
                        content =
                            content.push(crate::design::title(selected.definition.name.as_str()));
                        if let Some(reference) = &selected.definition.builtin {
                            content = content.push(
                                crate::design::caption(if builtin::unedited(&selected.definition) {
                                    "Built-in · Follows cagents' updates to it until you edit it"
                                } else if builtin::latest(&reference.key)
                                    .is_some_and(|latest| latest > reference.version)
                                {
                                    "Built-in · Edited, so it keeps your changes; restore the default to take cagents' newer version"
                                } else {
                                    "Built-in · Edited, so it keeps your changes"
                                })
                                .class(cosmic::theme::Text::Custom(crate::design::muted_text)),
                            );
                            if let Some(description) = builtin::description(&reference.key) {
                                content = content.push(crate::design::body(description));
                            }
                        }
                        content = content.push(crate::design::body(
                            match selected.definition.when.event_summary() {
                                Some(event) => format!("{state} · {event}"),
                                None => format!(
                                    "{state} · Next: {}",
                                    selected.next.as_ref().map_or_else(
                                        || "—".to_owned(),
                                        |next| next_moment(calendar, next, selected_zone.as_ref())
                                    ),
                                ),
                            },
                        ));
                        if let Some(blocked) = &selected.blocked {
                            content = content.push(crate::design::body(blocked));
                        }
                        let mut actions: Vec<Element<'_, Action>> = vec![
                            button("Edit", Action::Edit, !busy),
                            // Pausing, enabling or running relabels its
                            // button; the buttons after it stay put.
                            crate::ui_controls::button::secondary("Pause")
                                .instead("Enable…", !selected.enabled)
                                .id(question_opener_id(Question::EnableAutomation))
                                .on_press_maybe(if selected.enabled {
                                    (!busy).then_some(Action::Pause)
                                } else {
                                    (!busy && selected.blocked.is_none()).then_some(Action::Enable)
                                })
                                .into(),
                        ];
                        // A permission prompt starts it; nothing runs it by
                        // hand.
                        if !answers {
                            actions.push(
                                crate::ui_controls::button::secondary("Run now…")
                                    .id(question_opener_id(Question::RunAutomationNow))
                                    .instead(
                                        "Retry run…",
                                        self.manual_requests.get(&selected.id).is_some_and(
                                            |(revision, _)| {
                                                *revision == selected.execution_revision
                                            },
                                        ),
                                    )
                                    .on_press_maybe(
                                        (!busy
                                            && selected.active_firing.is_none()
                                            && selected.blocked.is_none())
                                        .then_some(Action::RunNow),
                                    )
                                    .into(),
                            );
                        }
                        actions.push(
                            crate::ui_controls::button::secondary("Remove…")
                                .id(question_opener_id(Question::RemoveAutomation))
                                .on_press_maybe(
                                    (!busy
                                        && selected.active_firing.is_none()
                                        && selected.blocked.is_none())
                                    .then_some(Action::Remove),
                                )
                                .into(),
                        );
                        if selected.definition.builtin.is_some()
                            && !builtin::unedited(&selected.definition)
                        {
                            actions.push(button("Restore default…", Action::RestoreDefault, !busy));
                        }
                        content = content
                            .push(widget::row::with_children(actions).spacing(space::S).wrap());
                        let open = self.launch_settings_open == Some(selected.id);
                        content = content
                            .push(crate::design::caption({
                                let directory = crate::ui_controls::display_path(
                                    &selected.definition.agent.target.directory,
                                );
                                match &selected.definition.when {
                                    When::Schedule(schedule) => format!(
                                        "{} · {directory}",
                                        schedule_description(
                                            schedule,
                                            selected_zone.as_ref(),
                                            calendar
                                        )
                                    ),
                                    // Where it answers and where its agent
                                    // runs are different places.
                                    When::PermissionPrompt { scope } => format!(
                                        "Answers prompts {} · Runs in {directory}",
                                        scope.label().to_lowercase()
                                    ),
                                }
                            }))
                            .push(
                                crate::ui_controls::button::disclosure(
                                    "Show instructions and launch settings",
                                    "Hide instructions and launch settings",
                                    open,
                                )
                                .on_press(Action::ToggleLaunchSettings),
                            );
                        if open {
                            content = content.push(launch_description(
                                selected,
                                self.accounts.iter().chain(&self.archived_accounts),
                            ));
                        }
                    }
                }
                if let Some(decisions) = self.decisions.as_ref().filter(|decisions| {
                    self.selected
                        .as_ref()
                        .is_some_and(|selected| selected.id == decisions.automation)
                }) {
                    content = content.push(self.decisions_view(decisions, calendar, busy));
                }
                if self.selected.is_some() || self.all_history {
                    if self.selected.is_some() {
                        content = content.push(crate::design::title("Run history"));
                    }
                    let empty = match &self.history_status {
                        HistoryStatus::Loading if self.history.is_empty() => {
                            Some(crate::ui_controls::placeholder("Loading run history…"))
                        }
                        HistoryStatus::Failed(error) if self.history.is_empty() => Some(
                            crate::ui_controls::placeholder("Couldn't load run history")
                                .icon(crate::ui_controls::Icon::Warning.handle())
                                .detail(error)
                                .action(
                                    crate::ui_controls::button::secondary("Retry")
                                        .on_press_maybe((!busy).then_some(Action::History)),
                                ),
                        ),
                        HistoryStatus::Failed(_) => {
                            content = content.push(crate::design::caption(
                                "Couldn't read run history just now; trying again. These runs may be out of date.",
                            ));
                            None
                        }
                        HistoryStatus::Loaded if self.history.is_empty() => Some(
                            crate::ui_controls::placeholder(if self.all_history {
                                "No run history available"
                            } else {
                                "No runs yet"
                            })
                            .icon(crate::ui_controls::Icon::History.handle())
                            .detail(if self.all_history {
                                "Runs of every automation appear here, newest first."
                            } else if self
                                .selected
                                .as_ref()
                                .is_some_and(|selected| selected.definition.when.is_event())
                            {
                                "Runs appear here when an agent asks for permission while it's enabled."
                            } else {
                                "Runs appear here when the schedule fires or you choose Run now."
                            }),
                        ),
                        HistoryStatus::Unrequested
                        | HistoryStatus::Loading
                        | HistoryStatus::Loaded => None,
                    };
                    if let Some(empty) = empty {
                        // History alone centers its state; under a selected
                        // automation it follows the details.
                        if self.all_history {
                            scrolls = false;
                            content = content.push(empty);
                        } else {
                            content = content.push(empty.height(Length::Shrink));
                        }
                    }
                    if !self.history.is_empty() {
                        content = content.push(crate::design::caption(format!(
                            "Keeps up to {} finished entries per automation, and a removed automation's finished entries for {} days. Runs still in progress or needing your attention stay.",
                            crate::automations::HISTORY_RETAINED_ROWS,
                            crate::automations::REMOVED_HISTORY_RETENTION_DAYS,
                        )));
                    }
                    for firing in &self.history {
                        let origin = match &firing.trigger {
                            // A group's state label already gives its time range.
                            crate::automations::Trigger::Scheduled { .. }
                                if firing.skipped_occurrences.is_some() =>
                            {
                                "Scheduled".to_owned()
                            }
                            crate::automations::Trigger::Manual { .. } => {
                                format!("{} · Manual", ago(calendar, firing.created_ms))
                            }
                            // The run is known by the time it was due, which a
                            // late start would otherwise shift.
                            crate::automations::Trigger::Scheduled { occurrence } => {
                                format!("{} · Scheduled", ago(calendar, occurrence.due_ms))
                            }
                            crate::automations::Trigger::PermissionPrompts { prompts, .. } => {
                                format!(
                                    "{} · {prompts} permission prompt{}",
                                    ago(calendar, firing.created_ms),
                                    if *prompts == 1 { "" } else { "s" }
                                )
                            }
                        };
                        content = content.push(crate::ui_controls::owned(
                            firing.id,
                            button_owned(
                                format!(
                                    "{}{} · {}{}",
                                    // Under one automation, its name would
                                    // repeat on every row.
                                    if self.all_history {
                                        format!("{} · ", firing.name)
                                    } else {
                                        String::new()
                                    },
                                    origin,
                                    firing_state_label(firing, calendar),
                                    if firing.release_pending {
                                        " · Session release pending"
                                    } else {
                                        ""
                                    }
                                ),
                                Action::Run(firing.id),
                                !busy,
                            ),
                        ));
                    }
                    if self.history_next.is_some() {
                        content = content.push(button("Older runs", Action::MoreHistory, !busy));
                    }
                }
                if let Some(selected) = &self.selected {
                    let open = self.lifecycle_open == Some(selected.id);
                    content = content.push(crate::design::title("Lifecycle")).push(
                        crate::ui_controls::button::disclosure(
                            "Show lifecycle receipts",
                            "Hide lifecycle receipts",
                            open,
                        )
                        .on_press_maybe((!busy || open).then_some(Action::Lifecycle)),
                    );
                    if !open {
                    } else if let Some(page) = &self.lifecycle {
                        if page.events.is_empty() {
                            content =
                                content.push(crate::design::body("No recorded lifecycle events."));
                        }
                        for event in &page.events {
                            let actor = event.actor.label();
                            content = content.push(crate::design::body(format!(
                                "{} · {} · {} · Revision {}",
                                moment(calendar, event.occurred_ms),
                                event.cause.label(),
                                actor,
                                event.revision,
                            )));
                            if let Some(firing) = event.firing {
                                content = content.push(button_owned(
                                    format!("Inspect run {firing}"),
                                    Action::Run(firing),
                                    !busy,
                                ));
                            }
                        }
                        if page.earlier_events_unavailable {
                            content = content.push(crate::design::body(
                                "Earlier lifecycle events are unavailable. Their actor and cause are unknown.",
                            ));
                        }
                        if page.next.is_some()
                            && page.events.len() < crate::automations::MAX_LIFECYCLE_EVENTS
                        {
                            content = content.push(button(
                                "Older lifecycle events",
                                Action::MoreLifecycle,
                                !busy,
                            ));
                        }
                    } else {
                        content =
                            content.push(crate::design::caption("Reading lifecycle receipts…"));
                    }
                }
            }
            if let Some(run) = &self.run {
                content = content.push(breadcrumb(self.run_trail(run), "Run", Some(1), busy));
                content = content
                    .push(crate::design::title(format!(
                        "{} · {}",
                        run.definition.name,
                        firing_state_label(&run.firing, calendar)
                    )))
                    .push(crate::design::body(
                        if run.firing.skipped_occurrences.is_some() {
                            format!(
                                "Target: {}",
                                crate::ui_controls::display_path(
                                    &run.definition.agent.target.directory
                                )
                            )
                        } else {
                            format!(
                                "Started: {}\nTarget: {}",
                                moment(calendar, run.firing.created_ms),
                                crate::ui_controls::display_path(
                                    &run.definition.agent.target.directory
                                )
                            )
                        },
                    ));
                if let Some(finished) = run.firing.finished_ms {
                    content = content.push(crate::design::body(format!(
                        "Finished: {}",
                        moment(calendar, finished)
                    )));
                }
                if run.firing.release_pending {
                    content = content.push(crate::design::body(
                        "Session release pending. New runs cannot start until cleanup finishes.",
                    ));
                }
                if let Some(diagnostic) = &run.firing.diagnostic {
                    content = content.push(crate::design::body(diagnostic));
                }
                if let Some(result) = run.run.as_ref().map(|run| &run.result) {
                    // A run that never started has no result text; an empty
                    // body would leave a blank row above the controls.
                    if !result.text.is_empty() {
                        content = content.push(crate::design::body(result.text.as_str()));
                    }
                    if let Some(diagnostic) = &result.diagnostic
                        && run.firing.diagnostic.as_ref() != Some(diagnostic)
                    {
                        content = content.push(crate::design::body(diagnostic));
                    }
                    if result.truncated {
                        content = content.push(crate::design::body(
                            "This result was shortened to keep history bounded.",
                        ));
                    }
                }
                let open_agent = run_agent_for_open(run);
                content = content.push(
                    widget::row::with_children(vec![
                        button(
                            "Cancel run",
                            Action::CancelRun,
                            !busy && can_cancel_run(run),
                        ),
                        crate::ui_controls::button::secondary("Open agent")
                            .id(open_run_agent_id(run.firing.id))
                            .on_press_maybe(
                                (!busy && open_agent.is_ok()).then_some(Action::OpenSession),
                            )
                            .into(),
                    ])
                    .spacing(space::S)
                    .wrap(),
                );
                if run.firing.state.is_active() && run.chat_detached {
                    content = content.push(crate::design::caption(
                        "This chat is now managed from the workspace.",
                    ));
                }
                if let Err(reason) = open_agent {
                    content = content.push(crate::design::caption(reason));
                }
            }
        }
        let vertical =
            || cosmic::iced::widget::scrollable::Direction::Vertical(crate::design::scrollbar());
        let content: Element<'_, Action> = if scrolls {
            crate::interaction::overflow_fade_y(
                widget::scrollable(content.padding(crate::design::with_vertical_rail(
                    cosmic::iced::Padding::from(space::L),
                )))
                .direction(vertical())
                .height(Length::Fill)
                .width(Length::Fill),
                crate::design::base,
            )
        } else {
            content.padding(space::L).height(Length::Fill).into()
        };
        let body = if listing.is_empty() {
            content
        } else {
            let mut search = crate::ui_controls::field::search("Filter automations", &self.search)
                .on_input(Action::Search)
                .width(Length::Fill);
            if !self.search.is_empty() {
                search = search.trailing_icon(crate::ui_controls::field::clear(Action::Search(
                    String::new(),
                )));
            }
            let side_by_side = width >= SIDE_BY_SIDE_WIDTH;
            // The field stays put while its rows scroll beneath it.
            let list = widget::column::with_children(vec![
                widget::container(search)
                    .padding([space::S, space::S, 0.0, space::S])
                    .into(),
                crate::interaction::overflow_fade_y(
                    widget::scrollable(
                        widget::column::with_children(listing)
                            .spacing(space::XS)
                            .padding(crate::design::with_vertical_rail(
                                cosmic::iced::Padding::from([0.0, space::S, space::S, space::S]),
                            )),
                    )
                    .direction(vertical())
                    .height(if side_by_side {
                        Length::Fill
                    } else {
                        Length::Shrink
                    }),
                    crate::design::base,
                ),
            ])
            .spacing(space::XS);
            if side_by_side {
                widget::row::with_children(vec![
                    widget::container(list)
                        .width(LIST_WIDTH)
                        .height(Length::Fill)
                        .into(),
                    crate::design::vertical_rule(),
                    content,
                ])
                .height(Length::Fill)
                .into()
            } else {
                // Stacked, the list takes the height of its rows up to a
                // share of the pane, leaving the rest to the selection.
                widget::column::with_children(vec![
                    widget::container(list)
                        .width(Length::Fill)
                        .max_height(size.height * STACKED_LIST_SHARE)
                        .into(),
                    crate::design::horizontal_rule(),
                    content,
                ])
                .height(Length::Fill)
                .into()
            }
        };
        widget::column::with_children(vec![
            self.header(busy, width),
            crate::design::horizontal_rule(),
            body,
        ])
        .width(Length::Fill)
        .height(Length::Fill)
        .into()
    }
}

impl State {
    /// What an automation that answers permission prompts decided: its
    /// latest decisions, or every one it kept, each opening its session.
    fn decisions_view<'a>(
        &'a self,
        decisions: &'a Decisions,
        calendar: &Calendar,
        busy: bool,
    ) -> Element<'a, Action> {
        let mut section =
            widget::column::with_children(vec![crate::design::title("Decisions").into()])
                .spacing(space::XS);
        if let Some(error) = &decisions.error {
            section = section.push(
                crate::design::caption(error.as_str())
                    .class(cosmic::theme::Text::Custom(crate::design::destructive_text)),
            );
        }
        let Some(list) = &decisions.list else {
            return section.into();
        };
        if list.is_empty() {
            return section
                .push(
                    crate::design::caption(
                        "No decisions yet. Each prompt it approves, denies, answers or leaves for you appears here.",
                    )
                    .class(cosmic::theme::Text::Custom(crate::design::muted_text)),
                )
                .into();
        }
        let shown = if decisions.all {
            list.len()
        } else {
            list.len().min(RECENT_DECISIONS)
        };
        section = section.extend(list[..shown].iter().map(|decision| {
            decision_row(
                decision,
                self.session_titles.get(&decision.session).cloned(),
                calendar,
            )
        }));
        if decisions.all || list.len() > RECENT_DECISIONS {
            section = section.push(
                crate::ui_controls::button::disclosure(
                    "Show all decisions",
                    "Show only the latest",
                    decisions.all,
                )
                .on_press_maybe((!busy).then_some(Action::AllDecisions(!decisions.all))),
            );
        }
        section.into()
    }
}

/// One decision: what it did to what the prompt asked, then the session and
/// its reason, opening the session it answered.
fn decision_row<'a>(
    decision: &'a Decision,
    session: Option<String>,
    calendar: &Calendar,
) -> Element<'a, Action> {
    let mut caption = session.unwrap_or_else(|| "A session not open here".into());
    let reason = (!decision.reason.is_empty() && decision.outcome != Outcome::Superseded)
        .then(|| decision.reason.clone());
    if let Some(reason) = &reason {
        caption.push_str(" — ");
        caption.push_str(reason);
    }
    let at = crate::ui_controls::recorded_ms(decision.at_ms);
    let mut row = crate::ui_controls::list_row(
        None,
        format!("{} · {}", decision.outcome.label(), decision.asked()),
    )
    .caption(caption);
    if let Some(at) = at {
        row = row.trailing(
            crate::design::caption(calendar.compact(at).text)
                .class(cosmic::theme::Text::Custom(crate::design::muted_text)),
        );
    }
    let row = row.on_press(Action::OpenPromptSession(decision.session));
    // The caption is cut to one line; the whole reason is a hover away,
    // with the full time of the decision.
    match (reason, at.map(|at| calendar.full(at))) {
        (Some(reason), Some(full)) => {
            crate::interaction::tooltip(row, crate::interaction::RichTip::new(reason).note(full))
        }
        (Some(tip), None) | (None, Some(tip)) => crate::interaction::tooltip(row, tip),
        (None, None) => row.into(),
    }
}

impl Draft {
    fn view<'a>(
        &'a self,
        busy: bool,
        models: &'a Models,
        turned_off: &BTreeSet<Provider>,
        error: Option<&'a str>,
        width: f32,
    ) -> Element<'a, Action> {
        let offered = self.offered_providers(turned_off);
        let provider_accounts = self
            .accounts
            .iter()
            .enumerate()
            .filter(|(_, account)| account.provider == provider(self.provider))
            .collect::<Vec<_>>();
        let work = widget::column::with_children(vec![
            input("Name", &self.name, Field::Name),
            crate::design::caption("Project / working directory").into(),
            crate::ui_controls::field::select(
                self.targets
                    .iter()
                    .map(|target| target.label.clone())
                    .collect::<Vec<_>>(),
                self.target,
                Action::Target,
            )
            .into(),
            crate::design::caption("Provider").into(),
            crate::ui_controls::field::select(
                offered
                    .iter()
                    .map(|index| AUTOMATION_PROVIDERS[*index].label())
                    .collect::<Vec<_>>(),
                offered.iter().position(|index| *index == self.provider),
                move |choice| Action::Provider(offered[choice]),
            )
            .into(),
            crate::design::caption("Account").into(),
            crate::ui_controls::field::select(
                provider_accounts
                    .iter()
                    .map(|(_, account)| account.label.clone())
                    .collect::<Vec<_>>(),
                provider_accounts
                    .iter()
                    .position(|(index, _)| Some(*index) == self.account),
                Action::Account,
            )
            .into(),
            self.model_picker(models),
            self.effort_picker(models),
            crate::design::caption("Instructions").into(),
            crate::ui_controls::field::editor("Automation instructions", &self.prompt)
                .on_action(Action::Prompt)
                .on_cursor(Action::PromptCursor)
                .height(220)
                .into(),
        ])
        .spacing(space::S)
        .width(Length::Fill);
        let mut schedule = widget::column::with_children(vec![
            crate::design::caption("Starts").into(),
            crate::ui_controls::field::select(
                TRIGGERS.to_vec(),
                Some(self.trigger),
                Action::Trigger,
            )
            .into(),
        ])
        .spacing(space::S)
        .width(Length::Fill);
        if self.answers_prompts() {
            schedule = schedule
                .push(crate::design::caption("Answers prompts from"))
                .push(crate::ui_controls::field::select(
                    SCOPES.iter().map(|scope| scope.label()).collect::<Vec<_>>(),
                    SCOPES.iter().position(|scope| *scope == self.scope),
                    Action::Scope,
                ))
                .push(crate::design::caption(
                    "Each run is shown the prompts waiting, after its instructions, and answers each as you would or leaves it for you. One answering this project's prompts comes before one answering every project's. A prompt not answered within a minute stays yours.",
                ));
        } else {
            schedule = schedule.push(crate::design::caption("Repeat")).push(
                crate::ui_controls::field::select(
                    SCHEDULES.to_vec(),
                    Some(self.schedule),
                    Action::Schedule,
                ),
            );
            if self.schedule == 4 {
                schedule = schedule.push(input("Five-field cron", &self.cron, Field::Cron));
            } else {
                let mut time = Vec::new();
                if self.schedule != 0 {
                    time.push(input("Hour (0–23)", &self.hour, Field::Hour));
                }
                time.push(input("Minute (0–59)", &self.minute, Field::Minute));
                schedule = schedule.push(widget::row::with_children(time).spacing(space::S));
                if self.schedule == 3 {
                    schedule = schedule.push(crate::ui_controls::field::select(
                        WEEKDAYS.to_vec(),
                        Some(self.weekday),
                        Action::Weekday,
                    ));
                }
            }
            schedule = schedule.push(self.timezone_picker()).push(self.next_run());
        }
        schedule = schedule
            .push(crate::design::horizontal_rule())
            .push(
                crate::ui_controls::field::checkbox(self.reuse)
                    .label("Continue in the same agent")
                    .on_toggle(Action::Reuse),
            )
            .push(crate::design::caption(match self.surface {
                Surface::Chat => {
                    "Otherwise, each run starts a fresh chat. If you take over a chat, the next run starts a new one."
                }
                Surface::Terminal => {
                    "Otherwise, each run starts a fresh session. Taking over the agent pauses reuse."
                }
            }));
        if self.reuse {
            let times = self.reuse_times();
            let chosen = times.iter().position(|time| *time == self.reuse_minutes);
            schedule = schedule
                .push(crate::design::caption("Start over when idle for"))
                .push(crate::ui_controls::field::select(
                    times.into_iter().map(reuse_time_label).collect::<Vec<_>>(),
                    chosen,
                    Action::ReuseTime,
                ));
        }
        schedule = schedule
            .push(
                crate::ui_controls::field::checkbox(self.visibility == Visibility::Headfull)
                    .label("Show the agent in the workspace")
                    .on_toggle(Action::ShowAgent),
            )
            .push(crate::design::caption(
                "When off, open saved conversations from run history.",
            ));
        let work = form_section("Work", "What the agent should do", work.into());
        let schedule = form_section("When", "What starts its runs", schedule.into());
        let layout: Element<'a, Action> = if width >= 820.0 {
            widget::row::with_children(vec![
                widget::container(work).width(Length::FillPortion(2)).into(),
                widget::container(schedule)
                    .width(Length::FillPortion(1))
                    .into(),
            ])
            .spacing(space::L)
            .into()
        } else {
            widget::column::with_children(vec![work, schedule])
                .spacing(space::L)
                .into()
        };
        let mut heading = vec![
            crate::design::heading(if self.base.is_some() {
                "Edit automation"
            } else {
                "New automation"
            })
            .into(),
        ];
        if let Some(reference) = &self.builtin {
            heading.push(
                crate::design::caption(format!(
                    "Built-in: {}. Your edits are kept when cagents updates its default.",
                    builtin::name(&reference.key).unwrap_or(&reference.key)
                ))
                .class(cosmic::theme::Text::Custom(crate::design::muted_text))
                .into(),
            );
        }
        let mut fields = widget::column::with_children(vec![
            widget::column::with_children(heading)
                .spacing(space::XXS)
                .into(),
            layout,
            crate::ui_controls::button::disclosure(
                "Show advanced settings",
                "Hide advanced settings",
                self.advanced,
            )
            .on_press(Action::ToggleAdvanced)
            .into(),
        ])
        .spacing(space::L)
        .width(Length::Fill);
        if self.advanced && self.answers_prompts() {
            // Its agent reads conversation anyone could have put words in, so
            // it never writes or stops to ask, and a precheck would spend the
            // minute a prompt waits.
            fields = fields.push(form_section(
                "Execution",
                "Fixed for an automation that answers prompts",
                crate::design::caption(
                    match crate::automations::prompts::read_only_mode(provider(self.provider)) {
                        Some(mode) => format!(
                            "Runs in {}'s {mode} mode, without a precheck: it reads what agents wrote, so it can't change files or stop to ask.",
                            provider(self.provider).label()
                        ),
                        None => format!(
                            "{} can't answer permission prompts: only a provider that can run read-only can.",
                            provider(self.provider).label()
                        ),
                    },
                )
                .into(),
            ));
        } else if self.advanced {
            let mut advanced = widget::column::with_children(vec![
                input("Permission mode", &self.permission, Field::Permission),
                crate::design::caption("Leave blank to use the provider default.").into(),
                crate::ui_controls::field::checkbox(self.precheck)
                    .label("Run a shell precheck")
                    .on_toggle(Action::Precheck)
                    .into(),
            ])
            .spacing(space::S);
            if self.precheck {
                advanced = advanced
                    .push(crate::design::caption(
                        "Runs in the selected directory. A non-zero exit skips the agent.",
                    ))
                    .push(
                        crate::ui_controls::field::editor("Precheck shell command", &self.shell)
                            .on_action(Action::Shell)
                            .on_cursor(Action::ShellCursor)
                            .height(120),
                    )
                    .push(input(
                        "Timeout in seconds (1–300)",
                        &self.timeout,
                        Field::Timeout,
                    ));
            }
            fields = fields.push(form_section(
                "Execution",
                "Optional permissions and precheck",
                advanced.into(),
            ));
        }
        fields = fields.push(crate::design::caption(if self.answers_prompts() {
            "New automations start paused. Changes to what starts it or how it runs pause existing automations. Runs never overlap; prompts that arrive during a run wait for the next."
        } else {
            "New automations start paused. Changes to schedule or execution settings pause existing automations. Runs never overlap; missed runs older than 15 minutes are skipped."
        }));
        if let Some(error) = error {
            fields = fields.push(
                crate::design::body(error).class(cosmic::theme::Text::Custom(|theme| {
                    cosmic::iced::widget::text::Style {
                        color: Some(crate::design::destructive_color(theme)),
                        ..Default::default()
                    }
                })),
            );
        }
        let fields = fields.push(
            widget::row::with_children(vec![
                button("Cancel", Action::CancelEdit, !busy),
                crate::ui_controls::button::primary("Save automation")
                    .on_press_maybe((!busy).then_some(Action::Save))
                    .into(),
            ])
            .spacing(space::S)
            .wrap(),
        );
        widget::container(fields)
            .max_width(1040)
            .width(Length::Fill)
            .into()
    }
}

use crate::launch_form::section as form_section;

impl Draft {
    /// The timezone is typed to search the system's zones; a match fills it.
    fn timezone_picker(&self) -> Element<'_, Action> {
        let mut column = widget::column::with_children(vec![
            crate::design::body("Timezone").into(),
            crate::ui_controls::field::search("Search timezones, e.g. Vancouver", &self.timezone)
                .on_input(|value| Action::Field(Field::Timezone, value))
                .into(),
        ])
        .spacing(space::XS);
        if let Some(matches) = &self.timezone_matches {
            if matches.is_empty() {
                column = column.push(crate::design::caption(if self.timezone.trim().is_empty() {
                    "Type a city or region to find its timezone."
                } else {
                    "No timezone matches this search."
                }));
            }
            for name in matches.iter().copied() {
                column = column.push(
                    widget::button::custom(crate::design::body(name))
                        .class(crate::ui_controls::control_style(false, None))
                        .width(Length::Fill)
                        .on_press(Action::Field(Field::Timezone, name.to_owned())),
                );
            }
        }
        column.into()
    }

    /// When the schedule as entered runs next, or why it cannot run.
    fn next_run(&self) -> Element<'_, Action> {
        let calendar = Calendar::now();
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |elapsed| elapsed.as_millis() as u64);
        let text = self
            .schedule()
            .and_then(|schedule| {
                let compiled = crate::automations::schedule::Compiled::new(&schedule)?;
                let next = compiled.next_after(now)?;
                Ok(next_moment(&calendar, &next, Some(compiled.timezone())))
            })
            .map_or_else(|error| error, |next| format!("Next run: {next}"));
        crate::design::caption(text).into()
    }

    fn model_picker<'a>(&'a self, models: &'a Models) -> Element<'a, Action> {
        self.launch
            .model_picker(provider(self.provider), models, Action::Model, |value| {
                Action::Field(Field::Model, value)
            })
    }

    fn effort_picker<'a>(&'a self, models: &'a Models) -> Element<'a, Action> {
        self.launch
            .effort_picker(provider(self.provider), models, Action::Effort)
    }
}

/// A schedule as a person reads it, in its own timezone.
fn schedule_phrase(pattern: &SchedulePattern) -> String {
    match pattern {
        SchedulePattern::Hourly { minute } => format!("Every hour at :{minute:02}"),
        SchedulePattern::Daily { hour, minute } => format!("Every day at {hour:02}:{minute:02}"),
        SchedulePattern::Weekdays { hour, minute } => {
            format!("Weekdays at {hour:02}:{minute:02}")
        }
        SchedulePattern::Weekly {
            weekday,
            hour,
            minute,
        } => match WEEKDAYS.get(usize::from(*weekday).wrapping_sub(1)) {
            Some(day) => format!("Every {day} at {hour:02}:{minute:02}"),
            None => "Invalid schedule".into(),
        },
        // A cron in words where it has them; the expression is the editor's.
        SchedulePattern::Cron { .. } => pattern.expression().map_or_else(
            |_| "Invalid schedule".into(),
            |cron| {
                crate::automations::schedule::cadence(&cron)
                    .unwrap_or_else(|| format!("Cron {cron}"))
            },
        ),
    }
}

fn launch_description<'a>(
    automation: &'a Automation,
    mut accounts: impl Iterator<Item = &'a AccountChoice>,
) -> Element<'a, Action> {
    let definition = &automation.definition;
    let account = accounts
        .find(|account| Some(&account.id) == definition.agent.account.as_ref())
        .map(|account| account.label.as_str())
        .unwrap_or("Saved account is unavailable");
    let description = format!(
        "Provider: {}\nAccount: {}\nProject: {}\nDirectory: {}\nModel: {}\nReasoning effort: {}\nPermissions: {}\nSession: {}\n{}\nRevision: {}",
        provider_index(definition.agent.provider)
            .map_or(definition.agent.provider.label(), |index| {
                AUTOMATION_PROVIDERS[index].label()
            }),
        account,
        crate::ui_controls::display_path(crate::workspace_model::primary_checkout(
            &definition.agent.target.repository,
        )),
        crate::ui_controls::display_path(&definition.agent.target.directory),
        definition
            .agent
            .model
            .as_deref()
            .unwrap_or("Provider default"),
        definition
            .agent
            .reasoning_effort
            .as_deref()
            .unwrap_or("Provider default"),
        definition
            .agent
            .permission_mode
            .as_deref()
            .unwrap_or("Provider default"),
        match (definition.session_mode, definition.reuse_minutes) {
            (SessionMode::Fresh, _) => "Fresh".to_owned(),
            (SessionMode::Reuse, None) => "Reuse this automation's agent".to_owned(),
            (SessionMode::Reuse, Some(minutes)) => format!(
                "Reuse this automation's agent, starting a new one after {} idle",
                reuse_time_label(Some(minutes))
            ),
        },
        match &definition.when {
            When::Schedule(schedule) => format!(
                "Schedule: {} ({})",
                schedule
                    .pattern
                    .expression()
                    .unwrap_or_else(|_| "Invalid schedule".into()),
                schedule.timezone
            ),
            When::PermissionPrompt { scope } => format!(
                "Starts: {} ({})",
                definition.when.event_summary().unwrap_or_default(),
                scope.label().to_lowercase()
            ),
        },
        automation.revision
    );
    let mut column = widget::column::with_children(vec![
        crate::design::body(description).into(),
        crate::design::body(definition.prompt.as_str()).into(),
    ])
    .spacing(space::S);
    if let Some(precheck) = &definition.precheck {
        column = column.push(crate::design::body(format!(
            "Shell precheck ({} seconds):\n{}",
            precheck.timeout_seconds, precheck.command
        )));
    }
    column.into()
}
/// What the header's progress says a command in flight is doing.
/// What was read of why the system paused an automation; see
/// [`State::pause_cause`].
#[derive(Clone, Copy, Debug)]
struct PauseCause {
    id: Uuid,
    updated_ms: u64,
    cause: Option<crate::automations::LifecycleCause>,
}

/// The system's cause of the last pause in `events`, newest first: the first
/// receipt that paused without the user, unless the user paused it or it was
/// enabled again since.
fn system_pause(
    events: &[crate::automations::LifecycleEvent],
) -> Option<crate::automations::LifecycleCause> {
    use crate::automations::LifecycleCause as Cause;
    events
        .iter()
        .take_while(|event| !event.enabled)
        .find(|event| {
            event.cause.pause_reason().is_some()
                || matches!(event.cause, Cause::Created | Cause::Disabled)
        })
        .and_then(|event| event.cause.pause_reason().map(|_| event.cause))
}

fn progress_label(pending: Pending) -> &'static str {
    match pending {
        Pending::List { .. } => "Loading automations…",
        Pending::Show => "Loading automation…",
        Pending::Reload => "Loading automation…",
        Pending::Save => "Saving automation…",
        Pending::Mutate => "Updating automation…",
        Pending::History { .. } => "Loading run history…",
        Pending::Lifecycle { .. } => "Loading lifecycle…",
        Pending::ViewRun | Pending::RefreshRun { background: false } => "Loading run…",
        Pending::OpenRun => "Opening agent…",
        // Background reads draw no progress, but name themselves should one
        // ever be shown.
        Pending::RefreshList | Pending::RefreshLoadedList(_) => "Refreshing automations…",
        Pending::RefreshAutomation => "Refreshing automation…",
        Pending::PauseCause { .. } | Pending::RefreshLifecycle { .. } => "Loading lifecycle…",
        Pending::RefreshHistory { .. } | Pending::RefreshOlderHistory { .. } => {
            "Refreshing run history…"
        }
        Pending::RefreshRun { background: true } => "Refreshing run…",
        Pending::Decisions { .. } => "Loading decisions…",
    }
}

/// The levels above the current page on one line, then the page itself.
///
/// A level with a press message is a way back to it, drawn unavailable while
/// `busy`; one without cannot be returned to and is plain text. The level at
/// `name` names an automation. It alone gives up width, ending in an
/// ellipsis with its full text in a tooltip, so the views and the current
/// page around it always keep their whole labels.
fn breadcrumb<'a>(
    parents: impl IntoIterator<Item = (&'a str, Option<Action>)>,
    current: &'a str,
    name: Option<usize>,
    busy: bool,
) -> Element<'a, Action> {
    let label = |text: &'a str| crate::ui_controls::fade_text(text);
    let mut trail = widget::row::with_capacity(5)
        .spacing(space::XXS)
        .align_y(Alignment::Center);
    for (index, (text, action)) in parents.into_iter().enumerate() {
        let named = name == Some(index);
        let crumb: Element<'a, Action> = match action {
            Some(action) => {
                let back = format!("Back to {text}");
                crate::interaction::tooltip(
                    widget::button::custom(label(text))
                        .name(back.clone())
                        .class(crumb_style())
                        .padding([space::XXS, space::XS])
                        .on_press_maybe((!busy).then_some(action)),
                    back,
                )
            }
            None => {
                let crumb = widget::container(
                    label(text).class(cosmic::theme::Text::Custom(crate::design::muted_text)),
                )
                .padding([space::XXS, space::XS]);
                if named {
                    crate::interaction::tooltip(crumb, text)
                } else {
                    crumb.into()
                }
            }
        };
        trail = trail
            .push(if named {
                crate::ui_controls::shrinkable(crumb)
            } else {
                crumb
            })
            .push(crate::ui_controls::passive_icon(
                crate::ui_controls::Icon::ChevronRight.handle(),
                crate::design::COMPACT_ICON_SIZE,
            ));
    }
    trail.push(label(current)).into()
}

/// A trail level that leads back: quiet until hovered, as a peer view tab
/// is, and visibly unavailable while a command is in flight.
fn crumb_style() -> cosmic::theme::Button {
    use cosmic::iced::Background;
    // Focus rings the crumb rather than filling it: a filled crumb reads as
    // the level the trail is on.
    let appearance = |focused: bool, theme: &cosmic::Theme| {
        crate::ui_controls::focus_ring(
            widget::button::Style {
                text_color: Some(crate::design::muted_color(theme)),
                ..crate::design::button_style()
            },
            focused,
            theme,
        )
    };
    cosmic::theme::Button::Custom {
        active: Box::new(appearance),
        disabled: Box::new(move |theme| widget::button::Style {
            text_color: Some(crate::design::disabled_color(theme)),
            ..appearance(false, theme)
        }),
        hovered: Box::new(move |focused, theme| widget::button::Style {
            background: Some(Background::Color(crate::ui_controls::hover_fill(theme))),
            text_color: Some(theme.current_container().component.on.into()),
            ..appearance(focused, theme)
        }),
        pressed: Box::new(move |focused, theme| widget::button::Style {
            background: Some(Background::Color(crate::ui_controls::pressed_fill(theme))),
            text_color: Some(theme.current_container().component.on.into()),
            ..appearance(focused, theme)
        }),
    }
}

fn button(label: &'static str, action: Action, enabled: bool) -> Element<'static, Action> {
    let mut button = crate::ui_controls::button::secondary(label);
    if enabled {
        button = button.on_press(action);
    }
    button.into()
}
fn button_owned(label: String, action: Action, enabled: bool) -> Element<'static, Action> {
    // List and history entries can span several lines. Standard buttons reserve
    // a single-line height, hiding target and scheduling details.
    let mut button = widget::button::custom(crate::design::body(label.clone()))
        .name(label)
        .padding(space::M)
        .class(crate::sidebar::sidebar_button_style(false))
        .height(Length::Shrink);
    if enabled {
        button = button.on_press(action);
    }
    button.width(Length::Fill).into()
}
/// What a foreground read or command in flight is waiting for, as a spinner
/// with its name: the pane's own reads keep it current, so it is not a
/// control.
fn progress_indicator(label: &'static str) -> Element<'static, Action> {
    crate::interaction::tooltip(
        widget::container(crate::ui_controls::activity_spinner(
            14.0,
            crate::design::muted_color,
        ))
        .center(Length::Fixed(crate::design::PRIMARY_CONTROL_SIZE)),
        label,
    )
}
pub fn open_run_agent_id(firing: Uuid) -> widget::Id {
    widget::Id::new(format!("automation.open-run-agent-{firing}"))
}
/// Where the discard question opens: on keeping the draft, since
/// discarding it loses the changes for good.
pub fn draft_dialog_focus_id() -> widget::Id {
    crate::question::Question::DiscardAutomationDraft
        .initial_focus(draft_dialog_keep_id(), draft_dialog_discard_id())
}
/// The control that asks `question`, where the keyboard returns when it is
/// dismissed.
pub fn question_opener_id(question: Question) -> widget::Id {
    widget::Id::new(match question {
        Question::EnableAutomation => "automation.enable",
        Question::RunAutomationNow => "automation.run-now",
        _ => "automation.remove",
    })
}
pub fn confirmation_cancel_id() -> widget::Id {
    widget::Id::new("automation.confirmation.cancel")
}
pub fn confirmation_confirm_id() -> widget::Id {
    widget::Id::new("automation.confirmation.confirm")
}
pub fn draft_dialog_keep_id() -> widget::Id {
    widget::Id::new("dialog.automation-draft.keep")
}
pub fn draft_dialog_discard_id() -> widget::Id {
    widget::Id::new("dialog.automation-draft.discard")
}
pub fn draft_editor_focus_id() -> widget::Id {
    widget::Id::new("automation-draft.name")
}
fn input<'a>(label: &'static str, value: &'a str, field: Field) -> Element<'a, Action> {
    let input = crate::ui_controls::field::text(label, value)
        .on_input(move |value| Action::Field(field, value));
    let input = if matches!(field, Field::Name) {
        input.id(draft_editor_focus_id())
    } else {
        input
    };
    widget::column::with_children(vec![crate::design::caption(label).into(), input.into()])
        .spacing(space::XS)
        .into()
}
/// Which project a list row's automation belongs to. One answering prompts
/// in every project belongs to none: its agent runs in whichever is open.
fn scope_label(row: &Summary) -> std::borrow::Cow<'_, str> {
    match row.event {
        Some(When::PermissionPrompt {
            scope: PromptScope::Everywhere,
        }) => "Every project".into(),
        _ => crate::ui_controls::display_path(&row.directory),
    }
}

/// When `milliseconds` falls on the reader's calendar, as `Today at 08:30`.
fn moment(calendar: &Calendar, milliseconds: u64) -> String {
    crate::ui_controls::timestamp_ms(milliseconds)
        .map_or_else(|| "Unavailable time".into(), |at| calendar.moment(at))
}

/// When a past `milliseconds` was, as `5 min ago` or `Yesterday at 08:30`.
fn ago(calendar: &Calendar, milliseconds: u64) -> String {
    crate::ui_controls::recorded_ms(milliseconds)
        .map_or_else(|| "Unavailable time".into(), |at| calendar.recent(at).text)
}

/// When a schedule next runs, in the reader's time and, when the schedule's
/// zone keeps another clock then, in its own. A zone this computer doesn't
/// know leaves only the reader's time, which the daemon computed.
fn next_moment(
    calendar: &Calendar,
    next: &crate::automations::Occurrence,
    zone: Option<&jiff::tz::TimeZone>,
) -> String {
    match (crate::ui_controls::timestamp_ms(next.due_ms), zone) {
        (Some(at), Some(zone)) => calendar.moment_beside(at, zone),
        (Some(at), None) => calendar.moment(at),
        (None, _) => "Unavailable time".into(),
    }
}

/// The moments from `first` to `last` on the reader's calendar.
fn span(calendar: &Calendar, first: u64, last: u64) -> String {
    match (
        crate::ui_controls::timestamp_ms(first),
        crate::ui_controls::timestamp_ms(last),
    ) {
        (Some(first), Some(last)) => calendar.span(first, last),
        _ => "Unavailable time".into(),
    }
}

/// A schedule in words, as `Weekdays at 08:30`, naming its zone when that
/// zone's clock differs from the reader's, or when the zone is unknown here:
/// `Weekdays at 08:30 America/New_York`. `zone` is the schedule's, already
/// looked up.
pub fn schedule_description(
    schedule: &crate::automations::Schedule,
    zone: Option<&jiff::tz::TimeZone>,
    calendar: &Calendar,
) -> String {
    let phrase = schedule_phrase(&schedule.pattern);
    if zone.is_some_and(|zone| !calendar.differs_now(zone)) {
        phrase
    } else {
        format!("{phrase} {}", schedule.timezone)
    }
}

/// What starts an automation's runs, as a person reads it: its schedule in
/// its own timezone, or the event.
pub fn when_description(when: &When, calendar: &Calendar) -> String {
    match when {
        When::Schedule(schedule) => schedule_description(
            schedule,
            jiff::tz::db().get(&schedule.timezone).ok().as_ref(),
            calendar,
        ),
        When::PermissionPrompt { .. } => when.event_summary().unwrap_or_default().to_owned(),
    }
}

fn firing_state_label(firing: &Firing, calendar: &Calendar) -> String {
    let state = firing.state_label();
    match &firing.skipped_occurrences {
        Some(skipped) if skipped.count == 1 => format!(
            "{state} · 1 occurrence · {}",
            moment(calendar, skipped.last_occurrence_ms),
        ),
        Some(skipped) => format!(
            "{state} · {} occurrences · {}",
            skipped.count,
            span(
                calendar,
                skipped.first_occurrence_ms,
                skipped.last_occurrence_ms
            ),
        ),
        None => state.to_owned(),
    }
}

fn provider(index: usize) -> Provider {
    AUTOMATION_PROVIDERS
        .get(index)
        .copied()
        .unwrap_or(Provider::Claude)
}
/// Where `provider` sits among the automation providers. A definition naming
/// another provider fails validation, so it never reaches the editor.
fn provider_index(provider: Provider) -> Option<usize> {
    AUTOMATION_PROVIDERS
        .iter()
        .position(|candidate| *candidate == provider)
}
/// Every timezone the schedule can name, read once from the system database.
fn timezone_names() -> &'static [String] {
    static NAMES: std::sync::OnceLock<Vec<String>> = std::sync::OnceLock::new();
    NAMES.get_or_init(|| {
        let mut names = crate::automations::schedule::timezones();
        names.sort_unstable();
        names
    })
}

/// At most `limit` timezones for `query`, which matches any part of a name
/// with spaces for underscores: a city (`vancouver`, `new york`) before a
/// region or a fragment elsewhere in the name.
fn timezone_matches(query: &str, limit: usize) -> Vec<&'static str> {
    let query = query.trim().to_lowercase().replace(' ', "_");
    if query.is_empty() {
        return Vec::new();
    }
    let mut matches = timezone_names()
        .iter()
        .filter_map(|name| {
            let lower = name.to_lowercase();
            let city = lower.rsplit('/').next().unwrap_or(&lower);
            let rank = if city.starts_with(&query) {
                0
            } else if lower.starts_with(&query) {
                1
            } else if lower.contains(&query) {
                2
            } else {
                return None;
            };
            Some((rank, name.as_str()))
        })
        .collect::<Vec<_>>();
    matches.sort_unstable();
    matches
        .into_iter()
        .take(limit)
        .map(|(_, name)| name)
        .collect()
}

fn optional(value: &str) -> Option<String> {
    let value = value.trim();
    (!value.is_empty()).then(|| value.to_owned())
}

#[cfg(any(test, feature = "test-support"))]
impl State {
    /// Shows an automation, as selecting one in the list does once it has
    /// loaded.
    pub fn show_automation_for_test(&mut self) {
        self.pending = None;
        self.selected = Some(test_support::automation());
    }

    /// Whether the request in flight reads one automation, as selecting it
    /// does, rather than the list.
    pub fn showing_for_test(&self) -> bool {
        matches!(self.pending, Some((_, Pending::Show)))
    }
}
/// Fixtures the application's tests share with this module's.
#[cfg(any(test, feature = "test-support"))]
#[doc(hidden)]
pub mod test_support {
    use super::*;

    /// Answers the read of why the open paused automation is paused, which
    /// follows its own reads, with receipts that don't say.
    pub fn settle_pause_cause(state: &mut State) {
        if let Some((sequence, Pending::PauseCause { .. })) = state.pending {
            state.update(Action::Received {
                sequence,
                result: std::sync::Arc::new(Ok(Response::Audit(
                    crate::automations::LifecyclePage {
                        events: vec![],
                        next: None,
                        earlier_events_unavailable: false,
                    },
                ))),
            });
        }
    }

    pub fn automation() -> Automation {
        Automation {
            id: Uuid::new_v4(),
            revision: 4,
            execution_revision: 3,
            definition: Definition {
                name: "Daily review".into(),
                prompt: "Review changes".into(),
                agent: Spec {
                    provider: Provider::Claude,
                    account: Some(crate::account::Account::system(Provider::Claude).id()),
                    target: Target {
                        repository: "/fixture".into(),
                        directory: "/fixture".into(),
                        placement: None,
                    },
                    surface: Surface::Chat,
                    model: None,
                    permission_mode: None,
                    reasoning_effort: None,
                },
                when: When::Schedule(Schedule {
                    pattern: SchedulePattern::Daily { hour: 9, minute: 0 },
                    timezone: "UTC".into(),
                }),
                builtin: None,
                visibility: Some(Visibility::Headless),
                session_mode: SessionMode::Fresh,
                reuse_minutes: None,
                precheck: None,
            },
            target_identity: crate::automations::DirectoryIdentity {
                device: 1,
                inode: 2,
            },
            enabled: false,
            created_ms: 1,
            updated_ms: 2,
            next: None,
            active_firing: None,
            reuse_agent: None,
            channel: None,
            blocked: None,
            requested_by: None,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::test_support::*;
    use super::*;
    use crate::chat::Model;

    #[test]
    fn a_row_answering_in_every_project_names_no_single_project() {
        let label = |when| {
            let mut answering = automation();
            answering.definition.when = when;
            scope_label(&answering.summary(None)).into_owned()
        };
        assert_eq!(
            label(When::PermissionPrompt {
                scope: PromptScope::Everywhere,
            }),
            "Every project"
        );
        let own = label(When::PermissionPrompt {
            scope: PromptScope::Project,
        });
        assert_eq!(own, label(automation().definition.when));
        assert_ne!(own, "Every project");
    }

    #[test]
    fn automation_draft_dirty_baseline_tracks_values_and_restored_edits() {
        for existing in [None, Some(automation())] {
            let mut draft = Draft::new(&[], &[], existing.as_ref());
            assert!(!draft.dirty());
            draft.advanced = !draft.advanced;
            draft.launch.custom = !draft.launch.custom;
            draft
                .prompt
                .perform(text_editor::Action::Move(text_editor::Motion::DocumentEnd));
            assert!(
                !draft.dirty(),
                "disclosure, chooser and caret do not change saved values"
            );
            let original = draft.name.clone();
            draft.name.push_str(" revised");
            assert!(draft.dirty());
            draft.name = original;
            assert!(!draft.dirty(), "editing back to the baseline is clean");
            draft.timeout = "invalid timeout".into();
            assert!(draft.dirty(), "invalid input is still unsaved work");
        }
    }
    #[test]
    fn automation_draft_navigation_requires_generation_fenced_discard() {
        let mut state = State::default();
        state.update(Action::New);
        state.update(Action::Field(Field::Name, "Keep this draft".into()));
        let selected = Uuid::new_v4();
        assert!(state.update(Action::Select(selected)).is_none());
        assert!(state.draft_dialog_open());
        let old = state.discard_generation;
        state.update(Action::Field(Field::Name, "ignored under modal".into()));
        assert_eq!(state.draft.as_ref().unwrap().name, "Keep this draft");
        state.update(Action::KeepDraft(old));
        assert!(!state.draft_dialog_open());
        assert!(state.draft_dirty());
        state.update(Action::CancelEdit);
        let current = state.discard_generation;
        state.update(Action::DiscardDraft(old));
        assert!(state.draft_dialog_open());
        assert!(state.has_draft());
        state.update(Action::DiscardDraft(current));
        assert!(!state.has_draft());
        state.update(Action::New);
        assert!(
            state.update(Action::Select(selected)).is_some(),
            "untouched New may be replaced"
        );
        assert!(!state.has_draft());
    }
    /// A pass whose first read fails waits before trying again, though the
    /// read after it succeeds; a pass that reads everything clears the wait.
    #[test]
    fn a_pass_with_a_failed_read_backs_off_though_a_later_read_succeeds() {
        let mut state = State {
            selected: Some(automation()),
            ..State::default()
        };
        for (failures, show) in [
            (1, Err("The daemon is busy".to_owned())),
            (2, Err("The daemon is busy".to_owned())),
        ] {
            state.changed();
            let Some(Effect::Request { sequence, .. }) = state.update(Action::Tick) else {
                panic!("the open automation is read");
            };
            let Some(Effect::Request {
                sequence: list,
                request: Request::List { .. },
            }) = state.update(Action::Received {
                sequence,
                result: std::sync::Arc::new(show),
            })
            else {
                panic!("the list beside it is read after it");
            };
            assert_eq!(
                state.read_failures(),
                failures - 1,
                "the pass is unfinished"
            );
            state.update(Action::Received {
                sequence: list,
                result: std::sync::Arc::new(Ok(Response::Listed(vec![
                    state.selected.as_ref().unwrap().summary(None),
                ]))),
            });
            assert_eq!(state.read_failures(), failures);
            assert!(state.read_owed(), "what failed is read again");
        }
        let mut sequence = match state.update(Action::Tick) {
            Some(Effect::Request { sequence, .. }) => sequence,
            _ => panic!("the open automation is read again"),
        };
        let automation = state.selected.clone().unwrap();
        let mut result = Ok(Response::Automation(Box::new(automation.clone())));
        while let Some(Effect::Request {
            sequence: next,
            request,
        }) = state.update(Action::Received {
            sequence,
            result: std::sync::Arc::new(result),
        }) {
            sequence = next;
            result = Ok(match request {
                Request::List { .. } => Response::Listed(vec![automation.summary(None)]),
                Request::History { .. } => Response::History(crate::automations::HistoryPage {
                    firings: Vec::new(),
                    next: None,
                }),
                Request::Audit { .. } => Response::Audit(crate::automations::LifecyclePage {
                    events: Vec::new(),
                    next: None,
                    earlier_events_unavailable: false,
                }),
                request => panic!("unexpected read {request:?}"),
            });
        }
        assert_eq!(state.read_failures(), 0);
        assert!(!state.read_owed());
    }

    #[test]
    fn a_change_is_read_once_nothing_holds_it_back() {
        let mut state = State::default();
        assert!(!state.read_owed());
        state.changed();
        assert!(state.read_owed());
        let Some(Effect::Request { sequence, .. }) = state.update(Action::Tick) else {
            panic!("the change is read");
        };
        assert!(!state.read_owed(), "a read is in flight");
        // The person's own read sets the background one aside, which is
        // owed again once theirs is done.
        let Some(Effect::Request {
            sequence: theirs, ..
        }) = state.update(Action::Browse)
        else {
            panic!("browsing reads the list");
        };
        assert_ne!(sequence, theirs);
        assert!(!state.read_owed());
        state.update(Action::Received {
            sequence: theirs,
            result: std::sync::Arc::new(Ok(Response::Listed(Vec::new()))),
        });
        assert!(state.read_owed());
        assert_eq!(state.read_failures(), 0);
        // An open editor holds the read back until it closes.
        state.update(Action::New);
        assert!(state.has_draft() && !state.read_owed());
        state.update(Action::CancelEdit);
        assert!(state.read_owed());
    }

    #[test]
    fn an_automation_opened_before_the_list_reads_the_list_after_it() {
        let mut state = State::default();
        let opened = automation();
        let id = opened.id;
        state.read_list_later();
        assert!(matches!(
            state.update(Action::Select(id)),
            Some(Effect::Request { request: Request::Show { id: shown }, .. }) if shown == id
        ));
        assert!(!state.read_owed(), "the automation's own read goes first");
        state.pending = None;
        state.selected = Some(opened.clone());
        assert!(state.read_owed(), "then the list's");
        assert!(matches!(
            state.update(Action::Tick),
            Some(Effect::Request {
                request: Request::List { after: None, .. },
                ..
            })
        ));
        let Some((sequence, Pending::RefreshList)) = state.pending else {
            panic!("the list is read in the background")
        };
        state.update(Action::Received {
            sequence,
            result: std::sync::Arc::new(Ok(Response::Listed(vec![opened.summary(None)]))),
        });
        assert_eq!(state.selected.as_ref().map(|shown| shown.id), Some(id));
        assert!(!state.read_owed(), "everything shown was read");
        assert!(matches!(
            state.update(Action::Tick),
            Some(Effect::Request {
                request: Request::Show { .. },
                ..
            })
        ));

        // Opened from elsewhere again, beside a list already read, nothing
        // more is read than the automation itself.
        state.pending = None;
        state.read_list_later();
        assert!(!state.read_owed());
    }
    #[test]
    fn automation_draft_edit_and_new_replacement_preserve_work_until_confirmed() {
        let mut state = State {
            selected: Some(automation()),
            ..Default::default()
        };
        state.update(Action::Edit);
        assert!(!state.draft_dirty());
        state.update(Action::Field(Field::Name, "Edited definition".into()));
        for next in [Action::New, Action::Edit] {
            state.update(next);
            assert_eq!(state.draft.as_ref().unwrap().name, "Edited definition");
            assert!(state.draft_dialog().is_some());
            state.update(state.keep_draft_action().unwrap());
        }
        state.update(Action::New);
        let generation = state.discard_generation;
        state.update(Action::DiscardDraft(generation));
        assert_eq!(state.draft.as_ref().unwrap().name, "");
        assert!(!state.draft_dirty());
    }
    #[test]
    fn automation_draft_close_cannot_discard_an_inflight_save() {
        let mut state = State::default();
        state.update(Action::New);
        state.update(Action::Field(Field::Name, "Unsaved".into()));
        state.pending = Some((7, Pending::Save));
        assert!(state.draft_close_blocker().unwrap().contains("save"));
        assert!(!state.can_discard_draft());
        assert!(!state.discard_draft_before_close());
        state.update(Action::Received {
            sequence: 7,
            result: std::sync::Arc::new(Err("Save failed".into())),
        });
        assert!(state.draft_dirty());
        assert!(state.can_discard_draft());
        assert!(state.discard_draft_before_close());
        assert!(state.draft_close_blocker().is_none());
    }

    #[test]
    fn run_activation_supersedes_startup_reads_and_ignores_their_late_replies() {
        let mut state = State::default();
        let Some(Effect::Request { sequence: old, .. }) = state.update(Action::Refresh) else {
            panic!("startup list request expected");
        };
        assert!(state.can_open_run());
        let run = crate::model::RunId::new();
        let Some(Effect::Request { sequence, request }) = state.update(Action::InspectRun(run))
        else {
            panic!("exact notification run request expected");
        };
        assert!(matches!(request, Request::ShowRun { run: requested } if requested == run));
        assert_ne!(sequence, old);
        state.update(Action::Received {
            sequence: old,
            result: std::sync::Arc::new(Ok(Response::Listed(Vec::new()))),
        });
        assert!(matches!(state.pending, Some((current, Pending::ViewRun)) if current == sequence));
    }

    #[test]
    fn run_activation_does_not_discard_edits_consent_or_mutations() {
        let run = crate::model::RunId::new();
        for pending in [Pending::Save, Pending::Mutate, Pending::OpenRun] {
            let mut state = State {
                pending: Some((1, pending)),
                ..State::default()
            };
            assert!(!state.can_open_run());
            assert!(state.update(Action::InspectRun(run)).is_none());
            assert!(state.pending.is_some());
        }
        let mut state = State {
            selected: Some(automation()),
            ..State::default()
        };
        state.update(Action::Enable);
        assert!(!state.can_open_run());
        assert!(state.update(Action::InspectRun(run)).is_none());
        assert!(state.confirmation.is_some());
        state.update(Action::Edit);
        assert!(!state.can_open_run());
        assert!(state.update(Action::InspectRun(run)).is_none());
        assert!(state.draft.is_some());
    }

    #[test]
    fn refreshing_choices_preserves_the_open_drafts_launch_selection() {
        for surface in [Surface::Chat, Surface::Terminal] {
            let mut existing = automation();
            existing.definition.agent.surface = surface;
            let account = AccountChoice {
                label: "Original account".into(),
                id: existing.definition.agent.account.clone().unwrap(),
                provider: Provider::Claude,
            };
            let target = TargetChoice {
                label: "Original target".into(),
                target: existing.definition.agent.target.clone(),
                defaults: BTreeMap::new(),
            };
            let mut state = State {
                selected: Some(existing.clone()),
                ..State::default()
            };
            state.set_choices(vec![target], vec![account], Models::new());
            state.update(Action::Edit);
            // A refresh may remove or reorder the live catalog while the editor
            // is open; its numeric selections must retain their original meaning.
            state.set_choices(Vec::new(), Vec::new(), Models::new());
            let draft = state.draft.as_ref().unwrap();
            assert_eq!(
                draft.definition(&Models::new()).unwrap(),
                existing.definition
            );
            assert_eq!(draft.accounts[0].label, "Original account");
            assert_eq!(draft.targets[0].label, "Original target");
            assert!(state.accounts.is_empty());
            assert!(state.targets.is_empty());
            // Renaming changes only the name; the surface is not an edit.
            state.update(Action::Field(Field::Name, "Renamed review".into()));
            let renamed = state
                .draft
                .as_ref()
                .unwrap()
                .definition(&Models::new())
                .unwrap();
            assert_eq!(renamed.name, "Renamed review");
            assert_eq!(renamed.agent, existing.definition.agent);
        }
    }

    #[test]
    fn editing_invalidates_a_queued_automation_confirmation() {
        let mut state = State {
            selected: Some(automation()),
            ..State::default()
        };
        state.update(Action::Enable);
        let old = state.confirmation.as_ref().unwrap().generation;
        state.update(Action::Edit);
        state.update(Action::Field(Field::Name, "New launch".into()));
        assert!(state.update(Action::Confirm(old)).is_none());
        assert!(state.pending.is_none());
        assert_eq!(state.draft.as_ref().unwrap().name, "New launch");
    }

    fn history_firing(created_ms: u64, state: crate::automations::FiringState) -> Firing {
        Firing {
            id: Uuid::new_v4(),
            automation: Uuid::new_v4(),
            name: "Example".into(),
            revision: 1,
            trigger: crate::automations::Trigger::Manual {
                request: Uuid::new_v4(),
            },
            state,
            release_pending: false,
            cancel_requested: false,
            created_ms,
            started_ms: None,
            finished_ms: None,
            agent: None,
            run: None,
            skip: None,
            diagnostic: None,
            skipped_occurrences: None,
        }
    }

    /// A run waiting for an agent slot reads as waiting, not queued to
    /// start, in its history row and its title, and its request says what
    /// holds it.
    #[test]
    fn a_run_waiting_for_an_agent_slot_reads_as_waiting() {
        use crate::automations::FiringState;
        let diagnostic = "Waiting for an agent slot: 3 of the 3 agent runs allowed at once are active or unconfirmed.";
        let mut waiting = history_firing(100, FiringState::Accepted);
        waiting.diagnostic = Some(diagnostic.into());
        assert_eq!(
            firing_state_label(&waiting, &Calendar::now()),
            "Waiting for an agent slot"
        );
        let mut queued = waiting.clone();
        queued.run = Some(crate::model::RunId::new());
        assert_eq!(firing_state_label(&queued, &Calendar::now()), "Queued");

        let automation = test_support::automation();
        waiting.automation = automation.id;
        let mut state = State {
            rows: vec![automation.summary(None)],
            selected: Some(automation),
            ..Default::default()
        };
        state.update(Action::RunNow);
        let generation = state.confirmation.as_ref().unwrap().generation;
        let Some(Effect::Request { sequence, .. }) = state.update(Action::Confirm(generation))
        else {
            panic!("run request expected")
        };
        state.update(Action::Received {
            sequence,
            result: std::sync::Arc::new(Ok(Response::Firing(waiting.clone()))),
        });
        assert_eq!(
            state.notice.as_deref(),
            Some(format!("Run requested. {diagnostic}").as_str())
        );
        // The list row beside it says the same, not "Queued".
        state.rows[0].active_firing = Some(waiting.id);
        assert_eq!(
            state.last_label(&state.rows[0]),
            "Waiting for an agent slot"
        );
        // Once the list says the run moved on, a later accepted run reads as
        // queued until it is read again.
        let mut finished = state.rows[0].clone();
        finished.last_state = Some(FiringState::Succeeded);
        finished.active_firing = None;
        state.forget_slot_wait(&finished);
        state.rows[0] = finished;
        state.rows[0].last_state = Some(FiringState::Accepted);
        state.rows[0].active_firing = Some(Uuid::new_v4());
        assert_eq!(state.last_label(&state.rows[0]), "Queued");
    }

    #[test]
    fn coalesced_skips_keep_one_history_identity_and_show_the_range_in_detail() {
        use crate::automations::{
            FiringState, HistoryPage, Occurrence, SkipReason, SkippedOccurrences,
        };

        for (count, last) in [(None, 60_000), (Some(1), 60_000), (Some(3), 180_000)] {
            let owner = automation();
            let mut firing = history_firing(60_000, FiringState::Skipped);
            firing.automation = owner.id;
            firing.name = owner.definition.name.clone();
            // Created a minute after it was due, so the row's time is the
            // due time rather than the creation time.
            firing.trigger = crate::automations::Trigger::Scheduled {
                occurrence: Occurrence {
                    due_ms: 120_000,
                    local: "fixture-first".into(),
                },
            };
            firing.created_ms = 180_000;
            firing.skip = Some(SkipReason::Capacity);
            firing.diagnostic = Some("At capacity; try later".into());
            firing.skipped_occurrences = count.map(|count| SkippedOccurrences {
                count,
                first_occurrence_ms: 60_000,
                last_occurrence_ms: last,
            });
            let cursor = HistoryCursor {
                created_ms: firing.created_ms,
                id: firing.id,
            };
            let mut state = State {
                calendar: Some(Calendar::new(
                    "1970-01-02T00:00:00Z".parse().unwrap(),
                    jiff::tz::TimeZone::UTC,
                )),
                ..State::default()
            };
            let Some(Effect::Request {
                sequence,
                request: Request::History { id: None, .. },
            }) = state.update(Action::AllHistory)
            else {
                panic!("read the real history page");
            };
            state.update(Action::Received {
                sequence,
                result: std::sync::Arc::new(Ok(Response::History(HistoryPage {
                    firings: vec![firing.clone()],
                    next: Some(cursor.clone()),
                }))),
            });
            assert_eq!(state.history.len(), 1);
            assert_eq!(state.history[0].id, firing.id);
            assert_eq!(state.history_next, Some(cursor.clone()));
            let expected_state = match count {
                Some(1) => "Skipped · 1 occurrence · Yesterday at 00:01",
                Some(_) => "Skipped · 3 occurrences · Yesterday, 00:01 – 00:03",
                None => "Skipped",
            };
            let row = match count {
                Some(_) => format!("Daily review · Scheduled · {expected_state}"),
                None => format!("Daily review · Yesterday at 00:02 · Scheduled · {expected_state}"),
            };
            for width in [300.0, 900.0] {
                let history = Outline::of(&state, width, 700.0);
                history.text(&row);
                history.text(&format!(
                    "Keeps up to {} finished entries per automation, and a removed automation's finished entries for {} days. Runs still in progress or needing your attention stay.",
                    crate::automations::HISTORY_RETAINED_ROWS,
                    crate::automations::REMOVED_HISTORY_RETENTION_DAYS,
                ));
                assert!(buttons(&state, width).contains(&(row.clone(), true)));
                assert!(buttons(&state, width).contains(&("Older runs".to_owned(), true)));
            }
            let Some(Effect::Request {
                sequence,
                request: Request::ShowFiring { id },
            }) = state.update(Action::Run(firing.id))
            else {
                panic!("the existing history identity opens its exact detail");
            };
            assert_eq!(id, firing.id);
            state.update(Action::Received {
                sequence,
                result: std::sync::Arc::new(Ok(Response::Detail(Box::new(RunDetail {
                    chat_detached: false,
                    definition: owner.definition,
                    firing,
                    agent: None,
                    run: None,
                })))),
            });
            let detail = Outline::of(&state, 900.0, 700.0);
            detail.text(&format!("Daily review · {expected_state}"));
            detail.text("At capacity; try later");
            assert_eq!(state.history_next, Some(cursor));
            assert!(state.pending.is_none());
        }
        let empty = State {
            all_history: true,
            history_status: HistoryStatus::Loaded,
            ..Default::default()
        };
        let history = Outline::of(&empty, 900.0, 700.0);
        history.text("No run history available");
        assert!(!history.texts.iter().any(|(text, _)| text == "No runs yet"));
        let selected = State {
            selected: Some(automation()),
            history_status: HistoryStatus::Loaded,
            ..Default::default()
        };
        Outline::of(&selected, 900.0, 700.0).text("No runs yet");
    }

    #[test]
    fn latest_outcome_follows_history_without_older_details_overwriting_it() {
        use crate::automations::{FiringState, HistoryPage};
        let selected = automation();
        let mut state = State {
            rows: vec![selected.summary(None)],
            selected: Some(selected.clone()),
            ..Default::default()
        };
        let mut latest = history_firing(100, FiringState::Accepted);
        latest.automation = selected.id;
        for outcome in [
            FiringState::Accepted,
            FiringState::Running,
            FiringState::Succeeded,
        ] {
            latest.state = outcome;
            let Some(Effect::Request { sequence, .. }) = state.update(Action::History) else {
                panic!("history request expected");
            };
            state.update(Action::Received {
                sequence,
                result: std::sync::Arc::new(Ok(Response::History(HistoryPage {
                    firings: vec![latest.clone()],
                    next: None,
                }))),
            });
            assert_eq!(state.rows[0].last_state, Some(outcome));
        }
        let mut older = history_firing(1, FiringState::Failed);
        older.automation = selected.id;
        state.refresh_last_outcome(&older, false);
        assert_eq!(state.rows[0].last_state, Some(FiringState::Succeeded));
        // Even an authoritative newest page can include older firings too.
        state.refresh_last_outcome(&older, true);
        assert_eq!(state.rows[0].last_state, Some(FiringState::Succeeded));
        let Some(Effect::Request { sequence, .. }) = state.update(Action::History) else {
            panic!("history request expected");
        };
        state.update(Action::Received {
            sequence,
            result: std::sync::Arc::new(Err("offline".into())),
        });
        assert_eq!(state.rows[0].last_state, Some(FiringState::Succeeded));
    }

    fn history_page(firings: Vec<Firing>, more: bool) -> crate::automations::HistoryPage {
        let next = more
            .then(|| history_cursor(history_key(firings.last().expect("nonempty cursor page"))));
        crate::automations::HistoryPage { firings, next }
    }

    #[test]
    fn newer_runs_join_the_loaded_history_and_update_last_outcome() {
        use crate::automations::{FiringState, HistoryPage};
        let selected = automation();
        let mut loaded = history_firing(1, FiringState::Succeeded);
        loaded.automation = selected.id;
        let mut newer = history_firing(100, FiringState::Running);
        newer.automation = selected.id;
        let mut state = State {
            all_history: true,
            rows: vec![selected.summary(Some(loaded.state))],
            history: vec![loaded.clone()],
            history_status: HistoryStatus::Loaded,
            pending: Some((1, Pending::RefreshHistory { scope: None })),
            ..Default::default()
        };
        state.update(Action::Received {
            sequence: 1,
            result: std::sync::Arc::new(Ok(Response::History(HistoryPage {
                firings: vec![newer.clone(), loaded.clone()],
                next: None,
            }))),
        });
        // The newer run joins the history at the top; the loaded run stays.
        assert_eq!(
            state
                .history
                .iter()
                .map(|firing| firing.id)
                .collect::<Vec<_>>(),
            [newer.id, loaded.id]
        );
        assert_eq!(state.rows[0].last_state, Some(FiringState::Running));
        newer.state = FiringState::Failed;
        state.pending = Some((2, Pending::RefreshHistory { scope: None }));
        state.update(Action::Received {
            sequence: 2,
            result: std::sync::Arc::new(Ok(Response::History(HistoryPage {
                firings: vec![newer.clone()],
                next: None,
            }))),
        });
        assert_eq!(state.rows[0].last_state, Some(FiringState::Failed));
        assert_eq!(
            state
                .history
                .iter()
                .map(|firing| firing.id)
                .collect::<Vec<_>>(),
            [newer.id],
            "a complete page that no longer lists a settled run drops it"
        );
    }

    #[test]
    fn authoritative_list_outcomes_retire_earlier_detail_fences() {
        use crate::automations::FiringState;
        let automation = automation();
        let mut old = history_firing(100, FiringState::Succeeded);
        old.automation = automation.id;
        let mut state = State {
            rows: vec![automation.summary(Some(old.state))],
            last_firings: BTreeMap::from([(automation.id, (old.created_ms, old.id))]),
            pending: Some((1, Pending::List { append: false })),
            ..Default::default()
        };
        // Another firing finishes after our cached history. The list reports
        // its state but has no firing identity that could authorize old detail.
        state.update(Action::Received {
            sequence: 1,
            result: std::sync::Arc::new(Ok(Response::Listed(vec![
                automation.summary(Some(FiringState::Failed)),
            ]))),
        });
        let Some(Effect::Request { sequence, .. }) = state.update(Action::Run(old.id)) else {
            panic!("old run detail expected");
        };
        state.update(Action::Received {
            sequence,
            result: std::sync::Arc::new(Ok(Response::Detail(Box::new(RunDetail {
                chat_detached: false,
                definition: automation.definition,
                firing: old,
                agent: None,
                run: None,
            })))),
        });
        assert_eq!(state.rows[0].last_state, Some(FiringState::Failed));
    }

    #[test]
    fn periodic_list_reads_allow_search_and_new_drafts_without_accepting_late_replies() {
        let automation = automation();
        let row = automation.summary(None);
        let mut state = State {
            rows: vec![row.clone()],
            ..Default::default()
        };
        let Some(Effect::Request { sequence: poll, .. }) = state.update(Action::Tick) else {
            panic!("list poll expected");
        };
        assert!(state.pending.unwrap().1.background_read());
        assert!(state.update(Action::Tick).is_none());
        state.update(Action::Search("daily".into()));
        assert_eq!(state.search, "daily");
        state.update(Action::Received {
            sequence: poll,
            result: std::sync::Arc::new(Ok(Response::Listed(Vec::new()))),
        });
        assert_eq!(state.rows.len(), 1, "superseded list is ignored");
        let Some(Effect::Request { sequence: poll, .. }) = state.update(Action::Tick) else {
            panic!("next list poll expected");
        };
        state.update(Action::New);
        assert!(state.draft.is_some());
        state.update(Action::Received {
            sequence: poll,
            result: std::sync::Arc::new(Ok(Response::Listed(vec![row]))),
        });
        assert!(state.pending.is_none());
        assert!(state.draft.is_some());
        // An explicit initial load still retains its foreground guard.
        state.draft = None;
        state.update(Action::Refresh);
        state.update(Action::New);
        assert!(state.draft.is_none());
    }

    #[test]
    fn periodic_run_reads_allow_navigation_and_ignore_superseded_replies() {
        let detail = RunDetail {
            chat_detached: false,
            definition: automation().definition,
            firing: history_firing(100, crate::automations::FiringState::Running),
            agent: None,
            run: None,
        };
        let mut state = State {
            run: Some(detail.clone()),
            ..Default::default()
        };
        let Some(Effect::Request { sequence: poll, .. }) = state.update(Action::Tick) else {
            panic!("run poll expected");
        };
        assert!(state.pending.unwrap().1.background_read());
        assert!(state.update(Action::Tick).is_none());
        let Some(Effect::Request {
            sequence: browse,
            request,
        }) = state.update(Action::Browse)
        else {
            panic!("navigation supersedes the run poll");
        };
        assert!(matches!(request, Request::List { .. }));
        state.update(Action::Received {
            sequence: poll,
            result: std::sync::Arc::new(Ok(Response::Detail(Box::new(detail)))),
        });
        assert!(state.run.is_none());
        assert_eq!(state.pending.unwrap().0, browse);
    }

    /// Where the pane's text, its one text field and its scrolling regions
    /// land, in the order the view builds them.
    #[derive(Default)]
    struct Outline {
        texts: Vec<(String, cosmic::iced::Rectangle)>,
        field: Option<cosmic::iced::Rectangle>,
        /// Each scrolling region's viewport and the content it scrolls.
        scrollables: Vec<(cosmic::iced::Rectangle, cosmic::iced::Rectangle)>,
    }

    impl cosmic::iced::advanced::widget::Operation for Outline {
        fn traverse(
            &mut self,
            visit: &mut dyn FnMut(&mut dyn cosmic::iced::advanced::widget::Operation),
        ) {
            visit(self);
        }
        fn text(&mut self, _: Option<&widget::Id>, bounds: cosmic::iced::Rectangle, text: &str) {
            self.texts.push((text.to_owned(), bounds));
        }
        fn text_input(
            &mut self,
            _: Option<&widget::Id>,
            bounds: cosmic::iced::Rectangle,
            _: &mut dyn cosmic::iced::advanced::widget::operation::TextInput,
        ) {
            self.field.get_or_insert(bounds);
        }
        fn scrollable(
            &mut self,
            _: Option<&widget::Id>,
            bounds: cosmic::iced::Rectangle,
            content: cosmic::iced::Rectangle,
            _: cosmic::iced::Vector,
            _: &mut dyn cosmic::iced::advanced::widget::operation::Scrollable,
        ) {
            self.scrollables.push((bounds, content));
        }
    }

    impl Outline {
        fn of(state: &State, width: f32, height: f32) -> Self {
            use cosmic::iced::Size;
            use cosmic::iced::advanced::{Layout, layout, widget::Tree};
            let renderer = crate::ui_controls::accessibility_probe::headless_renderer();
            let mut element = state.view();
            let mut tree = Tree::new(element.as_widget());
            let node = element.as_widget_mut().layout(
                &mut tree,
                &renderer,
                &layout::Limits::new(Size::ZERO, Size::new(width, height)),
            );
            let mut outline = Self::default();
            element
                .as_widget_mut()
                .operate(&mut tree, Layout::new(&node), &renderer, &mut outline);
            outline
        }

        /// The first text that reads `label`.
        fn text(&self, label: &str) -> cosmic::iced::Rectangle {
            self.texts
                .iter()
                .find(|(text, _)| text == label)
                .unwrap_or_else(|| panic!("{label:?} is drawn"))
                .1
        }

        /// The last text that reads `label`: below the header, when both
        /// draw it.
        fn last(&self, label: &str) -> cosmic::iced::Rectangle {
            self.texts
                .iter()
                .rfind(|(text, _)| text == label)
                .unwrap_or_else(|| panic!("{label:?} is drawn"))
                .1
        }
    }

    /// Completes a real Save action/reply rather than seeding a notice string.
    fn saved_notice_state() -> State {
        let (mut state, mut saved) = editing(None, None);
        state.update(Action::Field(Field::Name, "Saved automation A".into()));
        let Some(Effect::Request {
            sequence,
            request:
                Request::Edit {
                    id,
                    revision,
                    definition,
                },
        }) = state.update(Action::Save)
        else {
            panic!("the valid draft sends its explicit Save");
        };
        assert_eq!(id, saved.id);
        assert_eq!(revision, saved.revision);
        assert_eq!(definition.name, "Saved automation A");
        // Navigation cannot replace a draft while that Save is in flight.
        for action in [Action::New, Action::Edit] {
            assert!(state.update(action).is_none());
            assert!(matches!(state.pending, Some((pending, Pending::Save)) if pending == sequence));
            assert_eq!(state.draft.as_ref().unwrap().name, "Saved automation A");
        }
        saved.revision += 1;
        saved.definition = definition;
        let id = saved.id;
        let Some(Effect::Request {
            sequence: history_sequence,
            request: Request::History {
                id: Some(observed), ..
            },
        }) = state.update(Action::Received {
            sequence,
            result: std::sync::Arc::new(Ok(Response::Automation(Box::new(saved)))),
        })
        else {
            panic!("the saved detail requests its own history");
        };
        assert_eq!(observed, id);
        state.update(Action::Received {
            sequence: history_sequence,
            result: std::sync::Arc::new(Ok(Response::History(crate::automations::HistoryPage {
                firings: vec![],
                next: None,
            }))),
        });
        settle_pause_cause(&mut state);
        assert!(state.pending.is_none());
        assert!(!state.has_draft());
        assert!(
            state
                .notice
                .as_deref()
                .is_some_and(|notice| notice.starts_with("Saved."))
        );
        let outline = Outline::of(&state, 900.0, 700.0);
        assert!(outline.texts.iter().any(
            |(text, _)| text == "Saved. Review the launch settings before enabling or running."
        ));
        state
    }

    fn assert_unsaved_form(state: &State) {
        let outline = Outline::of(state, 900.0, 700.0);
        assert!(
            !outline
                .texts
                .iter()
                .any(|(text, _)| text
                    == "Saved. Review the launch settings before enabling or running."),
            "the previous success must not label this draft saved"
        );
        outline.text("Save automation");
    }

    #[test]
    fn saved_confirmation_retires_when_new_opens_an_unsaved_blank_draft() {
        let mut state = saved_notice_state();
        assert!(
            state.update(Action::New).is_none(),
            "opening a form sends no mutation"
        );
        let draft = state.draft.as_ref().unwrap();
        assert!(draft.base.is_none());
        assert_eq!(draft.name, "");
        assert!(draft.prompt.text().is_empty());
        assert!(!state.draft_dirty());
        assert!(state.notice.is_none());
        assert_unsaved_form(&state);
        state.update(Action::Field(Field::Name, "Unsaved automation B".into()));
        assert!(state.draft_dirty());
        assert_unsaved_form(&state);
        state.update(Action::CancelEdit);
        assert!(
            state.draft_dialog_open(),
            "closing still protects the new unsaved work"
        );
        state.update(state.keep_draft_action().unwrap());
        assert_eq!(state.draft.as_ref().unwrap().name, "Unsaved automation B");
        assert_unsaved_form(&state);
    }

    #[test]
    fn saved_confirmation_retires_only_after_edit_enters_a_draft() {
        let mut state = saved_notice_state();
        // An Edit action without a selection cannot enter an editor and must
        // not retire the completed operation's notice.
        let selected = state.selected.take();
        let notice = state.notice.clone();
        assert!(state.update(Action::Edit).is_none());
        assert!(!state.has_draft());
        assert_eq!(state.notice, notice);
        state.selected = selected;
        assert!(state.update(Action::Edit).is_none());
        assert!(state.draft.as_ref().unwrap().base.is_some());
        assert!(!state.draft_dirty());
        assert!(state.notice.is_none());
        assert_unsaved_form(&state);
        state.update(Action::Field(Field::Name, "Unsaved revision of A".into()));
        assert!(state.draft_dirty());
        assert_unsaved_form(&state);
        // Rejected and canceled discard answers cannot replace the edit or
        // revive a save confirmation from the previous revision.
        state.update(Action::New);
        let generation = state.discard_generation;
        assert!(state.draft_dialog_open());
        state.update(Action::DiscardDraft(generation.wrapping_add(1)));
        assert!(state.draft_dialog_open());
        assert_eq!(state.draft.as_ref().unwrap().name, "Unsaved revision of A");
        state.update(Action::KeepDraft(generation));
        assert!(!state.draft_dialog_open());
        assert!(state.draft_dirty());
        assert_eq!(state.draft.as_ref().unwrap().name, "Unsaved revision of A");
        assert_unsaved_form(&state);
    }

    /// A pause the system made that nobody has looked at is marked on its
    /// row, in its name too, and opening that automation is reported once.
    #[test]
    fn an_unseen_pause_is_marked_until_its_automation_is_opened() {
        use cosmic::iced::advanced::{Layout, layout, mouse, widget::Tree};
        let names = |state: &State| {
            let renderer = crate::ui_controls::accessibility_probe::headless_renderer();
            let mut element = state.view();
            let mut tree = Tree::new(element.as_widget());
            let node = element.as_widget_mut().layout(
                &mut tree,
                &renderer,
                &layout::Limits::new(
                    cosmic::iced::Size::ZERO,
                    cosmic::iced::Size::new(900.0, 700.0),
                ),
            );
            let nodes = element.as_widget().a11y_nodes(
                Layout::new(&node),
                &tree,
                mouse::Cursor::Unavailable,
            );
            nodes
                .root()
                .iter()
                .chain(nodes.children())
                .filter_map(|node| node.node().label().map(str::to_owned))
                .collect::<Vec<_>>()
        };
        let paused = automation();
        let mut enabled = automation();
        enabled.enabled = true;
        enabled.definition.name = "Weekly audit".into();
        let mut state = State {
            rows: vec![paused.summary(None), enabled.summary(None)],
            list_status: ListStatus::Loaded,
            ..Default::default()
        };
        let quiet = names(&state);
        assert!(
            quiet.contains(&"Select automation Daily review".to_owned()),
            "{quiet:?}"
        );

        // An enabled automation the system has since resumed isn't marked.
        state.set_unseen_pauses(BTreeSet::from([paused.id, enabled.id]));
        let marked = names(&state);
        assert!(
            marked.contains(&"Select automation Daily review, paused until you act".to_owned()),
            "{marked:?}"
        );
        assert!(
            marked.contains(&"Select automation Weekly audit".to_owned()),
            "{marked:?}"
        );
        assert!(
            Outline::of(&state, 900.0, 700.0)
                .texts
                .iter()
                .any(|(text, _)| text == UNSEEN_PAUSE)
        );

        assert_eq!(state.take_opened(), None);
        assert!(matches!(
            state.update(Action::Select(paused.id)),
            Some(Effect::Request { request: Request::Show { id }, .. }) if id == paused.id
        ));
        assert_eq!(state.take_opened(), Some(paused.id));
        assert_eq!(state.take_opened(), None, "taken once");

        // Held back by unsaved work, it is opened only once the work is
        // discarded, and not at all when it is kept.
        let mut state = State {
            selected: Some(enabled.clone()),
            ..Default::default()
        };
        state.update(Action::Edit);
        state.update(Action::Field(Field::Name, "Unsaved".into()));
        state.update(Action::Select(paused.id));
        assert!(state.draft_dialog().is_some());
        assert_eq!(state.take_opened(), None);
        state.update(state.keep_draft_action().unwrap());
        assert_eq!(state.take_opened(), None);
        state.update(Action::Select(paused.id));
        let generation = state.discard_generation;
        state.update(Action::DiscardDraft(generation));
        assert_eq!(state.take_opened(), Some(paused.id));
    }

    #[test]
    fn automation_list_reads_views_then_search_then_rows_at_every_width() {
        let state = State {
            rows: vec![automation().summary(None)],
            ..Default::default()
        };
        // Either side of the split between stacked and side-by-side lists.
        for width in [480.0, 900.0] {
            let outline = Outline::of(&state, width, 700.0);
            let tab = outline.text("Automations");
            let search = outline.field.expect("the list offers its search field");
            let row = outline.text("Daily review");
            assert!(
                tab.y + tab.height <= search.y,
                "at {width} px the view switcher precedes the search field: {tab:?} {search:?}"
            );
            assert!(
                search.y + search.height <= row.y,
                "at {width} px the search field sits above the rows it filters"
            );
            let views = outline.text("Run history");
            assert!(
                views.y + views.height <= search.y,
                "at {width} px the view switcher belongs to the header, above the list"
            );
            if width < 700.0 {
                // The stacked list takes the height of its rows, not a fixed
                // band that leaves empty space between search and header.
                let (list, rows) = outline.scrollables[0];
                assert!(
                    list.height <= rows.height + 0.5,
                    "the stacked list is no taller than its rows: {list:?} {rows:?}"
                );
            }
        }
        // With nothing to filter, the pane offers no field and says so.
        let empty = Outline::of(
            &State {
                list_status: ListStatus::Loaded,
                ..Default::default()
            },
            480.0,
            700.0,
        );
        assert!(empty.field.is_none());
        assert!(empty.text("Automations").y < empty.text("No automations yet").y);
    }

    /// #7962: in a pane beside a chat, the view tabs keep their room, and
    /// New automation moves beneath them rather than run past the pane's
    /// edge.
    #[test]
    fn every_header_control_stays_whole_inside_a_narrow_pane() {
        let state = State::default();
        let names = crate::ui_controls::accessibility_probe::assert_controls_whole_at(
            |width| state.header(false, width),
            1200.0,
            &[900.0, 360.0, 285.0, 220.0],
        );
        for expected in [
            "Automations and their schedules",
            "Runs of every automation",
            "Saved commands",
            "New automation",
        ] {
            assert!(
                names.iter().any(|name| name.starts_with(expected)),
                "{expected}: {names:?}"
            );
        }
    }

    #[test]
    fn selected_automation_leads_with_its_actions_and_folds_its_instructions() {
        let mut owner = automation();
        owner.definition.prompt = "Read the open pull requests and summarize them.\n".repeat(40);
        let mut firing = history_firing(100, crate::automations::FiringState::Succeeded);
        firing.automation = owner.id;
        firing.name = owner.definition.name.clone();
        let mut state = State {
            // Read in the schedule's own zone, which the line then leaves out.
            calendar: Some(Calendar::new(
                jiff::Timestamp::now(),
                jiff::tz::TimeZone::UTC,
            )),
            rows: vec![owner.summary(None)],
            selected: Some(owner.clone()),
            history: vec![firing],
            list_status: ListStatus::Loaded,
            history_status: HistoryStatus::Loaded,
            ..Default::default()
        };
        let prompt = owner.definition.prompt.as_str();
        for width in [480.0, 900.0] {
            let outline = Outline::of(&state, width, 4000.0);
            assert!(
                !outline.texts.iter().any(|(text, _)| text == prompt),
                "at {width} px the instructions start folded"
            );
            let actions = outline.last("Run now…");
            let summary = outline.last("Every day at 09:00 · /fixture");
            let disclosure = outline.last("Show instructions and launch settings");
            let runs = outline.last("Run history");
            let lifecycle = outline.last("Lifecycle");
            assert!(outline.last("Daily review").y < actions.y);
            assert!(actions.y < summary.y && summary.y < disclosure.y);
            assert!(disclosure.y < runs.y && runs.y < lifecycle.y);
            assert!(
                outline.texts.iter().any(
                    |(text, _)| text.contains(" · Manual · ") && !text.contains("Daily review")
                ),
                "a run under its own automation does not repeat its name"
            );
        }
        assert!(state.update(Action::ToggleLaunchSettings).is_none());
        let outline = Outline::of(&state, 900.0, 4000.0);
        let instructions = outline.text(prompt);
        assert!(outline.last("Hide instructions and launch settings").y < instructions.y);
        assert!(instructions.y < outline.last("Run history").y);
        // Another automation opens folded.
        let mut other = automation();
        other.definition.prompt = "Another prompt".into();
        state.selected = Some(other);
        assert!(
            !Outline::of(&state, 900.0, 4000.0)
                .texts
                .iter()
                .any(|(text, _)| text == "Another prompt")
        );
    }

    #[test]
    fn removal_names_what_goes_without_reviewing_the_launch_again() {
        let mut state = State {
            selected: Some(automation()),
            list_status: ListStatus::Loaded,
            history_status: HistoryStatus::Loaded,
            ..Default::default()
        };
        state.update(Action::Remove);
        let outline = Outline::of(&state, 900.0, 900.0);
        outline.text("Daily review · /fixture");
        assert!(
            !outline
                .texts
                .iter()
                .any(|(text, _)| text.contains("Provider:") || text == "Review changes"),
            "removal does not repeat the launch review"
        );
        state.update(Action::CancelConfirmation);
        state.update(Action::RunNow);
        let outline = Outline::of(&state, 900.0, 900.0);
        assert!(
            outline
                .texts
                .iter()
                .any(|(text, _)| text.contains("Provider:")),
            "running still shows the launch it confirms"
        );
        outline.text("Review changes");
    }

    #[test]
    fn a_short_stacked_pane_keeps_the_selected_automation_scrollable() {
        let owner = automation();
        let mut rows = vec![owner.summary(None)];
        for index in 0..4 {
            let mut other = automation();
            other.definition.name = format!("Other automation {index}");
            rows.push(other.summary(None));
        }
        let state = State {
            rows,
            selected: Some(owner),
            list_status: ListStatus::Loaded,
            history_status: HistoryStatus::Loaded,
            ..Default::default()
        };
        for width in [300.0, 480.0] {
            for height in [160.0, 240.0, 360.0] {
                let outline = Outline::of(&state, width, height);
                assert_eq!(
                    outline.scrollables.len(),
                    2,
                    "list and selection scroll independently"
                );
                let list = outline.scrollables[0].0;
                let details = outline.scrollables[1].0;
                assert!(
                    list.height <= height * STACKED_LIST_SHARE + 0.5,
                    "at {width}x{height} the list must leave room below its header: {list:?}"
                );
                assert!(
                    details.height > 0.0,
                    "at {width}x{height} the selected automation must have a usable viewport: {details:?}"
                );
                assert!(
                    details.y + details.height <= height + 0.5,
                    "the selected viewport stays inside the pane: {details:?}"
                );
            }
        }
    }

    #[test]
    fn automation_switcher_selects_the_view_on_screen_and_a_run_keeps_its_origin() {
        use crate::automations::FiringState;
        fn selected(state: &State, busy: bool) -> Section {
            let tabs = state.view_tabs(busy);
            let chosen = tabs.iter().filter(|tab| tab.selected).collect::<Vec<_>>();
            assert_eq!(chosen.len(), 1, "exactly one view is current");
            assert_eq!(
                chosen[0].on_press.is_some(),
                !busy && state.section_root().is_some(),
                "the current view publishes only a return from what is open beneath it"
            );
            for tab in tabs.iter().filter(|tab| !tab.selected) {
                assert_eq!(tab.on_press.is_some(), !busy, "{} is a way out", tab.label);
            }
            *Section::ALL
                .iter()
                .find(|section| section.label() == chosen[0].label)
                .unwrap()
        }
        let mut state = State::default();
        assert_eq!(selected(&state, false), Section::Automations);
        assert_eq!(selected(&state, true), Section::Automations);
        assert!(matches!(
            state.update(Section::RunHistory.enter()),
            Some(Effect::Request {
                request: Request::History { id: None, .. },
                ..
            })
        ));
        state.pending = None;
        assert_eq!(selected(&state, false), Section::RunHistory);

        // A run opened from history stays inside it; its trail leads back to
        // the loaded page rather than reading it again.
        let firing = history_firing(100, FiringState::Succeeded);
        state.history = vec![firing.clone()];
        state.history_status = HistoryStatus::Loaded;
        let detail = RunDetail {
            chat_detached: false,
            definition: automation().definition,
            firing: firing.clone(),
            agent: None,
            run: None,
        };
        state.run = Some(detail.clone());
        assert_eq!(selected(&state, false), Section::RunHistory);
        let [(root, back), (name, automation_link)] = state.run_trail(&detail);
        assert_eq!((root, name), ("Run history", "Daily review"));
        assert!(
            automation_link.is_none(),
            "the trail stays inside Run history"
        );
        assert!(matches!(back, Some(Action::CloseRun)));
        assert!(
            matches!(state.view_tabs(false)[1].on_press, Some(Action::CloseRun)),
            "the current tab also returns to the page"
        );
        assert!(
            state.update(Action::CloseRun).is_none(),
            "closing a run reads nothing"
        );
        assert!(state.run.is_none());
        assert_eq!(selected(&state, false), Section::RunHistory);
        assert_eq!(state.history.len(), 1, "the history page is kept");

        // From an automation's own history, its name leads back to it and
        // the root leaves for the list.
        let mut owner = automation();
        owner.id = firing.automation;
        state.all_history = false;
        state.selected = Some(owner);
        state.run = Some(detail.clone());
        assert_eq!(selected(&state, false), Section::Automations);
        let [(root, list), (_, back)] = state.run_trail(&detail);
        assert_eq!(root, "Automations");
        assert!(matches!(list, Some(Action::Browse)));
        assert!(matches!(back, Some(Action::CloseRun)));
        state.update(Action::CloseRun);
        assert!(state.run.is_none() && state.selected.is_some());
        assert!(matches!(
            state.update(Section::RunHistory.enter()),
            Some(Effect::Request { .. })
        ));
        assert!(state.selected.is_none() && state.all_history);
    }

    #[test]
    fn the_commands_tab_counts_the_commands_waiting_for_approval() {
        let mut state = State::default();
        let tabs = state.view_tabs(false);
        assert!(tabs.iter().all(|tab| tab.count.is_none()));
        assert!(matches!(tabs[2].on_press, Some(Action::ShowCommands)));
        assert_eq!(tabs[2].description, "Saved commands");

        state.set_command_requests(2);
        let tabs = state.view_tabs(false);
        let counts: Vec<_> = tabs
            .iter()
            .map(|tab| tab.count.as_ref().map(|(count, _)| count.as_ref()))
            .collect();
        assert_eq!(counts, [None, None, Some("2")]);
        assert_eq!(
            tabs[2].description,
            "Saved commands, 2 waiting for approval"
        );
    }

    #[test]
    fn refreshing_with_an_automation_open_reads_the_list_it_and_its_newest_runs() {
        use crate::automations::FiringState;
        let owner = automation();
        let mut state = State {
            rows: vec![owner.summary(None)],
            selected: Some(owner.clone()),
            history: vec![history_firing(100, FiringState::Succeeded)],
            history_status: HistoryStatus::Loaded,
            ..Default::default()
        };
        let Some(Effect::Request {
            sequence,
            request: Request::List { .. },
        }) = state.update(Action::Refresh)
        else {
            panic!("the list is read first");
        };
        let Some(Effect::Request {
            sequence,
            request: Request::Show { id },
        }) = state.update(Action::Received {
            sequence,
            result: std::sync::Arc::new(Ok(Response::Listed(vec![owner.summary(None)]))),
        })
        else {
            panic!("then the open automation");
        };
        assert_eq!(id, owner.id);
        assert!(matches!(
            state.update(Action::Received {
                sequence,
                result: std::sync::Arc::new(Ok(Response::Automation(Box::new(owner)))),
            }),
            Some(Effect::Request {
                request: Request::History { before: None, .. },
                ..
            })
        ));
        assert!(
            matches!(state.pending, Some((_, Pending::History { append: false }))),
            "the newest page replaces the kept one"
        );
    }

    #[test]
    fn a_failed_refresh_keeps_the_loaded_history_for_the_poll_to_refresh() {
        use crate::automations::FiringState;
        let owner = automation();
        let kept = history_firing(100, FiringState::Succeeded);
        let mut state = State {
            rows: vec![owner.summary(None)],
            selected: Some(owner.clone()),
            history: vec![kept.clone()],
            history_status: HistoryStatus::Loaded,
            ..Default::default()
        };
        let Some(Effect::Request { sequence, .. }) = state.update(Action::Refresh) else {
            panic!("the list is read first");
        };
        let Some(Effect::Request { sequence, .. }) = state.update(Action::Received {
            sequence,
            result: std::sync::Arc::new(Ok(Response::Listed(vec![owner.summary(None)]))),
        }) else {
            panic!("then the open automation");
        };
        state.update(Action::Received {
            sequence,
            result: std::sync::Arc::new(Err("offline".into())),
        });
        assert_eq!(state.history_status, HistoryStatus::Loaded);
        let Some(Effect::Request { sequence, .. }) = state.update(Action::Tick) else {
            panic!("the poll resumes");
        };
        assert!(matches!(
            state.pending,
            Some((_, Pending::RefreshAutomation))
        ));
        state.update(Action::Received {
            sequence,
            result: std::sync::Arc::new(Ok(Response::Automation(Box::new(owner)))),
        });
        assert!(
            matches!(state.pending, Some((_, Pending::RefreshHistory { .. }))),
            "the poll refreshes the loaded page in the background"
        );
        assert_eq!(state.history.len(), 1, "the loaded page stays on screen");
    }

    /// The buttons the pane announces, by accessible name, and whether each
    /// can be pressed.
    fn buttons(state: &State, width: f32) -> Vec<(String, bool)> {
        use cosmic::iced::Size;
        use cosmic::iced::advanced::{Layout, layout, mouse, widget::Tree};
        let renderer = crate::ui_controls::accessibility_probe::headless_renderer();
        let mut element = state.view();
        let mut tree = Tree::new(element.as_widget());
        let node = element.as_widget_mut().layout(
            &mut tree,
            &renderer,
            &layout::Limits::new(Size::ZERO, Size::new(width, 700.0)),
        );
        let nodes =
            element
                .as_widget()
                .a11y_nodes(Layout::new(&node), &tree, mouse::Cursor::Unavailable);
        nodes
            .root()
            .iter()
            .chain(nodes.children())
            .filter(|node| node.node().role() == iced_accessibility::accesskit::Role::Button)
            .map(|node| {
                (
                    node.node().label().unwrap_or_default().to_owned(),
                    !node.node().is_disabled(),
                )
            })
            .collect()
    }

    fn run_of(owner: &Automation) -> RunDetail {
        let mut firing = history_firing(100, crate::automations::FiringState::Succeeded);
        firing.automation = owner.id;
        RunDetail {
            chat_detached: false,
            definition: owner.definition.clone(),
            firing,
            agent: None,
            run: None,
        }
    }

    fn diagnostic_run(
        firing_diagnostic: Option<&str>,
        result_diagnostic: Option<&str>,
    ) -> RunDetail {
        let mut detail = run_of(&automation());
        let agent = crate::model::AgentId::new();
        let run = crate::agent_execution::Run {
            id: crate::model::RunId::new(),
            agent,
            state: crate::agent_execution::State::Failed,
            revision: 1,
            accepted_ms: 100,
            started_ms: None,
            finished_ms: Some(200),
            provider_key: None,
            result: crate::agent_execution::ResultSummary {
                diagnostic: result_diagnostic.map(str::to_owned),
                ..Default::default()
            },
        };
        detail.firing.state = crate::automations::FiringState::Failed;
        detail.firing.finished_ms = run.finished_ms;
        detail.firing.agent = Some(agent);
        detail.firing.run = Some(run.id);
        detail.firing.diagnostic = firing_diagnostic.map(str::to_owned);
        detail.run = Some(run);
        detail
    }

    #[test]
    fn run_history_opens_a_live_fresh_terminal_until_it_finishes() {
        use crate::{
            agent_execution::{HostedSession, Placement, State as RunState},
            automations::FiringState,
            model::{
                BootId, ChannelId, HostIncarnation, HostSessionId, LaunchRecipe,
                TerminalContinuity, TerminalExit, TerminalId, TerminalSession,
            },
        };

        let mut detail = diagnostic_run(None, None);
        detail.definition.session_mode = SessionMode::Fresh;
        detail.definition.agent.surface = Surface::Terminal;
        let console = TerminalSession {
            id: TerminalId::new(),
            launch: LaunchRecipe {
                program: "claude".into(),
                arguments: Vec::new(),
                working_directory: "/work".into(),
                environment: Default::default(),
                unset_environment: Default::default(),
            },
            transcript_path: None,
            resume_hint: None,
            predecessor: None,
            recovery_origin: None,
            owned_codex_listener: None,
            continuity: TerminalContinuity::Live {
                host_session_id: HostSessionId::new("host"),
                boot_id: BootId::new("boot"),
                host_incarnation: HostIncarnation::new("instance"),
            },
        };
        detail.agent = Some(Agent {
            name: None,
            id: detail.firing.agent.unwrap(),
            origin: Origin::Automation {
                id: detail.firing.automation,
            },
            spec: detail.definition.agent.clone(),
            placement: Placement::Channel(ChannelId::new()),
            session: Some(HostedSession::Terminal(console.clone())),
            console: Some(console),
            created_ms: 100,
            closed: false,
        });
        detail.firing.state = FiringState::Running;
        detail.run.as_mut().unwrap().state = RunState::Running;
        let mut state = State {
            run: Some(detail.clone()),
            ..Default::default()
        };
        assert!(matches!(
            state.update(Action::OpenSession),
            Some(Effect::Request {
                request: Request::ShowFiring { .. },
                ..
            })
        ));

        // The execution result can settle ahead of its firing's history row.
        detail.run.as_mut().unwrap().state = RunState::Succeeded;
        assert!(openable_run_agent(&detail).is_none());
        detail.firing.state = FiringState::Succeeded;
        detail
            .agent
            .as_mut()
            .unwrap()
            .console
            .as_mut()
            .unwrap()
            .continuity = TerminalContinuity::Exited {
            last_exit: TerminalExit {
                code: Some(0),
                signal: None,
                occurred_at_unix_ms: 200,
            },
        };
        let mut state = State {
            run: Some(detail),
            ..Default::default()
        };
        assert!(state.update(Action::OpenSession).is_none());
        assert!(state.pending.is_none());
        Outline::of(&state, 900.0, 700.0).text("This run's terminal has ended.");
    }

    #[test]
    fn run_history_opens_a_completed_hidden_chat_with_a_saved_conversation() {
        use crate::agent_execution::{HostedSession, Placement, State as RunState};
        use crate::automations::FiringState;
        use crate::model::{
            BootId, ChannelId, HostIncarnation, HostSessionId, HostSessionProof, LaunchRecipe,
            TerminalId,
        };

        let mut detail = diagnostic_run(None, None);
        detail.definition.session_mode = SessionMode::Fresh;
        detail.definition.visibility = Some(Visibility::Headless);
        detail.firing.state = FiringState::Succeeded;
        detail.run.as_mut().unwrap().state = RunState::Succeeded;
        detail.agent = Some(Agent {
            name: None,
            id: detail.firing.agent.unwrap(),
            origin: Origin::Automation {
                id: detail.firing.automation,
            },
            spec: detail.definition.agent.clone(),
            placement: Placement::Channel(ChannelId::new()),
            session: Some(HostedSession::Chat(crate::chat::Session {
                id: TerminalId::new(),
                proof: Some(HostSessionProof {
                    host_session_id: HostSessionId::new("host"),
                    boot_id: BootId::new("boot"),
                    host_incarnation: HostIncarnation::new("instance"),
                }),
                native_continuity: Default::default(),
                terminal: None,
                owned_codex_listener: None,
                launch: crate::chat::Launch {
                    provider: Provider::Claude,
                    session_id: Some(Uuid::new_v4().to_string()),
                    recipe: LaunchRecipe {
                        program: "claude".into(),
                        arguments: Vec::new(),
                        working_directory: "/work".into(),
                        environment: Default::default(),
                        unset_environment: Default::default(),
                    },
                    draft_model: None,
                },
            })),
            console: None,
            created_ms: 100,
            closed: false,
        });
        let firing = detail.firing.id;
        let mut state = State {
            run: Some(detail),
            ..Default::default()
        };
        assert!(matches!(
            state.update(Action::OpenSession),
            Some(Effect::Request {
                request: Request::ShowFiring { id },
                ..
            }) if id == firing
        ));
    }

    #[test]
    fn run_details_show_identical_diagnostics_once_without_losing_result_or_notices() {
        let diagnostic = "Cannot start claude: No such file or directory (os error 2)";
        let mut detail = diagnostic_run(Some(diagnostic), Some(diagnostic));
        detail.firing.release_pending = true;
        let result = &mut detail.run.as_mut().unwrap().result;
        result.text = "Retained partial result".into();
        result.truncated = true;
        let state = State {
            run: Some(detail),
            ..Default::default()
        };
        for width in [360.0, 900.0] {
            let outline = Outline::of(&state, width, 700.0);
            assert_eq!(
                outline
                    .texts
                    .iter()
                    .filter(|(text, _)| text == diagnostic)
                    .count(),
                1,
                "one initiating diagnostic at width {width}"
            );
            for text in [
                "Retained partial result",
                "This result was shortened to keep history bounded.",
                "Session release pending. New runs cannot start until cleanup finishes.",
                "Cancel run",
                "Open agent",
                "Run history",
            ] {
                outline.text(text);
            }
        }
    }

    #[test]
    fn run_details_without_result_text_render_no_blank_body() {
        let diagnostic = "Cannot start claude: No such file or directory (os error 2)";
        let state = State {
            run: Some(diagnostic_run(Some(diagnostic), Some(diagnostic))),
            ..Default::default()
        };
        for width in [360.0, 900.0] {
            let outline = Outline::of(&state, width, 700.0);
            assert!(
                outline.texts.iter().all(|(text, _)| !text.is_empty()),
                "no empty result body at width {width}"
            );
            outline.text(diagnostic);
        }
    }

    #[test]
    fn run_details_preserve_distinct_diagnostics_and_result_text_even_when_it_matches() {
        let summary = "Provider launch failed";
        let extra = "Provider launch failed: executable is unavailable";
        let mut detail = diagnostic_run(Some(summary), Some(extra));
        detail.run.as_mut().unwrap().result.text = summary.into();
        let state = State {
            run: Some(detail),
            ..Default::default()
        };
        for width in [360.0, 900.0] {
            let outline = Outline::of(&state, width, 700.0);
            let messages: Vec<_> = outline
                .texts
                .iter()
                .map(|(text, _)| text.as_str())
                .filter(|text| *text == summary || *text == extra)
                .collect();
            assert_eq!(messages, [summary, summary, extra]);
        }
    }

    #[test]
    fn run_details_preserve_one_sided_diagnostics_and_unbound_firing_history() {
        let diagnostic = "The provider could not start";
        for (firing, result, bound_run) in [
            (Some(diagnostic), None, true),
            (None, Some(diagnostic), true),
            (Some(diagnostic), None, false),
        ] {
            let mut detail = diagnostic_run(firing, result);
            if !bound_run {
                detail.firing.run = None;
                detail.run = None;
            }
            let state = State {
                run: Some(detail),
                ..Default::default()
            };
            let outline = Outline::of(&state, 360.0, 700.0);
            assert_eq!(
                outline
                    .texts
                    .iter()
                    .filter(|(text, _)| text == diagnostic)
                    .count(),
                1,
                "retained diagnostic with firing={firing:?}, result={result:?}, bound_run={bound_run}"
            );
        }
    }

    #[test]
    fn a_run_trail_never_leaves_run_history_or_links_an_automation_it_cannot_show() {
        let owner = automation();
        let detail = run_of(&owner);
        let links_name = |state: &State| {
            buttons(state, 900.0)
                .into_iter()
                .any(|(name, enabled)| enabled && name.contains("Daily review"))
        };
        // Opened from Run history: the automation may have been removed, and
        // the loaded page must survive, so the name is not a way out.
        let mut state = State {
            all_history: true,
            history: vec![detail.firing.clone()],
            history_status: HistoryStatus::Loaded,
            run: Some(detail.clone()),
            ..Default::default()
        };
        assert!(!links_name(&state), "{:?}", buttons(&state, 900.0));
        assert!(
            buttons(&state, 900.0).contains(&("Back to Run history".to_owned(), true)),
            "the trail leads back to the loaded page: {:?}",
            buttons(&state, 900.0)
        );
        // Opened from an alert with no list behind it: unknown, so unlinked.
        state.all_history = false;
        state.history.clear();
        assert!(!links_name(&state), "{:?}", buttons(&state, 900.0));
        // A listed automation can be shown.
        state.rows = vec![owner.summary(None)];
        assert!(links_name(&state), "{:?}", buttons(&state, 900.0));
    }

    #[test]
    fn the_current_tab_returns_to_its_view_from_anything_open_beneath_it() {
        let owner = automation();
        let tab = |state: &State, name: &str| {
            buttons(state, 900.0)
                .into_iter()
                .find(|(announced, _)| announced == name)
                .unwrap_or_else(|| panic!("{name:?} in {:?}", buttons(state, 900.0)))
                .1
        };
        let mut state = State {
            rows: vec![owner.summary(None)],
            ..Default::default()
        };
        assert!(
            !tab(&state, "Automations and their schedules"),
            "the list on screen is not chosen again"
        );
        // Where it leads back to is what the tab is named for.
        state.selected = Some(owner.clone());
        assert!(
            tab(&state, "Back to the automation list"),
            "a selection is left through its tab"
        );
        state.run = Some(run_of(&owner));
        assert!(
            tab(&state, "Back to the automation list"),
            "a run is left through its tab"
        );
        state.all_history = true;
        assert!(tab(&state, "Back to Run history"));
    }

    #[test]
    fn an_empty_list_is_not_claimed_while_reading_or_after_a_failed_read() {
        let texts = |state: &State| {
            Outline::of(state, 900.0, 700.0)
                .texts
                .into_iter()
                .map(|(text, _)| text)
                .collect::<Vec<_>>()
        };
        let says = |state: &State, text: &str| texts(state).iter().any(|drawn| drawn == text);
        let fail = |state: &mut State, pending: Pending, error: &str| {
            state.pending = Some((7, pending));
            state.update(Action::Received {
                sequence: 7,
                result: std::sync::Arc::new(Err(error.into())),
            });
        };
        let loaded = State {
            list_status: ListStatus::Loaded,
            ..Default::default()
        };
        assert!(says(&loaded, "No automations yet"));
        // An alert opening its run before any list has been read.
        let mut state = State {
            pending: Some((1, Pending::ViewRun)),
            ..Default::default()
        };
        assert!(
            !says(&state, "No automations yet"),
            "a read in flight is not an empty list"
        );

        // The run's failure is its own: the list was never read, not empty
        // and not failed.
        fail(&mut state, Pending::ViewRun, "Run unavailable");
        assert!(says(&state, "Run unavailable"), "{:?}", texts(&state));
        assert!(!says(&state, "No automations yet"));
        assert!(!says(&state, "Couldn't load automations"));
        // The next poll reads the list; nothing asks the person to.
        assert!(says(&state, "Loading automations…"), "{:?}", texts(&state));

        // The list's own failure is stated once, in place, with a retry.
        fail(
            &mut state,
            Pending::List { append: false },
            "Daemon unavailable",
        );
        assert!(says(&state, "Couldn't load automations"));
        assert!(!says(&state, "No automations yet"));
        assert_eq!(
            texts(&state)
                .iter()
                .filter(|text| *text == "Daemon unavailable")
                .count(),
            1,
            "{:?}",
            texts(&state)
        );
        assert!(
            buttons(&state, 900.0).contains(&("Retry".to_owned(), true)),
            "{:?}",
            buttons(&state, 900.0)
        );

        // A later failure elsewhere is not the list's.
        let mut state = loaded;
        fail(&mut state, Pending::ViewRun, "Run unavailable");
        assert!(says(&state, "Run unavailable"));
        assert!(!says(&state, "Couldn't load automations"));
    }

    #[test]
    fn a_long_name_gives_up_width_before_the_trail_around_it() {
        let mut owner = automation();
        owner.definition.name =
            "Summarize every pull request opened against the release branch overnight".to_owned();
        let state = State {
            all_history: true,
            run: Some(run_of(&owner)),
            ..Default::default()
        };
        let wide = Outline::of(&state, 2000.0, 700.0);
        let name = owner.definition.name.as_str();
        for width in [300.0, 360.0, 480.0] {
            let outline = Outline::of(&state, width, 700.0);
            for level in ["Run history", "Run"] {
                assert!(
                    outline.last(level).width >= wide.last(level).width - 0.5,
                    "at {width} px {level:?} keeps its whole label: {:?} of {:?}",
                    outline.last(level),
                    wide.last(level)
                );
            }
            let run = outline.last("Run");
            assert!(
                run.x + run.width <= width,
                "at {width} px the trail ends inside the pane: {run:?}"
            );
            assert!(
                outline.text(name).width < wide.text(name).width,
                "at {width} px the name is shortened instead"
            );
        }
    }

    #[test]
    fn a_draft_trail_returns_to_the_view_it_was_started_from() {
        let mut state = State::default();
        state.update(Action::AllHistory);
        state.pending = None;
        state.update(Action::New);
        let trail = buttons(&state, 900.0);
        assert!(
            trail.contains(&("Back to Run history".to_owned(), true)),
            "{trail:?}"
        );
        assert!(!trail.iter().any(|(name, _)| name == "Back to Automations"));
        state.update(Action::CancelEdit);
        assert!(state.draft.is_none());
        assert_eq!(state.section(), Section::RunHistory);

        // An edit leads back to the automation it changes.
        let owner = automation();
        let mut state = State {
            rows: vec![owner.summary(None)],
            selected: Some(owner),
            ..Default::default()
        };
        state.update(Action::Edit);
        assert!(
            buttons(&state, 900.0).contains(&("Back to Daily review".to_owned(), true)),
            "{:?}",
            buttons(&state, 900.0)
        );
    }

    #[test]
    fn a_narrow_header_draws_its_tabs_compact_ahead_of_its_commands() {
        let state = State {
            rows: vec![automation().summary(None)],
            list_status: ListStatus::Loaded,
            ..Default::default()
        };
        let wide = Outline::of(&state, 900.0, 700.0).text("Run history");
        for width in [300.0, 360.0] {
            let tab = Outline::of(&state, width, 700.0).text("Run history");
            assert!(
                tab.height < wide.height,
                "at {width} px the tabs use caption text: {tab:?} {wide:?}"
            );
            // New automation, an icon, follows the tabs.
            let commands = crate::design::PRIMARY_CONTROL_SIZE + space::S;
            assert!(
                tab.x + tab.width <= width - space::L - commands,
                "at {width} px the last tab ends before the header's commands: {tab:?}"
            );
        }
    }

    /// The pane reads what it shows by itself, so its header offers no
    /// refresh; a foreground read in flight shows as progress, not as a
    /// control, and New automation waits for it.
    #[test]
    fn the_header_offers_no_refresh_and_shows_a_read_in_flight_as_progress() {
        let state = |pending| State {
            rows: vec![automation().summary(None)],
            list_status: ListStatus::Loaded,
            pending,
            ..Default::default()
        };
        let idle = buttons(&state(None), 900.0);
        let busy = buttons(&state(Some((1, Pending::List { append: false }))), 900.0);
        for buttons in [&idle, &busy] {
            assert!(
                !buttons
                    .iter()
                    .any(|(label, _)| label.contains("Refresh") || label.contains("Loading")),
                "{buttons:?}"
            );
        }
        assert!(
            idle.contains(&("New automation".to_owned(), true)),
            "{idle:?}"
        );
        assert!(
            busy.contains(&("New automation".to_owned(), false)),
            "{busy:?}"
        );
    }

    #[test]
    fn user_navigation_supersedes_background_history_without_accepting_its_late_reply() {
        use crate::automations::FiringState;
        let selected = automation();
        let mut old_run = history_firing(100, FiringState::Running);
        old_run.automation = selected.id;
        let mut state = State {
            selected: Some(selected.clone()),
            history: vec![old_run.clone()],
            history_status: HistoryStatus::Loaded,
            ..Default::default()
        };
        let Some(Effect::Request { sequence: show, .. }) = state.update(Action::Tick) else {
            panic!("background definition poll");
        };
        assert!(state.pending.unwrap().1.background_read());
        assert!(
            state.update(Action::Tick).is_none(),
            "ticks coalesce while a read is pending"
        );
        let Some(Effect::Request {
            sequence: history, ..
        }) = state.update(Action::Received {
            sequence: show,
            result: std::sync::Arc::new(Ok(Response::Automation(Box::new(selected)))),
        })
        else {
            panic!("background history poll");
        };
        assert_eq!(
            state.history_status,
            HistoryStatus::Loaded,
            "cached history remains usable while polling"
        );
        let fresh = (151..201)
            .rev()
            .map(|created| {
                let mut firing = history_firing(created, FiringState::Running);
                firing.automation = old_run.automation;
                firing
            })
            .collect();
        let Some(Effect::Request {
            sequence: detail, ..
        }) = state.update(Action::Received {
            sequence: history,
            result: std::sync::Arc::new(Ok(Response::History(history_page(fresh, true)))),
        })
        else {
            panic!("active row poll");
        };
        let next = Uuid::new_v4();
        let Some(Effect::Request {
            sequence: selection,
            request,
        }) = state.update(Action::Select(next))
        else {
            panic!("user selection interrupts polling");
        };
        assert!(matches!(request, Request::Show { id } if id == next));
        assert!(selection > detail);
        assert!(
            !state.pending.unwrap().1.background_read(),
            "foreground loads retain their guard"
        );
        assert!(
            state
                .update(Action::Received {
                    sequence: detail,
                    result: std::sync::Arc::new(Ok(Response::History(history_page(
                        vec![old_run],
                        false
                    ))))
                })
                .is_none()
        );
        assert!(state.selected.is_none());
        assert!(state.history.is_empty());
        assert_eq!(state.pending.unwrap().0, selection);
    }

    #[test]
    fn editing_supersedes_a_background_poll_but_not_an_in_flight_save() {
        let mut state = State {
            selected: Some(automation()),
            ..Default::default()
        };
        state.update(Action::Tick);
        state.update(Action::Edit);
        assert!(state.draft.is_some());
        assert!(state.pending.is_none());
        let draft = state.draft.as_ref().unwrap().name.clone();
        state.pending = Some((99, Pending::Save));
        assert!(state.update(Action::Select(Uuid::new_v4())).is_none());
        assert_eq!(state.draft.as_ref().unwrap().name, draft);
        assert!(matches!(state.pending, Some((99, Pending::Save))));
    }

    #[test]
    fn background_history_refresh_preserves_older_pages_and_updates_active_rows() {
        use crate::automations::FiringState;
        for terminal_pending in [false, true] {
            let newest = history_firing(100, FiringState::Running);
            let mut older = history_firing(
                1,
                if terminal_pending {
                    FiringState::Failed
                } else {
                    FiringState::Running
                },
            );
            older.release_pending = terminal_pending;
            let cursor = HistoryCursor {
                created_ms: 1,
                id: older.id,
            };
            let mut state = State {
                all_history: true,
                history: vec![newest.clone(), older.clone()],
                history_next: Some(cursor.clone()),
                history_status: HistoryStatus::Loaded,
                ..Default::default()
            };
            let Some(Effect::Request { sequence, .. }) = state.update(Action::Tick) else {
                panic!("history poll expected");
            };
            let mut completed = newest.clone();
            completed.state = FiringState::Succeeded;
            let mut newest_page = vec![completed];
            newest_page
                .extend((1..PAGE).map(|i| history_firing(100 - i as u64, FiringState::Succeeded)));
            let expected_before =
                history_cursor(including_history_key(history_key(&older)).unwrap().unwrap());
            let Some(Effect::Request { sequence, request }) = state.update(Action::Received {
                sequence,
                result: std::sync::Arc::new(Ok(Response::History(history_page(newest_page, true)))),
            }) else {
                panic!("active older firing poll expected");
            };
            assert!(
                matches!(request, Request::History { id: None, before: Some(before), limit: PAGE } if before == expected_before)
            );
            assert_eq!(
                state.history.len(),
                PAGE + 1,
                "the page's new runs join above the older loaded one"
            );
            assert_eq!(state.history_next, Some(cursor));
            let mut completed = older;
            let completed_id = completed.id;
            completed.state = if terminal_pending {
                FiringState::Failed
            } else {
                FiringState::Succeeded
            };
            completed.release_pending = false;
            state.update(Action::Received {
                sequence,
                result: std::sync::Arc::new(Ok(Response::History(history_page(
                    vec![completed],
                    false,
                )))),
            });
            assert_eq!(state.history[0].state, FiringState::Succeeded);
            assert_eq!(state.history[PAGE].id, completed_id);
            assert_eq!(
                state.history[PAGE].state,
                if terminal_pending {
                    FiringState::Failed
                } else {
                    FiringState::Succeeded
                }
            );
            assert!(
                !state.history[PAGE].release_pending,
                "older terminal rows must lose stale pending badges"
            );
            assert!(
                state.run.is_none(),
                "background polling must not open run detail"
            );
            assert!(state.pending.is_none());
        }
    }

    #[test]
    fn background_new_runs_join_the_top_and_keep_the_older_pages_beneath() {
        use crate::automations::FiringState;
        let original = (0..PAGE)
            .rev()
            .map(|i| history_firing((i + 100) as u64, FiringState::Succeeded))
            .collect::<Vec<_>>();
        let cursor = HistoryCursor {
            created_ms: 100,
            id: original.last().unwrap().id,
        };
        let mut state = State {
            all_history: true,
            history: original.clone(),
            history_next: Some(cursor.clone()),
            history_status: HistoryStatus::Loaded,
            ..Default::default()
        };
        // Three runs since: the newest page is them and the newest of the
        // loaded ones, and goes on below.
        let new = (0..3)
            .rev()
            .map(|i| history_firing(1000 + i, FiringState::Succeeded))
            .collect::<Vec<_>>();
        let page = new
            .iter()
            .chain(&original[..PAGE - 3])
            .cloned()
            .collect::<Vec<_>>();
        let Some(Effect::Request { sequence, .. }) = state.update(Action::Tick) else {
            panic!("history poll expected");
        };
        state.update(Action::Received {
            sequence,
            result: std::sync::Arc::new(Ok(Response::History(history_page(page, true)))),
        });
        assert_eq!(
            state
                .history
                .iter()
                .map(|firing| firing.id)
                .collect::<Vec<_>>(),
            new.iter()
                .chain(&original)
                .map(|firing| firing.id)
                .collect::<Vec<_>>(),
            "new runs join at the top; the loaded ones stay beneath"
        );
        assert_eq!(
            state.history_next,
            Some(cursor.clone()),
            "older pages go on where they did"
        );
        state.pending = None;

        // More runs than a page holds: the newest page no longer reaches
        // the runs shown, so it replaces them rather than leave a gap.
        let burst = (0..PAGE)
            .rev()
            .map(|i| history_firing((5000 + i) as u64, FiringState::Succeeded))
            .collect::<Vec<_>>();
        let Some(Effect::Request { sequence, .. }) = state.update(Action::Tick) else {
            panic!("history poll expected");
        };
        let page = history_page(burst.clone(), true);
        let next = page.next.clone();
        state.update(Action::Received {
            sequence,
            result: std::sync::Arc::new(Ok(Response::History(page))),
        });
        assert_eq!(
            state
                .history
                .iter()
                .map(|firing| firing.id)
                .collect::<Vec<_>>(),
            burst.iter().map(|firing| firing.id).collect::<Vec<_>>()
        );
        assert_eq!(state.history_next, next);

        // A failed read keeps what is shown for the next poll.
        let Some(Effect::Request { sequence, .. }) = state.update(Action::Tick) else {
            panic!("history poll expected");
        };
        state.update(Action::Received {
            sequence,
            result: std::sync::Arc::new(Err("offline".into())),
        });
        assert_eq!(
            state.history.len(),
            PAGE,
            "failed refresh retains the history shown"
        );
        Outline::of(&state, 900.0, 700.0).text(
            "Couldn't read run history just now; trying again. These runs may be out of date.",
        );
    }

    #[test]
    fn an_initially_empty_history_can_populate_one_bounded_page_automatically() {
        use crate::automations::{FiringState, HistoryPage};
        let mut state = State {
            all_history: true,
            history_status: HistoryStatus::Loaded,
            ..Default::default()
        };
        let Some(Effect::Request { sequence, .. }) = state.update(Action::Tick) else {
            panic!("empty history poll expected");
        };
        let newest = history_firing(100, FiringState::Succeeded);
        state.update(Action::Received {
            sequence,
            result: std::sync::Arc::new(Ok(Response::History(HistoryPage {
                firings: vec![newest.clone()],
                next: None,
            }))),
        });
        assert_eq!(state.history.len(), 1);
        assert_eq!(state.history[0].id, newest.id);
    }

    #[test]
    fn selecting_an_automation_loads_history_and_distinguishes_failure_from_empty() {
        let mut state = State::default();
        let automation = automation();
        let Some(Effect::Request { sequence, .. }) = state.update(Action::Select(automation.id))
        else {
            panic!("definition request expected");
        };
        assert!(state.selected.is_none());
        let Some(Effect::Request { sequence, request }) = state.update(Action::Received {
            sequence,
            result: std::sync::Arc::new(Ok(Response::Automation(Box::new(automation.clone())))),
        }) else {
            panic!("history request expected after selection");
        };
        assert!(
            matches!(request, Request::History { id: Some(id), before: None, .. } if id == automation.id)
        );
        assert_eq!(state.history_status, HistoryStatus::Loading);
        state.update(Action::Received {
            sequence,
            result: std::sync::Arc::new(Err("offline".into())),
        });
        assert_eq!(
            state.history_status,
            HistoryStatus::Failed("offline".into())
        );
        let Some(Effect::Request { sequence, .. }) = state.update(Action::History) else {
            panic!("history retry expected");
        };
        state.update(Action::Received {
            sequence,
            result: std::sync::Arc::new(Ok(Response::History(crate::automations::HistoryPage {
                firings: Vec::new(),
                next: None,
            }))),
        });
        assert_eq!(state.history_status, HistoryStatus::Loaded);
        assert!(state.history.is_empty());
    }

    #[test]
    fn all_automation_history_is_independent_of_current_definition_selection() {
        let mut state = State {
            selected: Some(automation()),
            ..Default::default()
        };
        let Some(Effect::Request {
            request:
                Request::History {
                    id: None,
                    before: None,
                    ..
                },
            ..
        }) = state.update(Action::AllHistory)
        else {
            panic!("global history request expected")
        };
        assert!(state.selected.is_none());
        assert!(state.all_history);
        state.pending = None;
        assert!(matches!(
            state.update(Action::Tick),
            Some(Effect::Request {
                request: Request::History {
                    id: None,
                    before: None,
                    ..
                },
                ..
            })
        ));
        state.pending = None;
        assert!(matches!(
            state.update(Action::Refresh),
            Some(Effect::Request {
                request: Request::History {
                    id: None,
                    before: None,
                    ..
                },
                ..
            })
        ));
    }

    #[test]
    fn confirmation_uses_the_immutable_displayed_launch_revision() {
        let selected = automation();
        let mut state = State {
            selected: Some(selected.clone()),
            ..State::default()
        };
        state.update(Action::Enable);
        let confirmation = state.confirmation.as_ref().unwrap();
        let generation = confirmation.generation;
        assert_eq!(confirmation.automation, selected);
        // An external update cannot change the already displayed consent.
        state.selected.as_mut().unwrap().revision += 1;
        let Some(Effect::Request {
            request:
                Request::SetEnabled {
                    revision,
                    confirmed,
                    ..
                },
            ..
        }) = state.update(Action::Confirm(generation))
        else {
            panic!("expected exact confirmation");
        };
        assert_eq!(revision, selected.revision);
        assert!(confirmed);
    }

    #[test]
    fn uncertain_manual_reply_reuses_its_idempotency_key() {
        let mut state = State {
            selected: Some(automation()),
            ..State::default()
        };
        state.update(Action::RunNow);
        let generation = state.confirmation.as_ref().unwrap().generation;
        let Some(Effect::Request {
            sequence,
            request: original,
        }) = state.update(Action::Confirm(generation))
        else {
            panic!("expected run request");
        };
        state.update(Action::Received {
            sequence,
            result: std::sync::Arc::new(Err("Connection lost after send".into())),
        });
        state.update(Action::RunNow);
        let generation = state.confirmation.as_ref().unwrap().generation;
        let Some(Effect::Request { request: retry, .. }) =
            state.update(Action::Confirm(generation))
        else {
            panic!("expected retry");
        };
        assert_eq!(
            retry, original,
            "transport ambiguity cannot mint a second run"
        );
    }

    #[test]
    fn the_list_and_detail_show_paths_from_home_and_times_by_day() {
        let home = directories::UserDirs::new().unwrap().home_dir().to_owned();
        let mut selected = automation();
        let project = home.join("projects/acme-api");
        selected.definition.agent.target.repository = project.clone();
        selected.definition.agent.target.directory = project;
        selected.definition.when = When::Schedule(Schedule {
            pattern: SchedulePattern::Weekdays {
                hour: 8,
                minute: 30,
            },
            timezone: "America/New_York".into(),
        });
        // Use a date before Vancouver's 2026 switch to year-round UTC-7.
        let raw = "2025-12-02T08:30";
        let due: jiff::Timestamp = "2025-12-02T13:30:00Z".parse().unwrap();
        selected.next = Some(crate::automations::Occurrence {
            due_ms: due.as_millisecond() as u64,
            local: raw.into(),
        });
        selected.enabled = true;
        // Late on Monday evening in Vancouver, already Tuesday in New York.
        let now = "2025-12-02T07:40:00Z".parse().unwrap();
        let read_in = |zone: &str| State {
            calendar: Some(Calendar::new(now, jiff::tz::db().get(zone).unwrap())),
            rows: vec![selected.summary(None)],
            selected: Some(selected.clone()),
            ..Default::default()
        };
        let vancouver = read_in("America/Vancouver");
        let outline = Outline::of(&vancouver, 900.0, 700.0);
        outline.text("~/projects/acme-api");
        outline.text("Next: Tomorrow at 05:30");
        outline.text("Enabled · Next: Tomorrow at 05:30 (08:30 America/New_York)");
        outline.text("Weekdays at 08:30 America/New_York · ~/projects/acme-api");
        let home = home.to_string_lossy();
        assert!(
            !outline
                .texts
                .iter()
                .any(|(text, _)| text.contains(raw) || text.contains(home.as_ref())),
            "{:?}",
            outline.texts
        );
        // In the schedule's own zone, neither line names it.
        let new_york = Outline::of(&read_in("America/New_York"), 900.0, 700.0);
        new_york.text("Next: Today at 08:30");
        new_york.text("Enabled · Next: Today at 08:30");
        new_york.text("Weekdays at 08:30 · ~/projects/acme-api");
    }

    #[test]
    fn stale_response_cannot_replace_the_current_automation_view() {
        let mut state = State::default();
        let Some(Effect::Request { sequence, .. }) = state.update(Action::Refresh) else {
            panic!("expected query");
        };
        state.update(Action::Received {
            sequence: sequence.wrapping_sub(1),
            result: std::sync::Arc::new(Ok(Response::Automation(Box::new(automation())))),
        });
        assert!(state.selected.is_none());
        assert!(state.pending.is_some());
    }

    fn models() -> Models {
        let model = |id: &str, reasoning: &[&str]| Model {
            id: id.into(),
            label: id.to_uppercase(),
            reasoning: reasoning.iter().map(|&effort| effort.into()).collect(),
        };
        Models::from([(
            Provider::Codex,
            vec![
                model("luna", &["low", "medium", "high"]),
                model("sol", &["medium", "xhigh"]),
                model("plain", &[]),
            ],
        )])
    }

    /// An editor open on a saved Codex definition with every choice present.
    fn editing(model: Option<&str>, effort: Option<&str>) -> (State, Automation) {
        let mut existing = automation();
        let agent = &mut existing.definition.agent;
        agent.provider = Provider::Codex;
        agent.account = Some(crate::account::Account::system(Provider::Codex).id());
        agent.model = model.map(Into::into);
        agent.reasoning_effort = effort.map(Into::into);
        let agent = existing.definition.agent.clone();
        let mut state = State {
            selected: Some(existing.clone()),
            ..State::default()
        };
        state.set_choices(
            vec![TargetChoice {
                label: "Fixture".into(),
                target: agent.target.clone(),
                defaults: BTreeMap::new(),
            }],
            vec![AccountChoice {
                label: "Codex".into(),
                provider: Provider::Codex,
                id: agent.account.clone().unwrap(),
            }],
            models(),
        );
        state.update(Action::Edit);
        (state, existing)
    }

    fn saved_effort(state: &State) -> Result<Option<String>, String> {
        let draft = state.draft.as_ref().unwrap();
        draft
            .definition(&state.models)
            .map(|definition| definition.agent.reasoning_effort)
    }

    #[test]
    fn a_new_automation_saves_with_its_agent_visible_by_default() {
        let (mut state, _) = editing(None, None);
        state.update(Action::CancelEdit);
        state.update(Action::New);
        state.update(Action::Provider(1));
        state.update(Action::Field(Field::Name, "Daily review".into()));
        state.update(Action::Field(Field::Timezone, "UTC".into()));
        state.update(Action::Prompt(text_editor::Action::Edit(
            text_editor::Edit::Insert('x'),
        )));

        let Some(Effect::Request {
            request: Request::Create { definition },
            ..
        }) = state.update(Action::Save)
        else {
            panic!("a new automation should save: {:?}", state.error);
        };
        assert_eq!(definition.visibility, Some(Visibility::Headfull));
    }

    #[test]
    fn editing_visibility_tracks_unsaved_changes_and_saves_the_selected_mode() {
        for (saved, show, expected) in [
            (None, false, Visibility::Headless),
            (Some(Visibility::Headless), true, Visibility::Headfull),
            (Some(Visibility::Headfull), false, Visibility::Headless),
        ] {
            let (mut state, mut existing) = editing(None, None);
            state.update(Action::CancelEdit);
            existing.definition.visibility = saved;
            state.selected = Some(existing.clone());
            state.update(Action::Edit);
            assert_eq!(
                state.draft.as_ref().unwrap().visibility,
                saved.unwrap_or_default()
            );
            assert!(!state.draft_dirty());

            state.update(Action::ShowAgent(show));
            assert!(state.draft_dirty());
            state.update(Action::ShowAgent(!show));
            assert!(!state.draft_dirty());
            state.update(Action::ShowAgent(show));

            let Some(Effect::Request {
                request: Request::Edit { definition, .. },
                ..
            }) = state.update(Action::Save)
            else {
                panic!("visibility should save: {:?}", state.error);
            };
            assert_eq!(definition.visibility, Some(expected));
            assert!(definition.same_execution_as(&existing.definition));
        }
    }

    #[test]
    fn restoring_a_built_in_keeps_only_a_reuse_time_the_person_chose() {
        let (mut state, existing) = editing(None, None);
        state.update(Action::CancelEdit);
        let restored = |state: &mut State, version: u32, change: &dyn Fn(&mut Definition)| {
            let mut selected = existing.clone();
            let mut definition = builtin::default_at(
                builtin::PERMISSION_REVIEWER,
                version,
                existing.definition.agent.target.clone(),
            )
            .unwrap();
            definition.agent.account = existing.definition.agent.account.clone();
            definition.name = "My reviewer".into();
            change(&mut definition);
            selected.definition = definition;
            state.selected = Some(selected);
            state.update(Action::RestoreDefault);
            let definition = state
                .draft
                .take()
                .unwrap()
                .definition(&state.models)
                .unwrap();
            assert_eq!(definition.name, "Permission reviewer");
            definition.reuse_minutes
        };
        let default = Some(builtin::REVIEWER_REUSE_MINUTES);
        // One from before built-ins had a reuse time takes the default.
        assert_eq!(restored(&mut state, 1, &|_| {}), default);
        // As does one switched to a fresh agent each run.
        let fresh = |definition: &mut Definition| {
            definition.session_mode = SessionMode::Fresh;
            definition.reuse_minutes = None;
        };
        assert_eq!(restored(&mut state, 2, &fresh), default);
        // One the person chose, even never, stays.
        assert_eq!(
            restored(&mut state, 2, &|definition| definition.reuse_minutes =
                Some(5)),
            Some(5)
        );
        assert_eq!(
            restored(&mut state, 2, &|definition| definition.reuse_minutes = None),
            None
        );
    }

    #[test]
    fn a_reuse_time_is_offered_with_a_saved_one_and_saves_only_while_reusing() {
        assert_eq!(reuse_time_label(None), "Never");
        assert_eq!(reuse_time_label(Some(1)), "1 minute");
        assert_eq!(reuse_time_label(Some(45)), "45 minutes");
        assert_eq!(reuse_time_label(Some(240)), "4 hours");
        assert_eq!(reuse_time_label(Some(2 * 24 * 60)), "2 days");
        assert_eq!(reuse_time_label(Some(7 * 24 * 60)), "1 week");

        let (mut state, mut existing) = editing(None, None);
        state.update(Action::CancelEdit);
        existing.definition.session_mode = SessionMode::Reuse;
        existing.definition.reuse_minutes = Some(45);
        state.selected = Some(existing.clone());
        state.update(Action::Edit);
        let times = state.draft.as_ref().unwrap().reuse_times();
        assert_eq!(
            times,
            [
                None,
                Some(15),
                Some(30),
                Some(45),
                Some(60),
                Some(240),
                Some(1440),
                Some(10080)
            ]
        );
        assert!(!state.draft_dirty());

        // Choosing another keeps the saved one offered, to choose again.
        state.update(Action::ReuseTime(2));
        assert!(state.draft_dirty());
        assert_eq!(state.draft.as_ref().unwrap().reuse_times(), times);
        state.update(Action::ReuseTime(3));
        assert!(!state.draft_dirty());
        state.update(Action::ReuseTime(2));
        // A fresh agent each run has no reuse time to save.
        state.update(Action::Reuse(false));
        let draft = state.draft.as_ref().unwrap();
        assert_eq!(draft.definition(&state.models).unwrap().reuse_minutes, None);
        state.update(Action::Reuse(true));
        let Some(Effect::Request {
            request: Request::Edit { definition, .. },
            ..
        }) = state.update(Action::Save)
        else {
            panic!("the reuse time should save: {:?}", state.error);
        };
        assert_eq!(definition.reuse_minutes, Some(30));
        assert!(definition.same_execution_as(&existing.definition));
    }

    #[test]
    fn a_saved_reasoning_effort_reopens_and_saves_unchanged() {
        let (state, existing) = editing(Some("luna"), Some("low"));
        let draft = state.draft.as_ref().unwrap();
        assert_eq!(draft.efforts(&state.models), ["low", "medium", "high"]);
        assert_eq!(
            draft.definition(&state.models).unwrap(),
            existing.definition
        );
    }

    #[test]
    fn efforts_follow_the_models_the_composer_lists() {
        let (mut state, _) = editing(Some("luna"), None);
        state.update(Action::Effort(Some("medium".into())));
        assert_eq!(saved_effort(&state), Ok(Some("medium".into())));
        // An effort carries over to a model that offers it, and only to one.
        state.update(Action::Model(ModelChoice::Listed("sol".into())));
        assert_eq!(saved_effort(&state), Ok(Some("medium".into())));
        state.update(Action::Model(ModelChoice::Listed("plain".into())));
        assert_eq!(saved_effort(&state), Ok(None));
        assert!(
            state
                .draft
                .as_ref()
                .unwrap()
                .efforts(&state.models)
                .is_empty()
        );
        state.update(Action::Model(ModelChoice::Listed("sol".into())));
        state.update(Action::Effort(Some("xhigh".into())));
        state.update(Action::Model(ModelChoice::Default));
        assert_eq!(saved_effort(&state), Ok(None));
        // A typed model keeps the effort chosen for it; the provider decides.
        state.update(Action::Model(ModelChoice::Listed("luna".into())));
        state.update(Action::Effort(Some("high".into())));
        state.update(Action::Model(ModelChoice::Custom));
        state.update(Action::Field(Field::Model, "gpt-future".into()));
        assert_eq!(saved_effort(&state), Ok(Some("high".into())));
        // Model IDs and efforts belong to the provider they were chosen for.
        state.update(Action::Provider(provider_index(Provider::Claude).unwrap()));
        let draft = state.draft.as_ref().unwrap();
        assert!(draft.launch.model.is_empty() && draft.launch.effort.is_none());
    }

    #[test]
    fn an_effort_the_listed_model_does_not_offer_is_refused_by_name() {
        // A definition written through the CLI is shown as saved, not dropped.
        let (state, _) = editing(Some("sol"), Some("low"));
        let draft = state.draft.as_ref().unwrap();
        assert_eq!(draft.efforts(&state.models), ["medium", "xhigh", "low"]);
        let error = saved_effort(&state).unwrap_err();
        assert!(error.contains("SOL does not offer the low"), "{error}");
        // A model the provider has not listed cannot be checked here.
        let (state, _) = editing(Some("unlisted"), Some("low"));
        assert!(state.draft.as_ref().unwrap().custom(&state.models));
        assert_eq!(saved_effort(&state), Ok(Some("low".into())));
    }

    fn account(label: &str, provider: Provider) -> AccountChoice {
        AccountChoice {
            label: label.into(),
            provider,
            id: format!("{}/{}", provider.executable(), Uuid::new_v4())
                .parse()
                .unwrap(),
        }
    }

    fn selected_account(state: &State) -> Option<&str> {
        let draft = state.draft.as_ref().unwrap();
        draft
            .account
            .map(|index| draft.accounts[index].label.as_str())
    }

    #[test]
    fn a_new_automation_starts_on_the_targets_default_account() {
        let work = account("Work", Provider::Claude);
        let personal = account("Personal", Provider::Claude);
        let codex = account("Codex", Provider::Codex);
        let target = |label: &str, claude: &AccountChoice| TargetChoice {
            label: label.into(),
            target: automation().definition.agent.target,
            defaults: BTreeMap::from([(Provider::Claude, claude.id.clone())]),
        };
        let mut state = State::default();
        state.set_choices(
            vec![
                target("Work project", &work),
                target("Side project", &personal),
            ],
            vec![work.clone(), personal.clone(), codex],
            Models::new(),
        );
        state.update(Action::New);
        assert_eq!(selected_account(&state), Some("Work"));
        // The preselection follows the target until the reader picks one.
        state.update(Action::Target(1));
        assert_eq!(selected_account(&state), Some("Personal"));
        state.update(Action::Account(0));
        state.update(Action::Target(0));
        state.update(Action::Target(1));
        assert_eq!(selected_account(&state), Some("Work"));
        // With no default of its own, a provider's only account is chosen.
        state.update(Action::Provider(provider_index(Provider::Codex).unwrap()));
        assert_eq!(selected_account(&state), Some("Codex"));
        // A provider with no account leaves the choice to the reader.
        state.update(Action::Provider(provider_index(Provider::Omp).unwrap()));
        assert_eq!(selected_account(&state), None);
        // Changing provider replaced the picked account with a default.
        state.update(Action::Provider(provider_index(Provider::Claude).unwrap()));
        assert_eq!(selected_account(&state), Some("Personal"));
    }

    #[test]
    fn a_new_automation_starts_in_the_system_timezone() {
        let mut state = State::default();
        state.update(Action::New);
        let timezone = &state.draft.as_ref().unwrap().timezone;
        assert_eq!(
            Some(timezone),
            crate::automations::schedule::system_timezone()
                .or_else(|| Some("UTC".into()))
                .as_ref()
        );
    }

    #[test]
    fn timezones_are_found_by_city_before_any_other_part() {
        assert_eq!(timezone_matches("vancouver", 6), ["America/Vancouver"]);
        assert_eq!(timezone_matches("New york", 1), ["America/New_York"]);
        let europe = timezone_matches("europe/", 6);
        assert_eq!(europe.len(), 6);
        assert!(europe.iter().all(|name| name.starts_with("Europe/")));
        // A city match ranks before a name that only contains the query.
        let city = |name: &str| name.rsplit('/').next().unwrap().to_lowercase();
        let ho = timezone_matches("ho", 200);
        let first_other = ho.iter().position(|name| !city(name).starts_with("ho"));
        assert!(first_other.is_some_and(|index| index > 0));
        assert!(
            ho[first_other.unwrap()..]
                .iter()
                .all(|name| !city(name).starts_with("ho"))
        );
        assert!(timezone_matches("", 6).is_empty());
        assert!(timezone_matches("Mars", 6).is_empty());
    }

    #[test]
    fn an_unknown_timezone_is_refused_before_the_daemon_sees_it() {
        let (mut state, existing) = editing(None, None);
        state.update(Action::Field(Field::Timezone, "Vancouver".into()));
        let draft = state.draft.as_ref().unwrap();
        let error = draft.definition(&state.models).unwrap_err();
        assert!(error.contains("\"Vancouver\""), "{error}");
        state.update(Action::Field(Field::Timezone, "america/vancouver".into()));
        let saved = state
            .draft
            .as_ref()
            .unwrap()
            .definition(&state.models)
            .unwrap();
        assert_eq!(saved.when.schedule().unwrap().timezone, "America/Vancouver");
        assert_eq!(saved.agent, existing.definition.agent);
    }

    #[test]
    fn a_saved_timezone_keeps_its_spelling_so_a_rename_stays_immaterial() {
        let mut existing = automation();
        existing.definition.when.schedule_mut().unwrap().timezone = "america/vancouver".into();
        let mut draft = Draft::new(&[], &[], Some(&existing));
        draft.name = "Renamed review".into();
        assert_eq!(
            Some(&draft.schedule().unwrap()),
            existing.definition.when.schedule()
        );
        // The same zone typed in another case is still the saved one.
        draft.timezone = "America/Vancouver".into();
        assert_eq!(draft.schedule().unwrap().timezone, "america/vancouver");
        // A different zone takes the database's spelling.
        draft.timezone = "europe/london".into();
        assert_eq!(draft.schedule().unwrap().timezone, "Europe/London");
    }

    #[test]
    fn the_editor_offers_providers_in_use_and_the_one_an_automation_is_saved_on() {
        let index = |provider| provider_index(provider).unwrap();
        let mut state = State::default();
        state.set_turned_off(BTreeSet::from([Provider::Claude, Provider::Muse]));
        state.update(Action::New);
        let draft = state.draft.as_ref().unwrap();
        assert_eq!(draft.provider, index(Provider::Codex), "the first in use");
        assert!(!draft.dirty());
        let offered = draft.offered_providers(&state.turned_off);
        assert!(!offered.contains(&index(Provider::Claude)));
        assert!(!offered.contains(&index(Provider::Muse)));

        let mut saved = automation();
        saved.definition.agent.provider = Provider::Muse;
        let mut draft = Draft::new(&[], &[], Some(&saved));
        draft.provider = index(Provider::Codex);
        let offered = draft.offered_providers(&state.turned_off);
        assert!(offered.contains(&index(Provider::Muse)), "the way back");
        assert!(!offered.contains(&index(Provider::Claude)));
    }

    #[test]
    fn absent_saved_account_cannot_silently_switch_to_a_default() {
        let selected = automation();
        let claude = account("Only Claude account", Provider::Claude);
        let draft = Draft::new(&[], &[claude], Some(&selected));
        assert!(
            draft
                .definition(&Models::new())
                .unwrap_err()
                .contains("explicit provider account")
        );
    }

    #[test]
    fn archived_accounts_remain_editable_only_for_their_existing_automation() {
        let archived = account("Archived login", Provider::Claude);
        let mut existing = automation();
        existing.definition.agent.provider = Provider::Claude;
        existing.definition.agent.account = Some(archived.id.clone());
        let mut state = State {
            selected: Some(existing),
            ..State::default()
        };
        state.set_archived_accounts(vec![archived.clone()]);
        state.update(Action::Edit);
        assert_eq!(selected_account(&state), Some("Archived login"));
        assert_eq!(
            state
                .draft
                .as_ref()
                .unwrap()
                .definition(&state.models)
                .unwrap()
                .agent
                .account,
            Some(archived.id.clone())
        );
        state.update(Action::New);
        assert!(state.draft.as_ref().unwrap().accounts.is_empty());
    }
    /// Opening a paused automation acknowledges the notice that said why
    /// the system paused it, so its header says why instead (#7955): read
    /// by itself once nothing else is in flight, without holding up the
    /// controls, and only once per pause however the read turns out.
    #[test]
    fn a_paused_automation_says_why_the_system_paused_it() {
        use crate::automations::{LifecycleCause, LifecycleEvent, LifecyclePage};
        let mut automation = automation();
        automation.updated_ms = 300;
        let id = automation.id;
        let event = |sequence, cause: LifecycleCause, enabled, occurred_ms| LifecycleEvent {
            sequence,
            automation: id,
            revision: sequence,
            occurred_ms,
            cause,
            actor: cause.actor(),
            enabled,
            blocked: false,
            firing: None,
        };
        let header = |state: &State| {
            Outline::of(state, 900.0, 700.0)
                .texts
                .iter()
                .find(|(text, _)| text.starts_with("Paused ·"))
                .map(|(text, _)| text.clone())
        };
        let received = |state: &mut State, sequence, response: Result<Response, String>| {
            state.update(Action::Received {
                sequence,
                result: std::sync::Arc::new(response),
            })
        };
        let open = |state: &mut State| {
            let Some(Effect::Request { sequence, .. }) = state.update(Action::Select(id)) else {
                panic!("the automation is read");
            };
            let Some(Effect::Request { sequence, .. }) = received(
                state,
                sequence,
                Ok(Response::Automation(Box::new(automation.clone()))),
            ) else {
                panic!("its runs are read");
            };
            received(
                state,
                sequence,
                Ok(Response::History(crate::automations::HistoryPage {
                    firings: vec![],
                    next: None,
                })),
            )
        };
        let mut state = State {
            rows: vec![automation.summary(None)],
            list_status: ListStatus::Loaded,
            ..Default::default()
        };
        let Some(Effect::Request { sequence, request }) = open(&mut state) else {
            panic!("why it is paused is read");
        };
        assert_eq!(
            request,
            Request::Audit {
                id,
                before: None,
                limit: PAUSE_CAUSE_EVENTS,
            }
        );
        assert!(state.pending.unwrap().1.background_read());
        assert_eq!(header(&state).as_deref(), Some("Paused · Next: —"));
        // An edit since doesn't hide the pause before it.
        received(
            &mut state,
            sequence,
            Ok(Response::Audit(LifecyclePage {
                events: vec![
                    event(3, LifecycleCause::Edited, false, 300),
                    event(2, LifecycleCause::ProjectClosed, false, 200),
                    event(1, LifecycleCause::Enabled, true, 100),
                ],
                next: None,
                earlier_events_unavailable: false,
            })),
        );
        assert!(state.pending.is_none(), "read once");
        assert_eq!(
            header(&state).as_deref(),
            Some("Paused · project closed · Next: —")
        );
        assert!(
            state.lifecycle.is_none(),
            "the Lifecycle list stays as the user left it"
        );
        assert!(
            state.read_pause_cause().is_none(),
            "a poll that finds the same pause doesn't read it again"
        );

        // Paused again since: the new pause is read.
        state.selected.as_mut().unwrap().updated_ms = 400;
        assert_eq!(header(&state).as_deref(), Some("Paused · Next: —"));
        let Some(Effect::Request { sequence, .. }) = state.read_pause_cause() else {
            panic!("the new pause is read");
        };
        received(
            &mut state,
            sequence,
            Ok(Response::Audit(LifecyclePage {
                events: vec![
                    event(5, LifecycleCause::RunInterrupted, false, 400),
                    event(4, LifecycleCause::Enabled, true, 350),
                ],
                next: None,
                earlier_events_unavailable: false,
            })),
        );
        assert_eq!(
            header(&state).as_deref(),
            Some("Paused · run interrupted · Next: —")
        );

        // A pause the user made needs no reason given, and Lifecycle
        // receipts the user loaded that reach it are read from directly.
        state.selected.as_mut().unwrap().updated_ms = 500;
        state.lifecycle = Some(LifecyclePage {
            events: vec![
                event(7, LifecycleCause::Disabled, false, 500),
                event(6, LifecycleCause::ProjectClosed, false, 450),
            ],
            next: None,
            earlier_events_unavailable: false,
        });
        assert_eq!(header(&state).as_deref(), Some("Paused · Next: —"));
        assert!(state.read_pause_cause().is_none(), "already loaded");

        // A read that fails leaves the header as it was, and isn't repeated
        // for the same pause.
        let mut state = State {
            rows: vec![automation.summary(None)],
            list_status: ListStatus::Loaded,
            ..Default::default()
        };
        let Some(Effect::Request { sequence, .. }) = open(&mut state) else {
            panic!("why it is paused is read");
        };
        assert!(received(&mut state, sequence, Err("unavailable".into())).is_none());
        assert!(state.pending.is_none());
        assert!(
            state.error.is_none(),
            "a reason it couldn't give is no error"
        );
        assert_eq!(header(&state).as_deref(), Some("Paused · Next: —"));
        assert!(state.read_pause_cause().is_none());
    }

    /// The last pause since the automation was enabled names the system's
    /// cause, past edits; the user's own pause or creation names none.
    #[test]
    fn the_system_pause_is_the_last_since_it_was_enabled() {
        use crate::automations::{LifecycleCause as Cause, LifecycleEvent};
        let id = Uuid::new_v4();
        let events = |causes: &[(Cause, bool)]| -> Vec<LifecycleEvent> {
            causes
                .iter()
                .enumerate()
                .map(|(index, (cause, enabled))| LifecycleEvent {
                    sequence: (causes.len() - index) as u64,
                    automation: id,
                    revision: 1,
                    occurred_ms: 100,
                    cause: *cause,
                    actor: cause.actor(),
                    enabled: *enabled,
                    blocked: false,
                    firing: None,
                })
                .collect()
        };
        for cause in [
            Cause::ProjectClosed,
            Cause::ProjectUnavailable,
            Cause::StartPaused,
            Cause::PrecheckPaused,
            Cause::PrecheckInterrupted,
            Cause::RunInterrupted,
            Cause::ReleaseBlocked,
        ] {
            assert!(cause.pause_reason().is_some(), "{cause:?}");
            assert_eq!(
                system_pause(&events(&[
                    (Cause::ReleaseRecovered, false),
                    (Cause::Edited, false),
                    (cause, false),
                    (Cause::Enabled, true),
                ])),
                Some(cause)
            );
        }
        for user in [Cause::Disabled, Cause::Created] {
            assert_eq!(
                system_pause(&events(&[(user, false), (Cause::ProjectClosed, false)])),
                None,
                "{user:?}"
            );
        }
        assert_eq!(
            system_pause(&events(&[
                (Cause::Edited, false),
                (Cause::Enabled, true),
                (Cause::ProjectClosed, false),
            ])),
            None,
            "enabled since"
        );
        assert_eq!(system_pause(&[]), None);
    }

    #[test]
    fn automation_lifecycle_pages_are_read_only_bounded_and_deduplicated() {
        use crate::automations::{LifecycleActor, LifecycleCause, LifecycleEvent, LifecyclePage};
        let automation = automation();
        let id = automation.id;
        let mut state = State {
            selected: Some(automation),
            ..Default::default()
        };
        let event = |sequence| LifecycleEvent {
            sequence,
            automation: id,
            revision: sequence,
            occurred_ms: 100,
            cause: LifecycleCause::Disabled,
            actor: LifecycleActor::UserManagement,
            enabled: false,
            blocked: false,
            firing: None,
        };
        let Some(Effect::Request { sequence, request }) = state.update(Action::Lifecycle) else {
            panic!("audit request");
        };
        assert_eq!(
            request,
            Request::Audit {
                id,
                before: None,
                limit: PAGE
            }
        );
        state.update(Action::Received {
            sequence,
            result: std::sync::Arc::new(Ok(Response::Audit(LifecyclePage {
                events: vec![event(3), event(2)],
                next: Some(2),
                earlier_events_unavailable: false,
            }))),
        });
        let Some(Effect::Request { sequence, request }) = state.update(Action::MoreLifecycle)
        else {
            panic!("older audit request");
        };
        assert_eq!(
            request,
            Request::Audit {
                id,
                before: Some(2),
                limit: PAGE
            }
        );
        state.update(Action::Received {
            sequence,
            result: std::sync::Arc::new(Ok(Response::Audit(LifecyclePage {
                events: vec![event(2), event(1)],
                next: None,
                earlier_events_unavailable: true,
            }))),
        });
        let page = state.lifecycle.as_ref().unwrap();
        assert_eq!(
            page.events
                .iter()
                .map(|event| event.sequence)
                .collect::<Vec<_>>(),
            vec![3, 2, 1]
        );
        assert!(page.earlier_events_unavailable);
        assert!(state.update(Action::MoreLifecycle).is_none());
        assert!(
            state.history.is_empty(),
            "lifecycle does not fabricate execution outcomes"
        );
    }

    /// Answers one poll of `state` the way the daemon would, from these
    /// runs, receipts and list, and returns the requests it made.
    fn answer_poll(
        state: &mut State,
        selected: &Automation,
        runs: &[Firing],
        receipts: &[crate::automations::LifecycleEvent],
        list: Option<&[Summary]>,
    ) -> Vec<Request> {
        use crate::automations::LifecyclePage;
        let mut effect = state.update(Action::Tick);
        let mut requests = Vec::new();
        while let Some(Effect::Request { sequence, request }) = effect {
            requests.push(request.clone());
            let response = match request {
                Request::Show { id }
                    if list.is_none_or(|list| list.iter().any(|row| row.id == id)) =>
                {
                    Ok(Response::Automation(Box::new(selected.clone())))
                }
                Request::Show { .. } => Err("No such automation".to_owned()),
                Request::History { before, .. } => {
                    let older = runs
                        .iter()
                        .filter(|firing| {
                            before.as_ref().is_none_or(|before| {
                                history_key(firing) < (before.created_ms, before.id)
                            })
                        })
                        .cloned()
                        .collect::<Vec<_>>();
                    let more = older.len() > PAGE;
                    Ok(Response::History(history_page(
                        older.into_iter().take(PAGE).collect(),
                        more,
                    )))
                }
                Request::Audit { before: None, .. } => Ok(Response::Audit(LifecyclePage {
                    events: receipts.to_vec(),
                    next: receipts.last().map(|event| event.sequence),
                    earlier_events_unavailable: false,
                })),
                Request::List { after: None, .. } => {
                    Ok(Response::Listed(list.expect("the list is read").to_vec()))
                }
                other => panic!("unexpected poll read {other:?}"),
            };
            effect = state.update(Action::Received {
                sequence,
                result: std::sync::Arc::new(response),
            });
        }
        requests
    }

    #[test]
    fn shown_lifecycle_receipts_stay_current_until_hidden() {
        use crate::automations::{
            FiringState, LifecycleActor, LifecycleCause, LifecycleEvent, LifecyclePage,
            SkippedOccurrences,
        };
        let selected = automation();
        let id = selected.id;
        let event = |sequence| LifecycleEvent {
            sequence,
            automation: id,
            revision: sequence,
            occurred_ms: 100 * sequence,
            cause: LifecycleCause::Disabled,
            actor: LifecycleActor::UserManagement,
            enabled: false,
            blocked: false,
            firing: None,
        };
        // More than a page of runs, the oldest a group of skipped occurrences
        // the poll keeps reading below the newest page.
        let mut runs = (0..=PAGE as u64)
            .rev()
            .map(|i| {
                let mut firing = history_firing(1000 + i, FiringState::Succeeded);
                firing.automation = id;
                firing
            })
            .collect::<Vec<_>>();
        runs.last_mut().unwrap().state = FiringState::Skipped;
        runs.last_mut().unwrap().skipped_occurrences = Some(SkippedOccurrences {
            count: 2,
            first_occurrence_ms: 1000,
            last_occurrence_ms: 1000,
        });
        let list = [selected.summary(None)];
        let mut state = State {
            selected: Some(selected.clone()),
            rows: list.to_vec(),
            list_status: ListStatus::Loaded,
            history: runs.clone(),
            history_status: HistoryStatus::Loaded,
            ..Default::default()
        };
        let Some(Effect::Request { sequence, .. }) = state.update(Action::Lifecycle) else {
            panic!("showing the receipts reads them");
        };
        state.update(Action::Received {
            sequence,
            result: std::sync::Arc::new(Ok(Response::Audit(LifecyclePage {
                events: vec![event(3), event(2)],
                next: Some(2),
                earlier_events_unavailable: false,
            }))),
        });
        let requests = answer_poll(
            &mut state,
            &selected,
            &runs,
            &[event(5), event(4), event(3)],
            Some(&list),
        );
        assert!(
            requests.iter().any(|request| matches!(
                request,
                Request::History {
                    before: Some(_),
                    ..
                }
            )),
            "the poll reads below the newest page: {requests:?}"
        );
        assert!(
            matches!(
                requests.as_slice(),
                [
                    ..,
                    Request::Audit { before: None, .. },
                    Request::List { .. }
                ]
            ),
            "and still reads the receipts, then the list beside: {requests:?}"
        );
        let page = state.lifecycle.as_ref().unwrap();
        assert_eq!(
            page.events
                .iter()
                .map(|event| event.sequence)
                .collect::<Vec<_>>(),
            vec![5, 4, 3, 2],
            "a new receipt joins the top; older ones read stay"
        );
        assert_eq!(page.next, Some(2), "older receipts go on where they did");
        Outline::of(&state, 900.0, 4000.0).last("Hide lifecycle receipts");

        assert!(
            state.update(Action::Lifecycle).is_none(),
            "hiding reads nothing"
        );
        let requests = answer_poll(&mut state, &selected, &runs, &[event(6)], Some(&list));
        assert!(
            !requests
                .iter()
                .any(|request| matches!(request, Request::Audit { .. })),
            "hidden receipts aren't polled: {requests:?}"
        );
        Outline::of(&state, 900.0, 4000.0).last("Show lifecycle receipts");
    }

    #[test]
    fn the_list_beside_an_open_automation_follows_changes_and_its_removal() {
        let selected = automation();
        let mut other = automation();
        other.id = Uuid::from_u128(selected.id.as_u128().wrapping_add(1));
        other.definition.name = "Added elsewhere".into();
        let mut state = State {
            selected: Some(selected.clone()),
            rows: vec![selected.summary(None)],
            list_status: ListStatus::Loaded,
            history_status: HistoryStatus::Loaded,
            ..Default::default()
        };
        let list = [selected.summary(None), other.summary(None)];
        answer_poll(&mut state, &selected, &[], &[], Some(&list));
        assert_eq!(
            state.rows.iter().map(|row| row.id).collect::<Vec<_>>(),
            [selected.id, other.id],
            "an automation added elsewhere joins the list beside the open one"
        );
        assert_eq!(
            state.selected.as_ref().map(|open| open.id),
            Some(selected.id)
        );

        // Removed elsewhere: its read fails, and the list says why.
        let list = [other.summary(None)];
        answer_poll(&mut state, &selected, &[], &[], Some(&list));
        assert!(state.selected.is_none(), "the removed automation closes");
        assert_eq!(
            state.rows.iter().map(|row| row.id).collect::<Vec<_>>(),
            [other.id]
        );
        assert!(
            state.error.is_none(),
            "its failed read is explained, not shown"
        );
        assert_eq!(
            state.notice.as_deref(),
            Some(
                format!(
                    "\u{201c}{}\u{201d} was removed. Past runs remain in history.",
                    selected.definition.name
                )
                .as_str()
            )
        );
    }

    #[test]
    fn a_pane_left_open_keeps_a_bounded_history() {
        use crate::automations::{FiringState, HISTORY_RETAINED_ROWS};
        // Past the retained rows only when the person paged further in.
        for paged in [HISTORY_RETAINED_ROWS, HISTORY_RETAINED_ROWS + PAGE] {
            let loaded = (0..paged as u64)
                .rev()
                .map(|i| history_firing(10_000 + i, FiringState::Succeeded))
                .collect::<Vec<_>>();
            let mut state = State {
                all_history: true,
                history: loaded.clone(),
                history_next: Some(history_cursor(history_key(loaded.last().unwrap()))),
                history_status: HistoryStatus::Loaded,
                ..Default::default()
            };
            let new = (0..10)
                .rev()
                .map(|i| history_firing(20_000 + i, FiringState::Succeeded))
                .collect::<Vec<_>>();
            let page = new
                .iter()
                .chain(&loaded[..PAGE - 10])
                .cloned()
                .collect::<Vec<_>>();
            let Some(Effect::Request { sequence, .. }) = state.update(Action::Tick) else {
                panic!("history poll expected");
            };
            state.update(Action::Received {
                sequence,
                result: std::sync::Arc::new(Ok(Response::History(history_page(page, true)))),
            });
            assert_eq!(
                state.history.len(),
                paged,
                "new runs push the oldest out, and runs paged in stay"
            );
            assert_eq!(state.history[0].id, new[0].id);
            let last = state.history.last().unwrap();
            assert_eq!(
                state.history_next,
                Some(history_cursor(history_key(last))),
                "\"Older runs\" goes on from the last run kept"
            );
        }
    }

    #[test]
    fn opening_an_automation_mid_poll_reads_no_list() {
        let selected = automation();
        let mut other = automation();
        other.id = Uuid::from_u128(selected.id.as_u128().wrapping_add(1));
        let mut state = State {
            selected: Some(selected.clone()),
            rows: vec![selected.summary(None), other.summary(None)],
            list_status: ListStatus::Loaded,
            history_status: HistoryStatus::Loaded,
            ..Default::default()
        };
        assert!(matches!(
            state.update(Action::Tick),
            Some(Effect::Request {
                request: Request::Show { .. },
                ..
            })
        ));
        let mut effect = state.update(Action::Select(other.id));
        let mut requests = Vec::new();
        while let Some(Effect::Request { sequence, request }) = effect {
            requests.push(request.clone());
            let response = match request {
                Request::Show { .. } => Ok(Response::Automation(Box::new(other.clone()))),
                Request::History { .. } => Ok(Response::History(history_page(vec![], false))),
                Request::Audit { .. } => Ok(Response::Audit(crate::automations::LifecyclePage {
                    events: vec![],
                    next: None,
                    earlier_events_unavailable: false,
                })),
                Request::PromptDecisions { .. } => Ok(Response::PromptDecisions(vec![])),
                other => panic!("unexpected read {other:?}"),
            };
            effect = state.update(Action::Received {
                sequence,
                result: std::sync::Arc::new(response),
            });
        }
        assert!(
            matches!(requests.first(), Some(Request::Show { id }) if *id == other.id),
            "the choice is read: {requests:?}"
        );
        assert!(
            !requests
                .iter()
                .any(|request| matches!(request, Request::List { .. })),
            "the interrupted poll's list read isn't owed to the person's choice: {requests:?}"
        );
    }

    #[test]
    fn automation_lifecycle_create_receipt_retires_the_previous_selection_audit() {
        use crate::automations::LifecyclePage;
        let mut first = automation();
        first.id = Uuid::new_v4();
        let mut created = first.clone();
        created.id = Uuid::new_v4();
        let mut state = State {
            selected: Some(first),
            lifecycle: Some(LifecyclePage {
                events: vec![],
                next: None,
                earlier_events_unavailable: true,
            }),
            ..Default::default()
        };
        state.update(Action::New);
        assert!(state.has_draft());
        // Exercise the same saved-create callback as Action::Save. Definition
        // editing/validation has its own tests; attribution belongs to this reducer.
        let Some(Effect::Request { sequence, .. }) = state.request(
            Pending::Save,
            Request::Create {
                definition: created.definition.clone(),
            },
        ) else {
            panic!("create request");
        };
        state.update(Action::Received {
            sequence,
            result: std::sync::Arc::new(Ok(Response::Automation(Box::new(created.clone())))),
        });
        assert_eq!(state.selected.as_ref().unwrap().id, created.id);
        assert!(
            state.lifecycle.is_none(),
            "the new definition must never inherit another audit"
        );
    }

    #[test]
    fn automation_lifecycle_old_context_and_wrong_automation_receipts_are_refused() {
        use crate::automations::{LifecycleActor, LifecycleCause, LifecycleEvent, LifecyclePage};
        let selected = automation();
        let id = selected.id;
        let mut state = State {
            selected: Some(selected),
            ..Default::default()
        };
        let Some(Effect::Request { sequence, .. }) = state.update(Action::Lifecycle) else {
            panic!("audit request");
        };
        let bad = LifecyclePage {
            events: vec![LifecycleEvent {
                sequence: 1,
                automation: Uuid::new_v4(),
                revision: 1,
                occurred_ms: 100,
                cause: LifecycleCause::Created,
                actor: LifecycleActor::UserManagement,
                enabled: false,
                blocked: false,
                firing: None,
            }],
            next: None,
            earlier_events_unavailable: false,
        };
        state.update(Action::Received {
            sequence,
            result: std::sync::Arc::new(Ok(Response::Audit(bad))),
        });
        assert!(state.lifecycle.is_none());
        assert_eq!(state.selected.as_ref().unwrap().id, id);
        let other = Uuid::new_v4();
        assert!(
            matches!(state.update(Action::Select(other)), Some(Effect::Request { request: Request::Show { id }, .. }) if id == other)
        );
        state.update(Action::Received {
            sequence,
            result: std::sync::Arc::new(Ok(Response::Audit(LifecyclePage {
                events: vec![],
                next: None,
                earlier_events_unavailable: false,
            }))),
        });
        assert!(state.lifecycle.is_none());
    }
    fn list_refresh_rows(count: usize) -> Vec<Summary> {
        (1..=count)
            .map(|index| {
                let mut value = automation();
                value.id = Uuid::from_u128(index as u128 * 2);
                value.definition.name = format!("Job {index:04}");
                value.enabled = true;
                value.summary(Some(crate::automations::FiringState::Running))
            })
            .collect()
    }

    fn receive_list(state: &mut State, sequence: u64, rows: Vec<Summary>) {
        assert!(
            state
                .update(Action::Received {
                    sequence,
                    result: std::sync::Arc::new(Ok(Response::Listed(rows))),
                })
                .is_none()
        );
    }

    #[test]
    fn loaded_automation_pages_refresh_outcomes_without_moving_native_search_or_pagination() {
        use cosmic::iced::advanced::widget::{Operation, operation};
        use cosmic::iced::runtime::{UserInterface, user_interface::Cache};
        use cosmic::iced::{Event, Point, Rectangle, Size, keyboard, mouse};
        type Ui<'a> = UserInterface<'a, Action, cosmic::Theme, cosmic::Renderer>;
        fn frame<'a>(state: &'a State, cache: Cache, renderer: &mut cosmic::Renderer) -> Ui<'a> {
            let mut ui =
                UserInterface::build(state.view(), Size::new(900.0, 700.0), cache, renderer);
            ui.draw(
                renderer,
                &cosmic::theme::active(),
                &cosmic::iced::advanced::renderer::Style::default(),
                mouse::Cursor::Unavailable,
            );
            ui
        }
        fn bounds(ui: &Ui<'_>, name: &str) -> Rectangle {
            let nodes = ui.a11y_nodes(mouse::Cursor::Unavailable);
            let rect = nodes
                .root()
                .iter()
                .chain(nodes.children())
                .find(|node| node.node().label() == Some(name))
                .unwrap_or_else(|| panic!("mounted {name}"))
                .node()
                .bounds()
                .unwrap();
            Rectangle::new(
                Point::new(rect.x0 as f32, rect.y0 as f32),
                Size::new((rect.x1 - rect.x0) as f32, (rect.y1 - rect.y0) as f32),
            )
        }
        #[derive(Default)]
        struct Search(Option<widget::Id>);
        impl Operation for Search {
            fn traverse(&mut self, visit: &mut dyn FnMut(&mut dyn Operation)) {
                visit(self);
            }
            fn text_input(
                &mut self,
                id: Option<&widget::Id>,
                _: Rectangle,
                _: &mut dyn operation::TextInput,
            ) {
                assert!(self.0.is_none(), "one mounted list search");
                self.0 = id.cloned();
            }
        }

        let rows = list_refresh_rows(PAGE + 1);
        let ids = rows.iter().map(|row| row.id).collect::<Vec<_>>();
        let mut state = State::default();
        let Some(Effect::Request { sequence, .. }) = state.update(Action::Refresh) else {
            panic!()
        };
        receive_list(&mut state, sequence, rows[..PAGE].to_vec());
        state.update(Action::Search("Job 0001".into()));
        // Filtering leaves the real More control in this viewport, without
        // faking an offscreen click or changing the loaded-row budget.
        let mut renderer = crate::ui_controls::accessibility_probe::headless_renderer();
        let mut ui = frame(&state, Cache::new(), &mut renderer);
        let point = bounds(&ui, "Load more automations").center();
        assert!(Rectangle::with_size(Size::new(900.0, 700.0)).contains(point));
        let mut messages = Vec::new();
        let _ = ui.update(
            &[
                Event::Mouse(mouse::Event::CursorMoved { position: point }),
                Event::Mouse(mouse::Event::ButtonPressed(mouse::Button::Left)),
                Event::Mouse(mouse::Event::ButtonReleased(mouse::Button::Left)),
            ],
            mouse::Cursor::Available(point),
            &mut renderer,
            &mut cosmic::iced::advanced::clipboard::Null,
            &mut messages,
        );
        assert!(
            matches!(messages.as_slice(), [Action::More]),
            "{messages:?}"
        );
        let cache = ui.into_cache();
        let Some(Effect::Request { sequence, request }) = state.update(messages.remove(0)) else {
            panic!()
        };
        assert_eq!(
            request,
            Request::List {
                after: Some(rows[PAGE - 1].id),
                limit: PAGE
            }
        );
        receive_list(&mut state, sequence, vec![rows[PAGE].clone()]);
        let manual_after = state.after;
        assert!(!state.more);
        let mut ui = frame(&state, cache, &mut renderer);
        let search_bounds = bounds(&ui, "Filter automations");
        let mut search = Search::default();
        ui.operate(&renderer, &mut search);
        let search_id = search.0.unwrap();
        ui.operate(
            &renderer,
            &mut operation::focusable::focus::<()>(search_id.clone()),
        );
        ui.operate(
            &renderer,
            &mut operation::text_input::select_all::<()>(search_id),
        );
        let cache = ui.into_cache();

        let old_firing = Uuid::from_u128(9000);
        state.last_firings.insert(rows[0].id, (1, old_firing));
        let Some(Effect::Request { sequence, request }) = state.update(Action::Tick) else {
            panic!("a loaded second page must not stop status refresh");
        };
        assert_eq!(
            request,
            Request::List {
                after: None,
                limit: PAGE
            }
        );
        let mut first = rows[..PAGE].to_vec();
        first[0].enabled = false;
        first[0].blocked = Some("Fixture cleanup needs inspection".into());
        first[0].last_state = Some(crate::automations::FiringState::Failed);
        receive_list(&mut state, sequence, first.clone());
        assert!(
            state.read_owed(),
            "the loaded rows past the first page are read next"
        );
        assert!(!state.rows[0].enabled);
        assert_eq!(
            state.rows[0].last_state,
            Some(crate::automations::FiringState::Failed)
        );
        assert!(!state.last_firings.contains_key(&rows[0].id));
        let mut old_detail = history_firing(1, crate::automations::FiringState::Running);
        old_detail.id = old_firing;
        old_detail.automation = rows[0].id;
        state.refresh_last_outcome(&old_detail, false);
        assert_eq!(
            state.rows[0].last_state,
            Some(crate::automations::FiringState::Failed)
        );
        let outline = Outline::of(&state, 900.0, 700.0);
        outline.text("Last: Failed");
        outline.text("Fixture cleanup needs inspection");
        let ui = frame(&state, cache, &mut renderer);
        assert_eq!(bounds(&ui, "Filter automations"), search_bounds);
        let cache = ui.into_cache();

        let Some(Effect::Request { sequence, request }) = state.update(Action::Tick) else {
            panic!()
        };
        assert_eq!(
            request,
            Request::List {
                after: Some(rows[PAGE - 1].id),
                limit: PAGE
            }
        );
        let mut last = rows[PAGE].clone();
        last.last_state = Some(crate::automations::FiringState::Succeeded);
        // Every page is loaded, so an automation added after them joins
        // the list where the reader would find it.
        let beyond = list_refresh_rows(PAGE + 2).pop().unwrap();
        receive_list(&mut state, sequence, vec![last, beyond.clone()]);
        assert!(state.loaded_list_refresh.is_none());
        assert!(!state.read_owed(), "every loaded row was read");
        assert_eq!(
            state.rows[PAGE].last_state,
            Some(crate::automations::FiringState::Succeeded)
        );
        assert_eq!(state.rows.last().map(|row| row.id), Some(beyond.id));
        let Some(Effect::Request { sequence, request }) = state.update(Action::Tick) else {
            panic!()
        };
        assert_eq!(
            request,
            Request::List {
                after: None,
                limit: PAGE
            },
            "completed passes wrap"
        );
        // One automation deleted and another added in its range: the list
        // shows both changes in place.
        let mut unknown = first[1].clone();
        unknown.id = Uuid::from_u128(3);
        first[1] = unknown;
        receive_list(&mut state, sequence, first);
        let mut expected = ids.clone();
        expected[1] = Uuid::from_u128(3);
        expected.push(beyond.id);
        assert_eq!(
            state.rows.iter().map(|row| row.id).collect::<Vec<_>>(),
            expected
        );
        assert_eq!(state.after, manual_after);
        assert!(!state.more);
        assert!(state.selected.is_none() && state.draft.is_none() && state.run.is_none());
        let mut ui = frame(&state, cache, &mut renderer);
        assert_eq!(bounds(&ui, "Filter automations"), search_bounds);
        let mut messages = Vec::new();
        let _ = ui.update(
            &[Event::Keyboard(keyboard::Event::KeyPressed {
                key: keyboard::Key::Character("z".into()),
                modified_key: keyboard::Key::Character("z".into()),
                physical_key: keyboard::key::Physical::Code(keyboard::key::Code::KeyZ),
                location: keyboard::Location::Standard,
                modifiers: keyboard::Modifiers::empty(),
                text: Some("z".into()),
                repeat: false,
            })],
            mouse::Cursor::Unavailable,
            &mut renderer,
            &mut cosmic::iced::advanced::clipboard::Null,
            &mut messages,
        );
        assert!(
            matches!(messages.as_slice(), [Action::Search(value)] if value == "z"),
            "search focus and selection survived every cached reply: {messages:?}"
        );
        let _ = ui.into_cache();
        state.update(messages.remove(0));
        state.update(Action::Search("Job 0051".into()));
        Outline::of(&state, 900.0, 700.0).text("Last: Succeeded");
        let Some(Effect::Request { sequence, .. }) = state.update(Action::Refresh) else {
            panic!()
        };
        receive_list(&mut state, sequence, rows[..PAGE].to_vec());
        assert_eq!(state.rows, rows[..PAGE]);
        assert_eq!(state.after, Some(rows[PAGE - 1].id));
        assert!(state.more);

        // Adding an earlier row's warning must not move a later button's
        // native focused state to its neighbour in the retained widget tree.
        let mut state = State::default();
        let Some(Effect::Request { sequence, .. }) = state.update(Action::Refresh) else {
            panic!()
        };
        receive_list(&mut state, sequence, rows[..PAGE].to_vec());
        let Some(Effect::Request { sequence, .. }) = state.update(Action::More) else {
            panic!()
        };
        receive_list(&mut state, sequence, rows[PAGE..].to_vec());
        state.update(Action::Search("Job 000".into()));
        let mut ui = frame(&state, Cache::new(), &mut renderer);
        let third = bounds(&ui, "Select automation Job 0003");
        assert!(Rectangle::with_size(Size::new(900.0, 700.0)).contains(third.center()));
        struct ButtonAt {
            bounds: Rectangle,
            id: Option<widget::Id>,
        }
        impl Operation for ButtonAt {
            fn traverse(&mut self, visit: &mut dyn FnMut(&mut dyn Operation)) {
                visit(self);
            }
            fn focusable(
                &mut self,
                id: Option<&widget::Id>,
                bounds: Rectangle,
                _: &mut dyn operation::Focusable,
            ) {
                if bounds == self.bounds {
                    assert!(self.id.is_none(), "one native row target");
                    self.id = id.cloned();
                }
            }
        }
        let mut target = ButtonAt {
            bounds: third,
            id: None,
        };
        ui.operate(&renderer, &mut target);
        ui.operate(
            &renderer,
            &mut operation::focusable::focus::<()>(target.id.expect("actual third row button")),
        );
        let cache = ui.into_cache();
        let Some(Effect::Request { sequence, .. }) = state.update(Action::Tick) else {
            panic!()
        };
        let mut changed = rows[..PAGE].to_vec();
        changed[0].blocked = Some("Earlier row now needs inspection".into());
        receive_list(&mut state, sequence, changed);
        let mut ui = frame(&state, cache, &mut renderer);
        assert!(bounds(&ui, "Select automation Job 0003").y > third.y);
        let mut messages = Vec::new();
        let _ = ui.update(
            &[Event::Keyboard(keyboard::Event::KeyPressed {
                key: keyboard::Key::Named(keyboard::key::Named::Enter),
                modified_key: keyboard::Key::Named(keyboard::key::Named::Enter),
                physical_key: keyboard::key::Physical::Code(keyboard::key::Code::Enter),
                location: keyboard::Location::Standard,
                modifiers: keyboard::Modifiers::empty(),
                text: None,
                repeat: false,
            })],
            mouse::Cursor::Unavailable,
            &mut renderer,
            &mut cosmic::iced::advanced::clipboard::Null,
            &mut messages,
        );
        assert!(
            matches!(messages.as_slice(), [Action::Select(id)] if *id == rows[2].id),
            "the original third row retains focus through an earlier warning: {messages:?}"
        );
        let _ = ui.into_cache();
        assert!(
            matches!(state.update(messages.remove(0)), Some(Effect::Request { request: Request::Show { id }, .. }) if id == rows[2].id)
        );

        // A rename may remove an earlier row from an unchanged search. The
        // held native press must not transfer to another UUID in its slot.
        let mut state = State::default();
        let Some(Effect::Request { sequence, .. }) = state.update(Action::Refresh) else {
            panic!()
        };
        receive_list(&mut state, sequence, rows[..PAGE].to_vec());
        let Some(Effect::Request { sequence, .. }) = state.update(Action::More) else {
            panic!()
        };
        receive_list(&mut state, sequence, rows[PAGE..].to_vec());
        state.update(Action::Search("Job 000".into()));
        let mut ui = frame(&state, Cache::new(), &mut renderer);
        let point = bounds(&ui, "Select automation Job 0003").center();
        let mut messages = Vec::new();
        let _ = ui.update(
            &[
                Event::Mouse(mouse::Event::CursorMoved { position: point }),
                Event::Mouse(mouse::Event::ButtonPressed(mouse::Button::Left)),
            ],
            mouse::Cursor::Available(point),
            &mut renderer,
            &mut cosmic::iced::advanced::clipboard::Null,
            &mut messages,
        );
        assert!(
            messages.is_empty(),
            "a held row press has not selected yet: {messages:?}"
        );
        let cache = ui.into_cache();
        let Some(Effect::Request { sequence, .. }) = state.update(Action::Tick) else {
            panic!()
        };
        let mut changed = rows[..PAGE].to_vec();
        changed[0].name = "Renamed outside current search".into();
        receive_list(&mut state, sequence, changed);
        let mut ui = frame(&state, cache, &mut renderer);
        let replacement = bounds(&ui, "Select automation Job 0004").center();
        assert_eq!(
            replacement, point,
            "the old held slot now belongs to another UUID"
        );
        let _ = ui.update(
            &[
                Event::Mouse(mouse::Event::CursorMoved {
                    position: replacement,
                }),
                Event::Mouse(mouse::Event::ButtonReleased(mouse::Button::Left)),
            ],
            mouse::Cursor::Available(replacement),
            &mut renderer,
            &mut cosmic::iced::advanced::clipboard::Null,
            &mut messages,
        );
        assert!(
            messages.is_empty(),
            "a filtered replacement cannot inherit the old row press: {messages:?}"
        );
        let point = bounds(&ui, "Select automation Job 0003").center();
        let _ = ui.update(
            &[
                Event::Mouse(mouse::Event::CursorMoved { position: point }),
                Event::Mouse(mouse::Event::ButtonPressed(mouse::Button::Left)),
                Event::Mouse(mouse::Event::ButtonReleased(mouse::Button::Left)),
            ],
            mouse::Cursor::Available(point),
            &mut renderer,
            &mut cosmic::iced::advanced::clipboard::Null,
            &mut messages,
        );
        assert!(
            matches!(messages.as_slice(), [Action::Select(id)] if *id == rows[2].id),
            "a fresh press still selects the actual current UUID: {messages:?}"
        );
        let _ = ui.into_cache();
        assert!(
            matches!(state.update(messages.remove(0)), Some(Effect::Request { request: Request::Show { id }, .. }) if id == rows[2].id)
        );
    }

    /// Beside an open automation, the rest of a long list is read page by
    /// page without reading the automation again, and a change told
    /// meanwhile is read from the top once the pages are done.
    #[test]
    fn a_long_list_beside_an_open_automation_reads_its_pages_by_themselves() {
        let rows = list_refresh_rows(PAGE * 2);
        let mut state = State::default();
        let Some(Effect::Request { sequence, .. }) = state.update(Action::Refresh) else {
            panic!()
        };
        receive_list(&mut state, sequence, rows[..PAGE].to_vec());
        let Some(Effect::Request { sequence, .. }) = state.update(Action::More) else {
            panic!()
        };
        receive_list(&mut state, sequence, rows[PAGE..].to_vec());
        let mut open = automation();
        open.id = rows[0].id;
        state.selected = Some(open);
        state.list_owed = true;
        let Some(Effect::Request {
            sequence,
            request: Request::List { after: None, .. },
        }) = state.read_list_beside()
        else {
            panic!("the list beside it is read from the top");
        };
        receive_list(&mut state, sequence, rows[..PAGE].to_vec());
        assert!(state.read_owed(), "its second page is owed");
        let Some(Effect::Request { sequence, request }) = state.update(Action::Tick) else {
            panic!()
        };
        assert_eq!(
            request,
            Request::List {
                after: Some(rows[PAGE - 1].id),
                limit: PAGE
            },
            "not the open automation again"
        );
        // Told of a change while the last page is read.
        state.told_changed();
        receive_list(&mut state, sequence, rows[PAGE..].to_vec());
        assert!(state.read_owed());
        assert!(matches!(
            state.update(Action::Tick),
            Some(Effect::Request {
                request: Request::Show { .. },
                ..
            })
        ));
    }

    #[test]
    fn paginated_list_refresh_rejects_bad_pages_and_yields_to_foreground_intent() {
        use crate::automations::HistoryPage;

        fn loaded() -> (State, Vec<Summary>) {
            let rows = list_refresh_rows(PAGE * 2);
            let mut state = State::default();
            let Some(Effect::Request { sequence, .. }) = state.update(Action::Refresh) else {
                panic!()
            };
            receive_list(&mut state, sequence, rows[..PAGE].to_vec());
            let Some(Effect::Request { sequence, .. }) = state.update(Action::More) else {
                panic!()
            };
            receive_list(&mut state, sequence, rows[PAGE..].to_vec());
            (state, rows)
        }
        for bad in [
            "duplicate",
            "reversed",
            "oversized",
            "before",
            "wrong response",
            "error",
        ] {
            let (mut state, rows) = loaded();
            let Some(Effect::Request { sequence, .. }) = state.update(Action::Tick) else {
                panic!()
            };
            receive_list(&mut state, sequence, rows[..PAGE].to_vec());
            let cursor = state
                .loaded_list_refresh
                .map(|value| (value.after, value.through));
            let manual = (state.after, state.more);
            let Some(Effect::Request { sequence, .. }) = state.update(Action::Tick) else {
                panic!()
            };
            let mut changed = rows[PAGE].clone();
            changed.enabled = false;
            let result = match bad {
                "duplicate" => Ok(Response::Listed(vec![changed.clone(), changed])),
                "reversed" => Ok(Response::Listed(vec![rows[PAGE + 1].clone(), changed])),
                "oversized" => Ok(Response::Listed(
                    list_refresh_rows(PAGE * 2 + 1)[PAGE..].to_vec(),
                )),
                "before" => Ok(Response::Listed(vec![rows[0].clone()])),
                "wrong response" => Ok(Response::Automation(Box::new(automation()))),
                _ => Err("Fixture list read failed".into()),
            };
            state.update(Action::Received {
                sequence,
                result: std::sync::Arc::new(result),
            });
            assert_eq!(
                state.rows, rows,
                "{bad} may not partly update a valid prefix"
            );
            assert_eq!((state.after, state.more), manual);
            assert_eq!(
                state
                    .loaded_list_refresh
                    .map(|value| (value.after, value.through)),
                cursor
            );
            assert!(state.selected.is_none() && state.history.is_empty());
            assert!(matches!(state.list_status, ListStatus::Failed(_)));
            assert!(
                matches!(state.update(Action::Tick), Some(Effect::Request { request: Request::List { after: Some(after), limit: PAGE }, .. }) if after == rows[PAGE-1].id)
            );
        }
        for intent in ["search", "more", "refresh", "new", "select"] {
            let (mut state, rows) = loaded();
            let manual = (state.after, state.more);
            let Some(Effect::Request { sequence: old, .. }) = state.update(Action::Tick) else {
                panic!()
            };
            let action = match intent {
                "search" => Action::Search("Job 0099".into()),
                "more" => Action::More,
                "refresh" => Action::Refresh,
                "new" => Action::New,
                _ => Action::Select(rows[0].id),
            };
            let effect = state.update(action);
            let accepted = state.pending.map(|(sequence, _)| sequence);
            let mut stale = rows[..PAGE].to_vec();
            stale[0].enabled = false;
            receive_list(&mut state, old, stale);
            assert_eq!(state.rows, rows, "{intent} retires the old read");
            assert_eq!((state.after, state.more), manual);
            assert_eq!(state.pending.map(|(sequence, _)| sequence), accepted);
            match intent {
                "search" => {
                    assert_eq!(state.search, "Job 0099");
                    assert!(state.pending.is_none());
                }
                "new" => assert!(state.draft.is_some()),
                "more" => assert!(
                    matches!(effect, Some(Effect::Request { request: Request::List { after: Some(after), .. }, .. }) if after == rows.last().unwrap().id)
                ),
                "refresh" => assert!(matches!(
                    effect,
                    Some(Effect::Request {
                        request: Request::List { after: None, .. },
                        ..
                    })
                )),
                _ => {
                    let Some(Effect::Request {
                        sequence,
                        request: Request::Show { id },
                    }) = effect
                    else {
                        panic!()
                    };
                    assert_eq!(id, rows[0].id);
                    let mut selected = automation();
                    selected.id = id;
                    assert!(
                        matches!(state.update(Action::Received { sequence, result: std::sync::Arc::new(Ok(Response::Automation(Box::new(selected)))) }), Some(Effect::Request { request: Request::History { id: Some(actual), .. }, .. }) if actual == id)
                    );
                    assert_eq!(state.selected.as_ref().unwrap().id, id);
                }
            }
        }

        // Save can insert a row outside the foreground UUID prefix. A failed
        // Browse retains it; More appends its real next page after that row.
        // Refresh must use UUID membership, without sorting the reader's slots.
        let (mut state, mut saved) = editing(None, None);
        state.update(Action::CancelEdit);
        let rows = list_refresh_rows(PAGE * 3);
        let Some(Effect::Request { sequence, .. }) = state.update(Action::Browse) else {
            panic!()
        };
        receive_list(&mut state, sequence, rows[..PAGE].to_vec());
        state.update(Action::New);
        state.update(Action::Provider(1));
        state.update(Action::Field(Field::Name, "Saved outlier".into()));
        state.update(Action::Field(Field::Timezone, "UTC".into()));
        state.update(Action::Prompt(text_editor::Action::Edit(
            text_editor::Edit::Insert('x'),
        )));
        let Some(Effect::Request {
            sequence,
            request: Request::Create { definition },
        }) = state.update(Action::Save)
        else {
            panic!("the ordinary new draft issues Create: {:?}", state.error);
        };
        saved.id = Uuid::from_u128(1000);
        saved.definition = definition;
        let Some(Effect::Request {
            sequence: history,
            request: Request::History { id: Some(id), .. },
        }) = state.update(Action::Received {
            sequence,
            result: std::sync::Arc::new(Ok(Response::Automation(Box::new(saved.clone())))),
        })
        else {
            panic!()
        };
        assert_eq!(id, saved.id);
        state.update(Action::Received {
            sequence: history,
            result: std::sync::Arc::new(Ok(Response::History(HistoryPage {
                firings: vec![],
                next: None,
            }))),
        });
        let Some(Effect::Request { sequence, .. }) = state.update(Action::Browse) else {
            panic!()
        };
        state.update(Action::Received {
            sequence,
            result: std::sync::Arc::new(Err("Fixture transient list failure".into())),
        });
        assert!(state.selected.is_none());
        let Some(Effect::Request { sequence, request }) = state.update(Action::More) else {
            panic!()
        };
        assert_eq!(
            request,
            Request::List {
                after: Some(rows[PAGE - 1].id),
                limit: PAGE
            }
        );
        receive_list(&mut state, sequence, rows[PAGE..PAGE * 2].to_vec());
        assert_eq!(state.rows[PAGE].id, saved.id);
        assert!(
            state.rows[PAGE].id > state.rows[PAGE + 1].id,
            "ordinary More leaves a non-sorted display snapshot"
        );
        let ids = state.rows.iter().map(|row| row.id).collect::<Vec<_>>();
        let manual = (state.after, state.more);
        for page in 0..3 {
            let Some(Effect::Request { sequence, request }) = state.update(Action::Tick) else {
                panic!()
            };
            assert_eq!(
                request,
                Request::List {
                    after: (page > 0).then(|| rows[page * PAGE - 1].id),
                    limit: PAGE
                }
            );
            receive_list(
                &mut state,
                sequence,
                rows[page * PAGE..(page + 1) * PAGE].to_vec(),
            );
            assert_eq!(
                state.rows.iter().map(|row| row.id).collect::<Vec<_>>(),
                ids,
                "rows on pages the reader hasn't loaded don't join the list"
            );
        }
        let Some(Effect::Request { sequence, request }) = state.update(Action::Tick) else {
            panic!("the saved maximum UUID remains in this finite pass")
        };
        assert_eq!(
            request,
            Request::List {
                after: Some(rows.last().unwrap().id),
                limit: PAGE
            }
        );
        let mut outlier = saved.summary(Some(crate::automations::FiringState::Failed));
        outlier.enabled = false;
        receive_list(&mut state, sequence, vec![outlier.clone()]);
        assert_eq!(state.rows[PAGE], outlier);
        assert_eq!(state.rows.iter().map(|row| row.id).collect::<Vec<_>>(), ids);
        assert_eq!((state.after, state.more), manual);
        assert!(state.loaded_list_refresh.is_none());
        assert!(state.selected.is_none() && state.draft.is_none() && state.history.is_empty());
    }

    fn budget_history_rows(count: usize) -> Vec<Firing> {
        (1..=count)
            .rev()
            .map(|i| {
                let mut firing = history_firing(i as u64, crate::automations::FiringState::Running);
                firing.id = Uuid::from_u128(i as u128);
                firing.automation = Uuid::from_u128(10_000 + i as u128);
                firing
            })
            .collect()
    }

    fn load_budget_history(state: &mut State, backend: &[Firing], pages: usize) {
        for page in 0..pages {
            let Some(Effect::Request {
                sequence,
                request:
                    Request::History {
                        id: None,
                        before,
                        limit: PAGE,
                    },
            }) = state.update(if page == 0 {
                Action::AllHistory
            } else {
                Action::MoreHistory
            })
            else {
                panic!("ordinary manual history page")
            };
            assert_eq!(
                before,
                (page > 0).then(|| history_cursor(history_key(&backend[page * PAGE - 1])))
            );
            let end = (page + 1) * PAGE;
            assert!(
                state
                    .update(Action::Received {
                        sequence,
                        result: std::sync::Arc::new(Ok(Response::History(history_page(
                            backend[page * PAGE..end].to_vec(),
                            end < backend.len()
                        ))))
                    })
                    .is_none()
            );
        }
    }

    fn budget_poll(state: &mut State, backend: &[Firing]) -> Option<(u64, HistoryCursor)> {
        let Some(Effect::Request {
            sequence,
            request:
                Request::History {
                    id: None,
                    before: None,
                    limit: PAGE,
                },
        }) = state.update(Action::Tick)
        else {
            panic!("one newest metadata page per Tick")
        };
        match state.update(Action::Received {
            sequence,
            result: std::sync::Arc::new(Ok(Response::History(history_page(
                backend[..backend.len().min(PAGE)].to_vec(),
                backend.len() > PAGE,
            )))),
        }) {
            Some(Effect::Request {
                sequence,
                request:
                    Request::History {
                        id: None,
                        before: Some(before),
                        limit: PAGE,
                    },
            }) => Some((sequence, before)),
            None => None,
            _ => panic!("never fan out full RunDetail reads"),
        }
    }

    fn receive_budget_page(
        state: &mut State,
        sequence: u64,
        before: &HistoryCursor,
        backend: &[Firing],
    ) {
        let older = backend
            .iter()
            .filter(|firing| history_key(firing) < (before.created_ms, before.id))
            .collect::<Vec<_>>();
        let page = older
            .iter()
            .take(PAGE)
            .map(|firing| (**firing).clone())
            .collect();
        assert!(
            state
                .update(Action::Received {
                    sequence,
                    result: std::sync::Arc::new(Ok(Response::History(history_page(
                        page,
                        older.len() > PAGE
                    ))))
                })
                .is_none(),
            "no immediate third read or detail chain"
        );
        assert!(state.pending.is_none());
    }

    #[test]
    fn older_coalesced_skip_groups_refresh_without_growing_the_loaded_history() {
        use crate::automations::{
            FiringState, Occurrence, SkipReason, SkippedOccurrences, Trigger,
        };
        let mut backend = budget_history_rows(PAGE * 3);
        for row in &mut backend {
            row.state = FiringState::Succeeded;
        }
        let index = PAGE + 3;
        let group = &mut backend[index];
        group.state = FiringState::Skipped;
        group.skip = Some(SkipReason::Overlap);
        group.trigger = Trigger::Scheduled {
            occurrence: Occurrence {
                due_ms: group.created_ms,
                local: "first exact occurrence".into(),
            },
        };
        group.skipped_occurrences = Some(SkippedOccurrences {
            count: 1,
            first_occurrence_ms: group.created_ms,
            last_occurrence_ms: group.created_ms,
        });
        let mut state = State::default();
        load_budget_history(&mut state, &backend, 2);
        let ids: Vec<_> = state.history.iter().map(|row| row.id).collect();
        let cursor = state.history_next.clone();
        for count in [2, 3] {
            let group = &mut backend[index];
            let last = group.created_ms + count * 60_000;
            group.skipped_occurrences.as_mut().unwrap().count = count;
            group
                .skipped_occurrences
                .as_mut()
                .unwrap()
                .last_occurrence_ms = last;
            group.trigger = Trigger::Scheduled {
                occurrence: Occurrence {
                    due_ms: last,
                    local: format!("exact occurrence {count}"),
                },
            };
            let (sequence, before) = budget_poll(&mut state, &backend)
                .expect("an old terminal skip group still has mutable metadata");
            receive_budget_page(&mut state, sequence, &before, &backend);
            assert_eq!(state.history[index], backend[index]);
            assert_eq!(
                state.history.iter().map(|row| row.id).collect::<Vec<_>>(),
                ids
            );
            assert_eq!(state.history_next, cursor);
        }
    }

    #[test]
    fn cleanup_compaction_of_old_ungrouped_skips_is_applied_by_bounded_refresh() {
        use crate::automations::{
            FiringState, Occurrence, SkipReason, SkippedOccurrences, Trigger,
        };
        let mut backend = budget_history_rows(PAGE * 3);
        for row in &mut backend {
            row.state = FiringState::Succeeded;
        }
        let first_index = PAGE + 4;
        let second_index = PAGE + 3;
        let automation = backend[first_index].automation;
        for (index, due) in [(first_index, 100), (second_index, 200)] {
            let row = &mut backend[index];
            row.automation = automation;
            row.state = FiringState::Skipped;
            row.skip = Some(SkipReason::PrecheckExit);
            row.trigger = Trigger::Scheduled {
                occurrence: Occurrence {
                    due_ms: due,
                    local: format!("exact occurrence {due}"),
                },
            };
            assert!(row.skipped_occurrences.is_none());
        }
        let first_id = backend[first_index].id;
        let second = backend[second_index].clone();
        let mut state = State::default();
        load_budget_history(&mut state, &backend, 2);
        let ids: Vec<_> = state.history.iter().map(|row| row.id).collect();
        let cursor = state.history_next.clone();
        backend[first_index].skipped_occurrences = Some(SkippedOccurrences {
            count: 2,
            first_occurrence_ms: 100,
            last_occurrence_ms: 200,
        });
        backend[first_index].trigger = second.trigger;
        backend.remove(second_index);
        let (sequence, before) = budget_poll(&mut state, &backend)
            .expect("cleanup can still compact old scheduled skips without a summary");
        receive_budget_page(&mut state, sequence, &before, &backend);
        assert_eq!(
            state
                .history
                .iter()
                .find(|row| row.id == first_id)
                .unwrap()
                .skipped_occurrences
                .as_ref()
                .unwrap()
                .count,
            2
        );
        assert_eq!(
            state.history.iter().map(|row| row.id).collect::<Vec<_>>(),
            ids.into_iter()
                .filter(|id| *id != second.id)
                .collect::<Vec<_>>(),
            "the run compacted into the group leaves the list"
        );
        assert_eq!(state.history_next, cursor);
    }

    #[test]
    fn compacted_history_drops_the_merged_runs_and_keeps_unresolved_work() {
        use crate::automations::{
            FiringState, Occurrence, SkipReason, SkippedOccurrences, Trigger,
        };
        let mut first = history_firing(100, FiringState::Skipped);
        first.skip = Some(SkipReason::Overlap);
        first.finished_ms = Some(100);
        first.trigger = Trigger::Scheduled {
            occurrence: Occurrence {
                due_ms: 100,
                local: "first exact occurrence".into(),
            },
        };
        first.skipped_occurrences = Some(SkippedOccurrences {
            count: 1,
            first_occurrence_ms: 100,
            last_occurrence_ms: 100,
        });
        let mut second = first.clone();
        second.id = Uuid::new_v4();
        second.created_ms = 200;
        second.finished_ms = Some(200);
        second.trigger = Trigger::Scheduled {
            occurrence: Occurrence {
                due_ms: 200,
                local: "second exact occurrence".into(),
            },
        };
        second
            .skipped_occurrences
            .as_mut()
            .unwrap()
            .first_occurrence_ms = 200;
        second
            .skipped_occurrences
            .as_mut()
            .unwrap()
            .last_occurrence_ms = 200;
        let active = history_firing(90, FiringState::Waiting);
        let mut held = history_firing(80, FiringState::Failed);
        held.release_pending = true;
        let old = vec![second.clone(), first.clone(), active.clone(), held.clone()];
        let mut state = State::default();
        let Some(Effect::Request { sequence, .. }) = state.update(Action::AllHistory) else {
            panic!()
        };
        state.update(Action::Received {
            sequence,
            result: std::sync::Arc::new(Ok(Response::History(history_page(old, false)))),
        });
        let cursor = state.history_next.clone();
        first.skipped_occurrences.as_mut().unwrap().count = 2;
        first.finished_ms = Some(200);
        first.trigger = second.trigger.clone();
        first
            .skipped_occurrences
            .as_mut()
            .unwrap()
            .last_occurrence_ms = 200;
        assert!(budget_poll(&mut state, &[first.clone()]).is_none());
        assert_eq!(
            state.history,
            vec![first, active, held],
            "the compacted run leaves; unresolved work stays until a read settles it"
        );
        assert_eq!(state.history_next, cursor);

        // A bounded page says nothing about settled rows beyond its tail.
        let mut backend = budget_history_rows(PAGE * 3);
        for row in &mut backend {
            row.state = FiringState::Succeeded;
        }
        let mut state = State::default();
        load_budget_history(&mut state, &backend, 2);
        let original = state.history.clone();
        assert!(budget_poll(&mut state, &backend).is_none());
        assert_eq!(
            state.history, original,
            "older settled pages remain outside the covered range"
        );
    }

    #[test]
    fn history_poll_batches_loaded_metadata_once_and_fairly_reaches_older_release() {
        use crate::automations::FiringState;
        let mut backend = budget_history_rows(PAGE * 4);
        backend[PAGE * 3 - 1].state = FiringState::Failed;
        backend[PAGE * 3 - 1].release_pending = true;
        let mut state = State::default();
        load_budget_history(&mut state, &backend, 3);
        let ids = state
            .history
            .iter()
            .map(|firing| firing.id)
            .collect::<Vec<_>>();
        let manual = state.history_next.clone();
        backend[PAGE * 3 - 1].release_pending = false;
        for tick in 0..4 {
            let (sequence, before) = budget_poll(&mut state, &backend).expect("one older batch");
            let expected = if tick % 2 == 0 { PAGE } else { PAGE * 2 };
            assert_eq!(
                before,
                history_cursor(
                    including_history_key(history_key(&backend[expected]))
                        .unwrap()
                        .unwrap()
                )
            );
            assert!(
                backend[..PAGE]
                    .iter()
                    .all(|fresh| history_key(fresh) >= (before.created_ms, before.id)),
                "fresh newest rows are not requested twice"
            );
            receive_budget_page(&mut state, sequence, &before, &backend);
            assert_eq!(
                state.read_owed(),
                state.history_refresh.is_some(),
                "the next batch is read next, and only while one remains"
            );
            assert_eq!(
                state
                    .history
                    .iter()
                    .map(|firing| firing.id)
                    .collect::<Vec<_>>(),
                ids
            );
            assert_eq!(state.history_next, manual);
            assert!(state.run.is_none() && state.selected.is_none() && state.draft.is_none());
            if tick >= 1 {
                assert_eq!(state.history[PAGE * 3 - 1].state, FiringState::Failed);
                assert!(
                    !state.history[PAGE * 3 - 1].release_pending,
                    "tail cleanup metadata refreshed without full details"
                );
            }
        }
        assert_eq!(
            including_history_key((7, Uuid::from_u128(u128::MAX))).unwrap(),
            Some((8, Uuid::nil()))
        );
        assert_eq!(
            including_history_key((i64::MAX as u64, Uuid::from_u128(u128::MAX))).unwrap(),
            None
        );
        assert!(including_history_key((u64::MAX, Uuid::nil())).is_err());
        assert!(including_history_key((u64::MAX, Uuid::from_u128(u128::MAX))).is_err());
    }

    #[test]
    fn history_batch_cursor_survives_new_arrivals_compaction_errors_and_foreground_supersession() {
        use crate::automations::{FiringState, HistoryPage};
        let original = budget_history_rows(PAGE * 4);
        let mut state = State::default();
        load_budget_history(&mut state, &original, 3);
        let ids = state
            .history
            .iter()
            .map(|firing| firing.id)
            .collect::<Vec<_>>();
        let manual = state.history_next.clone();
        let mut burst = (0..PAGE)
            .map(|i| {
                let mut firing = history_firing(1_000_000 - i as u64, FiringState::Running);
                firing.id = Uuid::from_u128(1_000_000 - i as u128);
                firing
            })
            .collect::<Vec<_>>();
        burst.extend(original.clone());
        assert!(
            budget_poll(&mut state, &burst).is_none(),
            "a newest page that doesn't reach the loaded runs replaces them"
        );
        assert_eq!(state.history, burst[..PAGE]);
        assert_eq!(
            state.history_next,
            Some(history_cursor(history_key(&burst[PAGE - 1])))
        );
        assert_ne!(state.history_next, manual);
        // Start the independent compaction/new-arrival pass from the same
        // ordinarily loaded snapshot.
        let mut state = State::default();
        load_budget_history(&mut state, &original, 3);
        // New rows join above a finite scan; a deleted loaded row must not
        // become terminal or be dropped merely because no page returns it.
        let missing = original[PAGE + 5].id;
        for tick in 0..5 {
            let arrived = tick * 10;
            let mut backend = budget_history_rows(PAGE * 4 + arrived);
            backend.retain(|firing| firing.id != missing);
            for firing in &mut backend {
                if ids.contains(&firing.id) {
                    firing.state = FiringState::Succeeded;
                }
            }
            if let Some((sequence, before)) = budget_poll(&mut state, &backend) {
                receive_budget_page(&mut state, sequence, &before, &backend);
            }
            assert_eq!(
                state
                    .history
                    .iter()
                    .map(|firing| firing.id)
                    .collect::<Vec<_>>(),
                backend[..arrived]
                    .iter()
                    .map(|firing| firing.id)
                    .chain(ids.iter().copied())
                    .collect::<Vec<_>>()
            );
            assert_eq!(state.history_next, manual);
        }
        assert_eq!(
            state.history.last().unwrap().state,
            FiringState::Succeeded,
            "new arrivals cannot restart a finite old range forever"
        );
        assert_eq!(
            state
                .history
                .iter()
                .find(|firing| firing.id == missing)
                .unwrap()
                .state,
            FiringState::Running
        );

        // A failed first batch advances only past an actually issued loaded
        // candidate. Later rows get a turn before the failed row is retried.
        let mut state = State::default();
        load_budget_history(&mut state, &original, 3);
        let (sequence, first) = budget_poll(&mut state, &original).unwrap();
        state.update(Action::Received {
            sequence,
            result: std::sync::Arc::new(Err("bounded page failure".into())),
        });
        assert!(matches!(state.history_status, HistoryStatus::Failed(_)));
        let (sequence, second) = budget_poll(&mut state, &original).unwrap();
        assert!((second.created_ms, second.id) < (first.created_ms, first.id));
        state.update(Action::Received {
            sequence,
            result: std::sync::Arc::new(Err("another bounded page failure".into())),
        });
        let (sequence, third) = budget_poll(&mut state, &original).unwrap();
        assert!((third.created_ms, third.id) < (second.created_ms, second.id));
        let mut completed = original.clone();
        for firing in &mut completed {
            firing.state = FiringState::Succeeded;
        }
        receive_budget_page(&mut state, sequence, &third, &completed);
        assert_eq!(
            state.history[PAGE].state,
            FiringState::Running,
            "failed candidate is not falsely settled"
        );
        assert_eq!(state.history[PAGE + 1].state, FiringState::Running);
        assert_eq!(state.history[PAGE + 2].state, FiringState::Succeeded);
        for _ in 0..3 {
            if let Some((sequence, before)) = budget_poll(&mut state, &completed) {
                receive_budget_page(&mut state, sequence, &before, &completed);
            }
        }
        assert_eq!(
            state.history[PAGE].state,
            FiringState::Succeeded,
            "wrap revisits the original failed candidate"
        );

        for next in [
            Action::Search("new filter".into()),
            Action::New,
            Action::Select(original[0].automation),
            Action::Refresh,
        ] {
            let mut state = State::default();
            load_budget_history(&mut state, &original, 3);
            let (sequence, before) = budget_poll(&mut state, &original).unwrap();
            state.update(next);
            let pending = state.pending.map(|(sequence, _)| sequence);
            let snapshot = state.history.clone();
            state.update(Action::Received {
                sequence,
                result: std::sync::Arc::new(Ok(Response::History(history_page(
                    original[PAGE..PAGE * 2].to_vec(),
                    true,
                )))),
            });
            assert_eq!(
                state.history, snapshot,
                "late valid page cannot cross foreground context"
            );
            assert_eq!(state.pending.map(|(sequence, _)| sequence), pending);
            assert!(before.created_ms > original.last().unwrap().created_ms);
        }

        for bad in ["foreign", "order", "cursor", "duplicate", "detail"] {
            let mut state = State::default();
            load_budget_history(&mut state, &original, 3);
            let snapshot = state.history.clone();
            let outcomes = state.last_firings.clone();
            let Some(Effect::Request { sequence, .. }) = state.update(Action::Tick) else {
                panic!("newest poll")
            };
            let mut page = history_page(original[..PAGE].to_vec(), true);
            match bad {
                "foreign" => page.firings[0].automation = Uuid::new_v4(),
                "order" => page.firings.swap(0, 1),
                "duplicate" => page.firings[1] = page.firings[0].clone(),
                "cursor" => page.next = Some(history_cursor(history_key(&original[0]))),
                _ => {}
            }
            let response = if bad == "detail" {
                Response::Detail(Box::new(RunDetail {
                    chat_detached: false,
                    definition: automation().definition,
                    firing: original[0].clone(),
                    agent: None,
                    run: None,
                }))
            } else {
                Response::History(page)
            };
            assert!(
                state
                    .update(Action::Received {
                        sequence,
                        result: std::sync::Arc::new(Ok(response))
                    })
                    .is_none()
            );
            assert_eq!(
                state.history, snapshot,
                "newest malformed page cannot enter known rows: {bad}"
            );
            assert_eq!(
                state.last_firings, outcomes,
                "no outcome mutation before validation"
            );
            assert!(matches!(state.history_status, HistoryStatus::Failed(_)));
            assert!(state.run.is_none() && state.history_refresh.is_none());
        }

        let owner = automation();
        let mut scoped = original.clone();
        for firing in &mut scoped {
            firing.automation = owner.id;
        }
        let mut state = State::default();
        let Some(Effect::Request { sequence, .. }) = state.update(Action::Select(owner.id)) else {
            panic!("select exact owner")
        };
        let Some(Effect::Request { sequence, .. }) = state.update(Action::Received {
            sequence,
            result: std::sync::Arc::new(Ok(Response::Automation(Box::new(owner.clone())))),
        }) else {
            panic!("initial scoped history")
        };
        state.update(Action::Received {
            sequence,
            result: std::sync::Arc::new(Ok(Response::History(history_page(
                scoped[..PAGE].to_vec(),
                true,
            )))),
        });
        let Some(Effect::Request { sequence, .. }) = state.update(Action::MoreHistory) else {
            panic!("older scoped page")
        };
        state.update(Action::Received {
            sequence,
            result: std::sync::Arc::new(Ok(Response::History(history_page(
                scoped[PAGE..PAGE * 2].to_vec(),
                true,
            )))),
        });
        let Some(Effect::Request {
            sequence,
            request: Request::Show { id },
        }) = state.update(Action::Tick)
        else {
            panic!("selected definition still uses its existing Show read")
        };
        assert_eq!(id, owner.id);
        let Some(Effect::Request { sequence, .. }) = state.update(Action::Received {
            sequence,
            result: std::sync::Arc::new(Ok(Response::Automation(Box::new(owner)))),
        }) else {
            panic!("scoped newest read")
        };
        let snapshot = state.history.clone();
        let mut foreign = history_firing(999, FiringState::Succeeded);
        foreign.automation = Uuid::new_v4();
        assert!(
            state
                .update(Action::Received {
                    sequence,
                    result: std::sync::Arc::new(Ok(Response::History(history_page(
                        vec![foreign],
                        false
                    ))))
                })
                .is_none()
        );
        assert_eq!(
            state.history, snapshot,
            "unseen foreign firing cannot change a selected scope"
        );
        assert!(matches!(state.history_status, HistoryStatus::Failed(_)));

        // Typed pending rejects full-detail and malformed page shapes before
        // any update, while an empty valid response keeps absent rows intact.
        for bad in [
            "foreign",
            "order",
            "cursor",
            "oversized",
            "identity",
            "duplicate",
            "detail",
            "empty",
        ] {
            let mut state = State::default();
            load_budget_history(&mut state, &original, 3);
            let (sequence, _) = budget_poll(&mut state, &original).unwrap();
            let snapshot = state.history.clone();
            let mut page = history_page(original[PAGE..PAGE * 2].to_vec(), true);
            match bad {
                "foreign" => page.firings[0].automation = Uuid::new_v4(),
                "order" => page.firings.swap(0, 1),
                "duplicate" => page.firings[1] = page.firings[0].clone(),
                "cursor" => page.next = Some(history_cursor(history_key(&original[0]))),
                "oversized" => page = history_page(original[PAGE..PAGE * 2 + 1].to_vec(), false),
                "identity" => page.firings[0].created_ms -= 1,
                "empty" => {
                    page = HistoryPage {
                        firings: vec![],
                        next: None,
                    }
                }
                _ => {}
            }
            let response = if bad == "detail" {
                Response::Detail(Box::new(RunDetail {
                    chat_detached: false,
                    definition: automation().definition,
                    firing: original[PAGE].clone(),
                    agent: None,
                    run: None,
                }))
            } else {
                Response::History(page)
            };
            assert!(
                state
                    .update(Action::Received {
                        sequence,
                        result: std::sync::Arc::new(Ok(response))
                    })
                    .is_none()
            );
            assert_eq!(
                state.history, snapshot,
                "atomic rejection/absence preserves loaded rows: {bad}"
            );
            assert_eq!(state.history_next, manual);
            assert!(state.run.is_none());
            if bad == "empty" {
                assert!(state.history_refresh.is_none());
            } else {
                assert!(
                    matches!(state.history_status, HistoryStatus::Failed(_)),
                    "{bad}"
                );
            }
        }
    }

    #[test]
    fn refused_removal_survives_periodic_refresh_until_the_user_changes_subject() {
        use crate::automations::FiringState;

        let owner = automation();
        let mut other = automation();
        other.definition.name = "Another automation".into();
        let mut firing = history_firing(100, FiringState::Succeeded);
        firing.automation = owner.id;
        let mut state = State {
            rows: vec![owner.summary(Some(firing.state)), other.summary(None)],
            selected: Some(owner.clone()),
            list_status: ListStatus::Loaded,
            history: vec![firing.clone()],
            history_status: HistoryStatus::Loaded,
            ..Default::default()
        };
        state.update(Action::Remove);
        let generation = state.confirmation.as_ref().unwrap().generation;
        let Some(Effect::Request {
            sequence,
            request: Request::Remove { id, revision },
        }) = state.update(Action::Confirm(generation))
        else {
            panic!("confirm removal of the displayed revision");
        };
        assert_eq!((id, revision), (owner.id, owner.revision));
        let refusal = "The exact provider ownership is unavailable for reconciliation";
        state.update(Action::Received {
            sequence,
            result: std::sync::Arc::new(Err(refusal.into())),
        });
        for reply in [
            Ok(Response::History(history_page(vec![firing.clone()], false))),
            Err("Temporary history read failure".into()),
            Ok(Response::Detail(Box::new(run_of(&owner)))),
            Ok(Response::History(history_page(vec![firing.clone()], false))),
        ] {
            let Some(Effect::Request {
                sequence,
                request: Request::Show { id },
            }) = state.update(Action::Tick)
            else {
                panic!("periodic refresh reads the selected automation");
            };
            assert_eq!(id, owner.id);
            assert_eq!(state.error.as_deref(), Some(refusal));
            let Some(Effect::Request {
                sequence,
                request: Request::History { id, .. },
            }) = state.update(Action::Received {
                sequence,
                result: std::sync::Arc::new(Ok(Response::Automation(Box::new(owner.clone())))),
            })
            else {
                panic!("the refresh continues to the selected history");
            };
            assert_eq!(id, Some(owner.id));
            state.update(Action::Received {
                sequence,
                result: std::sync::Arc::new(reply),
            });
            settle_pause_cause(&mut state);
            // The poll ends with the list beside the automation.
            if let Some((sequence, Pending::RefreshList)) = state.pending {
                receive_list(&mut state, sequence, vec![owner.summary(None)]);
            }
            assert_eq!(state.error.as_deref(), Some(refusal));
        }
        assert_eq!(state.history_status, HistoryStatus::Loaded);
        // Context reads and callbacks with no live target cannot acknowledge
        // the failed operation.
        for action in [
            Action::Search("automation".into()),
            Action::ToggleAdvanced,
            Action::Field(Field::Name, "Retained editor callback".into()),
            Action::CancelEdit,
            Action::CloseRun,
            Action::CancelRun,
            Action::OpenSession,
            Action::Confirm(generation),
        ] {
            assert!(state.update(action).is_none());
            assert_eq!(state.error.as_deref(), Some(refusal));
        }
        let Some(Effect::Request {
            sequence,
            request: Request::Audit { id, .. },
        }) = state.update(Action::Lifecycle)
        else {
            panic!("investigating recorded changes reads the same subject");
        };
        assert_eq!(id, owner.id);
        state.update(Action::Received {
            sequence,
            result: std::sync::Arc::new(Ok(Response::Audit(crate::automations::LifecyclePage {
                events: vec![],
                next: None,
                earlier_events_unavailable: false,
            }))),
        });
        assert_eq!(state.error.as_deref(), Some(refusal));
        let Some(Effect::Request {
            sequence,
            request: Request::Show { id },
        }) = state.update(Action::Select(other.id))
        else {
            panic!("the user selects another automation");
        };
        assert_eq!(id, other.id);
        assert!(state.error.is_none());
        let Some(Effect::Request { sequence, .. }) = state.update(Action::Received {
            sequence,
            result: std::sync::Arc::new(Ok(Response::Automation(Box::new(other.clone())))),
        }) else {
            panic!("read the new subject's history");
        };
        state.update(Action::Received {
            sequence,
            result: std::sync::Arc::new(Ok(Response::History(history_page(vec![], false)))),
        });
        assert_eq!(state.selected.as_ref().unwrap().id, other.id);
        assert!(state.error.is_none());
    }

    #[test]
    fn transient_list_history_and_run_read_errors_recover_through_polling() {
        for surface in ["list", "history", "run"] {
            let owner = automation();
            let detail = run_of(&owner);
            let mut state = State {
                rows: vec![owner.summary(None)],
                selected: (surface != "list").then_some(owner.clone()),
                run: (surface == "run").then_some(detail.clone()),
                ..Default::default()
            };
            let action = match surface {
                "list" => Action::Browse,
                "history" => Action::History,
                _ => Action::Refresh,
            };
            let Some(Effect::Request { sequence, .. }) = state.update(action) else {
                panic!("the user requests a {surface} read");
            };
            state.update(Action::Received {
                sequence,
                result: std::sync::Arc::new(Err("Temporary read failure".into())),
            });
            assert_eq!(state.error.as_deref(), Some("Temporary read failure"));
            let Some(Effect::Request { sequence, request }) = state.update(Action::Tick) else {
                panic!("polling retries {surface}");
            };
            let response = match request {
                Request::List { .. } if surface == "list" => {
                    Response::Listed(vec![owner.summary(None)])
                }
                Request::Show { id } if surface == "history" && id == owner.id => {
                    Response::Automation(Box::new(owner))
                }
                Request::ShowFiring { id } if surface == "run" && id == detail.firing.id => {
                    Response::Detail(Box::new(detail))
                }
                _ => panic!("poll the same {surface} subject"),
            };
            let followup = state.update(Action::Received {
                sequence,
                result: std::sync::Arc::new(Ok(response)),
            });
            if surface == "history" {
                let Some(Effect::Request {
                    sequence,
                    request: Request::History { .. },
                }) = followup
                else {
                    panic!("finish the history retry");
                };
                state.update(Action::Received {
                    sequence,
                    result: std::sync::Arc::new(Ok(Response::History(history_page(vec![], false)))),
                });
            }
            assert!(state.error.is_none(), "{surface} read recovered");
        }
    }

    #[test]
    fn a_run_that_could_not_open_says_why_until_the_next_choice() {
        let refusal = "This run's details are no longer available.";
        let owner = automation();
        let mut state = State {
            rows: vec![owner.summary(None)],
            selected: Some(owner),
            ..Default::default()
        };
        let Some(Effect::Request { sequence, .. }) = state.update(Action::Run(Uuid::new_v4()))
        else {
            panic!("choosing a row reads its run");
        };
        state.update(Action::Received {
            sequence,
            result: std::sync::Arc::new(Err(refusal.into())),
        });
        let Some(Effect::Request { sequence, .. }) = state.update(Action::Tick) else {
            panic!("polling continues beside the failed read");
        };
        assert_eq!(state.error.as_deref(), Some(refusal));
        state.update(Action::Received {
            sequence,
            result: std::sync::Arc::new(Err("A poll that also failed".into())),
        });
        assert_eq!(state.error.as_deref(), Some(refusal));
        state.update(Action::Browse);
        assert!(state.error.is_none());
    }

    #[test]
    fn active_detached_chat_disables_cancellation_in_run_history() {
        let mut detail = run_of(&automation());
        detail.firing.state = crate::automations::FiringState::Running;
        detail.chat_detached = true;
        let mut state = State {
            run: Some(detail),
            ..Default::default()
        };
        assert!(buttons(&state, 900.0).contains(&("Cancel run".into(), false)));
        Outline::of(&state, 900.0, 700.0).text("This chat is now managed from the workspace.");
        assert!(state.update(Action::CancelRun).is_none());
        assert!(state.pending.is_none());
    }

    #[test]
    fn refused_cancellation_survives_run_polling_until_an_explicit_retry() {
        let owner = automation();
        let mut detail = run_of(&owner);
        detail.firing.state = crate::automations::FiringState::Running;
        let mut state = State {
            selected: Some(owner),
            run: Some(detail.clone()),
            ..Default::default()
        };
        let Some(Effect::Request {
            sequence,
            request: Request::Cancel { firing, .. },
        }) = state.update(Action::CancelRun)
        else {
            panic!("the user cancels the displayed run");
        };
        assert_eq!(firing, detail.firing.id);
        let refusal = "The provider could not confirm cancellation";
        state.update(Action::Received {
            sequence,
            result: std::sync::Arc::new(Err(refusal.into())),
        });
        let Some(Effect::Request {
            sequence,
            request: Request::ShowFiring { id },
        }) = state.update(Action::Tick)
        else {
            panic!("periodic refresh reads the run");
        };
        assert_eq!(id, detail.firing.id);
        state.update(Action::Received {
            sequence,
            result: std::sync::Arc::new(Ok(Response::Detail(Box::new(detail)))),
        });
        assert_eq!(state.error.as_deref(), Some(refusal));
        assert!(matches!(
            state.update(Action::CancelRun),
            Some(Effect::Request {
                request: Request::Cancel { .. },
                ..
            })
        ));
        assert!(state.error.is_none());
    }

    #[test]
    fn uncertain_manual_retry_does_not_duplicate_polled_history() {
        let owner = automation();
        let mut state = State {
            selected: Some(owner.clone()),
            rows: vec![owner.summary(None)],
            history_status: HistoryStatus::Loaded,
            ..State::default()
        };
        state.update(Action::RunNow);
        let generation = state.confirmation.as_ref().unwrap().generation;
        let Some(Effect::Request {
            sequence,
            request: Request::RunNow { request, .. },
        }) = state.update(Action::Confirm(generation))
        else {
            panic!("manual request");
        };
        let error = "Connection lost after send";
        state.update(Action::Received {
            sequence,
            result: std::sync::Arc::new(Err(error.into())),
        });
        assert_eq!(state.error.as_deref(), Some(error));

        let mut firing = history_firing(100, crate::automations::FiringState::Succeeded);
        firing.automation = owner.id;
        firing.revision = owner.execution_revision;
        firing.trigger = crate::automations::Trigger::Manual { request };
        firing.finished_ms = Some(200);
        let Some(Effect::Request {
            sequence,
            request: Request::Show { id },
        }) = state.update(Action::Tick)
        else {
            panic!("poll automation");
        };
        assert_eq!(id, owner.id);
        let Some(Effect::Request {
            sequence,
            request: Request::History { id, .. },
        }) = state.update(Action::Received {
            sequence,
            result: std::sync::Arc::new(Ok(Response::Automation(Box::new(owner.clone())))),
        })
        else {
            panic!("poll history");
        };
        assert_eq!(id, Some(owner.id));
        state.update(Action::Received {
            sequence,
            result: std::sync::Arc::new(Ok(Response::History(history_page(
                vec![firing.clone()],
                false,
            )))),
        });
        assert_eq!(state.history, vec![firing.clone()]);
        assert_eq!(
            state.manual_requests.get(&owner.id),
            Some(&(owner.execution_revision, request))
        );

        state.update(Action::RunNow);
        let generation = state.confirmation.as_ref().unwrap().generation;
        let Some(Effect::Request {
            sequence,
            request:
                Request::RunNow {
                    id,
                    execution_revision,
                    request: retried,
                    ..
                },
        }) = state.update(Action::Confirm(generation))
        else {
            panic!("retry original receipt");
        };
        assert_eq!(id, owner.id);
        assert_eq!(execution_revision, owner.execution_revision);
        assert_eq!(retried, request);
        state.update(Action::Received {
            sequence,
            result: std::sync::Arc::new(Ok(Response::Firing(firing.clone()))),
        });
        assert_eq!(
            state
                .history
                .iter()
                .filter(|row| row.id == firing.id)
                .count(),
            1,
            "one idempotent run must appear only once in history"
        );
        assert_eq!(state.history, vec![firing]);
        assert!(!state.manual_requests.contains_key(&owner.id));
    }

    #[test]
    fn manual_firing_receipts_update_in_place_and_prepend_only_new_runs() {
        use crate::automations::{FiringState, Trigger};

        let owner = automation();
        let mut firing = history_firing(100, FiringState::Running);
        firing.automation = owner.id;
        firing.revision = owner.execution_revision;
        let Trigger::Manual { request } = firing.trigger else {
            panic!("manual firing");
        };
        let mut newer = history_firing(200, FiringState::Succeeded);
        newer.automation = owner.id;
        let mut older = history_firing(50, FiringState::Succeeded);
        older.automation = owner.id;
        let next = history_cursor(history_key(&older));
        let mut state = State {
            selected: Some(owner.clone()),
            history: vec![newer.clone(), firing.clone(), older.clone()],
            history_status: HistoryStatus::Loaded,
            history_next: Some(next.clone()),
            manual_requests: std::collections::BTreeMap::from([(
                owner.id,
                (owner.execution_revision, request),
            )]),
            ..State::default()
        };
        firing.state = FiringState::Succeeded;
        firing.finished_ms = Some(150);
        firing.diagnostic = Some("Completed after the last poll".into());
        for (receipt_index, mut expected) in [
            (1, vec![newer.clone(), firing.clone(), older.clone()]),
            (
                0,
                vec![
                    history_firing(300, FiringState::Accepted),
                    newer,
                    firing,
                    older,
                ],
            ),
        ] {
            state.update(Action::RunNow);
            let generation = state.confirmation.as_ref().unwrap().generation;
            let Some(Effect::Request {
                sequence,
                request: Request::RunNow { request, .. },
            }) = state.update(Action::Confirm(generation))
            else {
                panic!("confirmed manual run");
            };
            let mut receipt = expected[receipt_index].clone();
            receipt.automation = owner.id;
            receipt.revision = owner.execution_revision;
            receipt.trigger = Trigger::Manual { request };
            expected[receipt_index] = receipt.clone();
            state.update(Action::Received {
                sequence,
                result: std::sync::Arc::new(Ok(Response::Firing(receipt))),
            });
            assert_eq!(state.history, expected);
            assert_eq!(state.history_next, Some(next.clone()));
            assert!(!state.manual_requests.contains_key(&owner.id));
        }
    }

    #[test]
    fn completed_run_notice_stays_with_its_automation_and_not_a_new_selection() {
        use crate::automations::{FiringState, HistoryPage, Trigger};

        fn receive_automation(state: &mut State, sequence: u64, value: Automation) {
            let Some(Effect::Request {
                sequence,
                request: Request::History { id, .. },
            }) = state.update(Action::Received {
                sequence,
                result: std::sync::Arc::new(Ok(Response::Automation(Box::new(value.clone())))),
            })
            else {
                panic!("the selected definition reads its history")
            };
            assert_eq!(id, Some(value.id));
            state.update(Action::Received {
                sequence,
                result: std::sync::Arc::new(Ok(Response::History(HistoryPage {
                    firings: Vec::new(),
                    next: None,
                }))),
            });
        }
        let a = automation();
        let mut b = a.clone();
        b.id = Uuid::new_v4();
        b.definition.name = "Unrequested automation B".into();
        let mut state = State {
            rows: vec![a.summary(None), b.summary(None)],
            selected: Some(a.clone()),
            ..Default::default()
        };
        state.update(Action::RunNow);
        let generation = state.confirmation.as_ref().unwrap().generation;
        let Some(Effect::Request {
            sequence,
            request: Request::RunNow { id, request, .. },
        }) = state.update(Action::Confirm(generation))
        else {
            panic!("explicit run A")
        };
        assert_eq!(id, a.id);
        let mut firing = history_firing(100, FiringState::Accepted);
        firing.automation = a.id;
        firing.trigger = Trigger::Manual { request };
        firing.run = Some(crate::model::RunId::new());
        state.update(Action::Received {
            sequence,
            result: std::sync::Arc::new(Ok(Response::Firing(firing))),
        });
        let message = "Run requested: Queued";
        assert_eq!(state.notice.as_deref(), Some(message));
        Outline::of(&state, 900.0, 700.0).text(message);

        // Ordinary reads of A preserve its own confirmation, including an
        // explicit same-subject selection and a list-based Refresh.
        for action in [Action::Tick, Action::Select(a.id)] {
            let Some(Effect::Request {
                sequence,
                request: Request::Show { id },
            }) = state.update(action)
            else {
                panic!("same A read")
            };
            assert_eq!(id, a.id);
            receive_automation(&mut state, sequence, a.clone());
            assert_eq!(state.notice.as_deref(), Some(message));
        }
        let Some(Effect::Request {
            sequence,
            request: Request::List { .. },
        }) = state.update(Action::Refresh)
        else {
            panic!("explicit Refresh")
        };
        let Some(Effect::Request {
            sequence,
            request: Request::Show { id },
        }) = state.update(Action::Received {
            sequence,
            result: std::sync::Arc::new(Ok(Response::Listed(vec![
                a.summary(None),
                b.summary(None),
            ]))),
        })
        else {
            panic!("Refresh reloads A")
        };
        assert_eq!(id, a.id);
        receive_automation(&mut state, sequence, a.clone());
        assert_eq!(state.notice.as_deref(), Some(message));

        // Refused navigation cannot consume the prior confirmation or an
        // accepted/uncertain request's original UUID.
        state.update(Action::RunNow);
        let generation = state.confirmation.as_ref().unwrap().generation;
        let Some(Effect::Request {
            sequence,
            request: Request::RunNow { request, .. },
        }) = state.update(Action::Confirm(generation))
        else {
            panic!("second explicit run A")
        };
        assert!(state.update(Action::Select(b.id)).is_none());
        assert_eq!(state.selected.as_ref().unwrap().id, a.id);
        assert_eq!(state.notice.as_deref(), Some(message));
        assert_eq!(
            state.manual_requests.get(&a.id),
            Some(&(a.execution_revision, request))
        );
        state.update(Action::Received {
            sequence,
            result: std::sync::Arc::new(Err("Unobserved fixture reply".into())),
        });
        let Some(Effect::Request {
            sequence,
            request: Request::Show { id },
        }) = state.update(Action::Select(b.id))
        else {
            panic!("accepted selection B")
        };
        assert_eq!(id, b.id);
        receive_automation(&mut state, sequence, b.clone());
        assert_eq!(state.selected.as_ref().unwrap().id, b.id);
        assert!(state.notice.is_none());
        assert_eq!(
            state.manual_requests.get(&a.id),
            Some(&(a.execution_revision, request))
        );
        for width in [900.0, 360.0] {
            assert!(
                !Outline::of(&state, width, 700.0)
                    .texts
                    .iter()
                    .any(|(text, _)| text == message)
            );
        }

        // A removal already returned to the list has no selected subject to
        // leave: refreshing that list should retain its useful confirmation.
        state.update(Action::Remove);
        let generation = state.confirmation.as_ref().unwrap().generation;
        let Some(Effect::Request {
            sequence,
            request: Request::Remove { id, .. },
        }) = state.update(Action::Confirm(generation))
        else {
            panic!("explicit remove B")
        };
        assert_eq!(id, b.id);
        state.update(Action::Received {
            sequence,
            result: std::sync::Arc::new(Ok(Response::Removed)),
        });
        let removed = "Automation removed. Past runs remain in history.";
        assert_eq!(state.notice.as_deref(), Some(removed));
        Outline::of(&state, 900.0, 700.0).text(removed);
        assert!(state.selected.is_none());
        let Some(Effect::Request { sequence, .. }) = state.update(Action::Browse) else {
            panic!("already-list Browse")
        };
        state.update(Action::Received {
            sequence,
            result: std::sync::Arc::new(Ok(Response::Listed(vec![a.summary(None)]))),
        });
        assert_eq!(state.notice.as_deref(), Some(removed));
        Outline::of(&state, 900.0, 700.0).text(removed);
    }

    #[test]
    fn cancellation_notice_retires_only_when_accepted_navigation_leaves_its_run() {
        fn detail(owner: &Automation) -> RunDetail {
            let mut value = run_of(owner);
            let run = crate::model::RunId::new();
            value.firing.state = crate::automations::FiringState::Running;
            value.firing.run = Some(run);
            value.run = Some(crate::agent_execution::Run {
                id: run,
                agent: crate::model::AgentId::new(),
                state: crate::agent_execution::State::Running,
                revision: 1,
                accepted_ms: 100,
                started_ms: Some(100),
                finished_ms: None,
                provider_key: None,
                result: Default::default(),
            });
            value
        }
        fn canceled(owner: &Automation, firing: &RunDetail) -> State {
            let mut state = State {
                selected: Some(owner.clone()),
                ..Default::default()
            };
            let Some(Effect::Request {
                sequence,
                request: Request::ShowFiring { id },
            }) = state.update(Action::Run(firing.firing.id))
            else {
                panic!("open actual firing")
            };
            assert_eq!(id, firing.firing.id);
            state.update(Action::Received {
                sequence,
                result: std::sync::Arc::new(Ok(Response::Detail(Box::new(firing.clone())))),
            });
            let Some(Effect::Request {
                sequence,
                request:
                    Request::Cancel {
                        id,
                        firing: requested,
                    },
            }) = state.update(Action::CancelRun)
            else {
                panic!("explicit cancel")
            };
            assert_eq!((id, requested), (owner.id, firing.firing.id));
            assert!(
                state
                    .update(Action::InspectRun(crate::model::RunId::new()))
                    .is_none()
            );
            assert_eq!(state.run.as_ref().unwrap().firing.id, firing.firing.id);
            state.update(Action::Received {
                sequence,
                result: std::sync::Arc::new(Ok(Response::CancellationRequested)),
            });
            state
        }
        let owner = automation();
        let first = detail(&owner);
        let other = detail(&owner);
        let message = "Cancellation requested. The run updates when the cancellation is confirmed.";
        let mut state = canceled(&owner, &first);
        assert_eq!(state.notice.as_deref(), Some(message));
        Outline::of(&state, 900.0, 700.0).text(message);
        // Same firing read through normal tick, Refresh, row selection and
        // notification activation is not a new subject or completion.
        for action in [
            Action::Tick,
            Action::Refresh,
            Action::Run(first.firing.id),
            Action::InspectRun(first.run.as_ref().unwrap().id),
        ] {
            let Some(Effect::Request { sequence, .. }) = state.update(action) else {
                panic!("read the same run")
            };
            state.update(Action::Received {
                sequence,
                result: std::sync::Arc::new(Ok(Response::Detail(Box::new(first.clone())))),
            });
            assert_eq!(state.notice.as_deref(), Some(message));
            assert_eq!(
                state.run.as_ref().unwrap().firing.state,
                crate::automations::FiringState::Running
            );
        }
        for action in [
            Action::Run(other.firing.id),
            Action::InspectRun(other.run.as_ref().unwrap().id),
        ] {
            let mut state = canceled(&owner, &first);
            let Some(Effect::Request { sequence, request }) = state.update(action) else {
                panic!("accepted other run read")
            };
            assert!(
                matches!(request, Request::ShowFiring { id } if id == other.firing.id)
                    || matches!(request, Request::ShowRun { run } if run == other.run.as_ref().unwrap().id)
            );
            state.update(Action::Received {
                sequence,
                result: std::sync::Arc::new(Ok(Response::Detail(Box::new(other.clone())))),
            });
            assert_eq!(state.run.as_ref().unwrap().firing.id, other.firing.id);
            assert!(state.notice.is_none());
            assert!(
                !Outline::of(&state, 360.0, 700.0)
                    .texts
                    .iter()
                    .any(|(text, _)| text == message)
            );
        }
        for action in [Action::CloseRun, Action::Browse, Action::AllHistory] {
            let mut state = canceled(&owner, &first);
            state.update(action);
            assert!(state.run.is_none());
            assert!(state.notice.is_none());
        }
    }
    fn notice_page(id: Uuid, sequence: u64) -> crate::automations::LifecyclePage {
        crate::automations::LifecyclePage {
            events: vec![crate::automations::LifecycleEvent {
                automation: id,
                sequence,
                revision: 4,
                occurred_ms: 600,
                cause: crate::automations::LifecycleCause::PrecheckInterrupted,
                actor: crate::automations::LifecycleActor::System,
                enabled: false,
                blocked: true,
                firing: None,
            }],
            next: None,
            earlier_events_unavailable: false,
        }
    }

    #[test]
    fn exact_no_run_receipt_is_read_only_even_without_a_current_definition_and_at_narrow_width() {
        let id = Uuid::new_v4();
        let mut state = State {
            pending: Some((7, Pending::RefreshList)),
            ..State::default()
        };
        assert!(state.show_lifecycle_receipt(id, 42, Ok(notice_page(id, 42))));
        assert_eq!(
            state
                .lifecycle_notice
                .as_ref()
                .unwrap()
                .event
                .as_ref()
                .unwrap()
                .sequence,
            42
        );
        assert!(state.selected.is_none() && state.run.is_none() && state.rows.is_empty());
        for action in [
            Action::Tick,
            Action::Refresh,
            Action::Enable,
            Action::RunNow,
            Action::Remove,
            Action::OpenSession,
            Action::Run(Uuid::new_v4()),
            Action::New,
        ] {
            assert!(state.update(action).is_none());
        }
        assert!(
            state
                .update(Action::Received {
                    sequence: 7,
                    result: std::sync::Arc::new(Ok(Response::Listed(vec![
                        automation().summary(None)
                    ])))
                })
                .is_none()
        );
        assert!(state.rows.is_empty() && state.manual_requests.is_empty());
        for width in [280.0, 900.0] {
            let outline = Outline::of(&state, width, 600.0);
            assert!(
                outline
                    .texts
                    .iter()
                    .any(|(text, _)| text == "Precheck interrupted")
            );
            assert!(
                outline
                    .texts
                    .iter()
                    .any(|(text, _)| text.contains("past system event"))
            );
            assert!(
                !outline
                    .texts
                    .iter()
                    .any(|(text, _)| text.contains("Run now")
                        || text == "Enable"
                        || text.contains("Inspect run"))
            );
            assert!(outline.field.is_none());
        }
        assert!(matches!(
            state.update(Action::Browse),
            Some(Effect::Request {
                request: Request::List { after: None, .. },
                ..
            })
        ));
        assert!(state.lifecycle_notice.is_none());
    }

    #[test]
    fn expired_foreign_or_malformed_lifecycle_reply_never_substitutes_a_latest_row() {
        let id = Uuid::new_v4();
        let mut wrong_actor = notice_page(id, 42);
        wrong_actor.events[0].actor = crate::automations::LifecycleActor::UserManagement;
        let mut wrong_cause = notice_page(id, 42);
        wrong_cause.events[0].cause = crate::automations::LifecycleCause::Enabled;
        let mut long = notice_page(id, 42);
        long.events.push(long.events[0].clone());
        let mut cursor = notice_page(id, 42);
        cursor.next = Some(41);
        let mut invalid = notice_page(id, 42);
        invalid.events[0].revision = 0;
        for reply in [
            Err(()),
            Ok(crate::automations::LifecyclePage {
                events: vec![],
                next: None,
                earlier_events_unavailable: true,
            }),
            Ok(notice_page(Uuid::new_v4(), 42)),
            Ok(notice_page(id, 43)),
            Ok(wrong_actor),
            Ok(wrong_cause),
            Ok(long),
            Ok(cursor),
            Ok(invalid),
        ] {
            let mut state = State {
                selected: Some(automation()),
                ..Default::default()
            };
            assert!(state.show_lifecycle_receipt(id, 42, reply));
            let selected = state.lifecycle_notice.as_ref().unwrap();
            assert_eq!((selected.id, selected.sequence), (id, 42));
            assert!(selected.event.is_none());
            assert!(state.selected.is_none() && state.run.is_none());
            assert!(
                Outline::of(&state, 280.0, 600.0)
                    .texts
                    .iter()
                    .any(|(text, _)| text == "This exact receipt is unavailable")
            );
        }
    }

    #[test]
    fn lifecycle_activation_preserves_edits_consent_and_foreground_request_ownership() {
        let id = Uuid::new_v4();
        let owner = automation();
        let mut draft = State {
            selected: Some(owner.clone()),
            ..Default::default()
        };
        draft.update(Action::Edit);
        draft.update(Action::Field(Field::Name, "Keep this draft".into()));
        assert!(!draft.show_lifecycle_receipt(id, 42, Ok(notice_page(id, 42))));
        assert_eq!(draft.draft.as_ref().unwrap().name, "Keep this draft");
        assert!(draft.lifecycle_notice.is_none());
        let mut selecting = State::default();
        let Some(Effect::Request { sequence, .. }) = selecting.update(Action::Select(owner.id))
        else {
            panic!("foreground selection")
        };
        assert!(!selecting.show_lifecycle_receipt(id, 42, Ok(notice_page(id, 42))));
        assert_eq!(selecting.pending.unwrap().0, sequence);
        let owner_id = owner.id;
        let Some(Effect::Request { sequence, request }) = selecting.update(Action::Received {
            sequence,
            result: std::sync::Arc::new(Ok(Response::Automation(Box::new(owner)))),
        }) else {
            panic!("selection must finish its foreground history request");
        };
        assert!(matches!(request, Request::History {
            id: Some(actual), before: None, limit: PAGE,
        } if actual == owner_id));
        assert!(!selecting.show_lifecycle_receipt(id, 42, Ok(notice_page(id, 42))));
        assert!(
            matches!(selecting.pending, Some((actual, Pending::History { append: false })) if actual == sequence)
        );
        // The paused owner's cause is read in the background, which a
        // lifecycle receipt may supersede.
        assert!(matches!(
            selecting.update(Action::Received {
                sequence,
                result: std::sync::Arc::new(Ok(Response::History(
                    crate::automations::HistoryPage {
                        firings: Vec::new(),
                        next: None,
                    }
                ))),
            }),
            Some(Effect::Request {
                request: Request::Audit {
                    limit: PAUSE_CAUSE_EVENTS,
                    ..
                },
                ..
            })
        ));
        assert!(selecting.pending.unwrap().1.background_read());
        assert!(selecting.show_lifecycle_receipt(id, 42, Ok(notice_page(id, 42))));
        // Existing AgentRun navigation still leaves the historical-only panel.
        let run = crate::model::RunId::new();
        assert!(
            matches!(selecting.update(Action::InspectRun(run)),Some(Effect::Request{request:Request::ShowRun{run:actual},..}) if actual==run)
        );
        assert!(selecting.lifecycle_notice.is_none());
    }

    #[test]
    fn retained_history_press_cannot_open_a_replacement_after_explicit_refresh() {
        use cosmic::iced::runtime::{UserInterface, user_interface::Cache};
        use cosmic::iced::{Event, Point, Rectangle, Size, mouse};
        type Ui<'a> = UserInterface<'a, Action, cosmic::Theme, cosmic::Renderer>;
        fn frame<'a>(state: &'a State, cache: Cache, renderer: &mut cosmic::Renderer) -> Ui<'a> {
            let mut ui =
                UserInterface::build(state.view(), Size::new(900.0, 700.0), cache, renderer);
            ui.draw(
                renderer,
                &cosmic::theme::active(),
                &cosmic::iced::advanced::renderer::Style::default(),
                mouse::Cursor::Unavailable,
            );
            ui
        }
        fn row_label(firing: &Firing) -> String {
            format!(
                "{} · {} · Manual · {}",
                firing.name,
                ago(&Calendar::now(), firing.created_ms),
                firing_state_label(firing, &Calendar::now()),
            )
        }
        fn bounds(ui: &Ui<'_>, label: &str) -> Rectangle {
            let nodes = ui.a11y_nodes(mouse::Cursor::Unavailable);
            let rect = nodes
                .root()
                .iter()
                .chain(nodes.children())
                .find(|node| node.node().label() == Some(label))
                .unwrap_or_else(|| panic!("mounted history row {label}"))
                .node()
                .bounds()
                .unwrap();
            assert!(rect.x1 > rect.x0 && rect.y1 > rect.y0);
            Rectangle::new(
                Point::new(rect.x0 as f32, rect.y0 as f32),
                Size::new((rect.x1 - rect.x0) as f32, (rect.y1 - rect.y0) as f32),
            )
        }

        for replace in [false, true] {
            let a = history_firing(60_000, crate::automations::FiringState::Succeeded);
            let mut b = a.clone();
            b.id = Uuid::new_v4();
            b.name = "Other review".into();
            assert_ne!(a.id, b.id);
            let refreshed = if replace { b } else { a.clone() };
            let mut state = State::default();
            let Some(Effect::Request {
                sequence,
                request: Request::History { id: None, .. },
            }) = state.update(Action::AllHistory)
            else {
                panic!("open the actual Run history view")
            };
            assert!(
                state
                    .update(Action::Received {
                        sequence,
                        result: std::sync::Arc::new(Ok(Response::History(history_page(
                            vec![a.clone()],
                            false,
                        )))),
                    })
                    .is_none()
            );
            let mut renderer = crate::ui_controls::accessibility_probe::headless_renderer();
            let mut ui = frame(&state, Cache::new(), &mut renderer);
            let point = bounds(&ui, &row_label(&a)).center();
            assert!(Rectangle::with_size(Size::new(900.0, 700.0)).contains(point));
            let mut messages = Vec::new();
            let _ = ui.update(
                &[
                    Event::Mouse(mouse::Event::CursorMoved { position: point }),
                    Event::Mouse(mouse::Event::ButtonPressed(mouse::Button::Left)),
                ],
                mouse::Cursor::Available(point),
                &mut renderer,
                &mut cosmic::iced::advanced::clipboard::Null,
                &mut messages,
            );
            assert!(messages.is_empty(), "press is not an activation");
            let cache = ui.into_cache();

            // A real foreground Refresh retains the loaded page while its
            // request is pending, but disables its actual row controls.
            let Some(Effect::Request {
                sequence,
                request:
                    Request::History {
                        id: None,
                        before: None,
                        ..
                    },
            }) = state.update(Action::Refresh)
            else {
                panic!("explicit history refresh")
            };
            assert!(buttons(&state, 900.0).contains(&(row_label(&a), false)));
            let ui = frame(&state, cache, &mut renderer);
            let cache = ui.into_cache();
            assert!(
                state
                    .update(Action::Received {
                        sequence,
                        result: std::sync::Arc::new(Ok(Response::History(history_page(
                            vec![refreshed.clone()],
                            false,
                        )))),
                    })
                    .is_none()
            );
            assert_eq!(state.history.len(), 1);
            assert_eq!(state.history[0].id, refreshed.id);
            assert!(state.pending.is_none());
            assert!(state.run.is_none());
            let mut ui = frame(&state, cache, &mut renderer);
            let current_bounds = bounds(&ui, &row_label(&refreshed));
            assert!(
                current_bounds.contains(point),
                "release is over the new row"
            );
            let _ = ui.update(
                &[Event::Mouse(mouse::Event::ButtonReleased(
                    mouse::Button::Left,
                ))],
                mouse::Cursor::Available(point),
                &mut renderer,
                &mut cosmic::iced::advanced::clipboard::Null,
                &mut messages,
            );
            if replace {
                assert!(
                    messages.is_empty(),
                    "a press on A cannot become the replacement B's read: {messages:?}",
                );
                let point = current_bounds.center();
                let _ = ui.update(
                    &[
                        Event::Mouse(mouse::Event::CursorMoved { position: point }),
                        Event::Mouse(mouse::Event::ButtonPressed(mouse::Button::Left)),
                        Event::Mouse(mouse::Event::ButtonReleased(mouse::Button::Left)),
                    ],
                    mouse::Cursor::Available(point),
                    &mut renderer,
                    &mut cosmic::iced::advanced::clipboard::Null,
                    &mut messages,
                );
            }
            assert!(
                matches!(messages.as_slice(), [Action::Run(id)] if *id == refreshed.id),
                "unchanged A's held press and replacement B's fresh press remain usable: {messages:?}",
            );
            let _ = ui.into_cache();
            let Some(Effect::Request {
                request: Request::ShowFiring { id },
                ..
            }) = state.update(messages.remove(0))
            else {
                panic!("only the exact row's read-only Details request")
            };
            assert_eq!(id, refreshed.id);
        }
    }
}
