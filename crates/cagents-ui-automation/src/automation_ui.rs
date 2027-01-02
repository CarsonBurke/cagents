//! Window-local drafts and paged views of daemon-owned automations. Every
//! mutation carries the revision shown to the reader; confirmation retains an
//! immutable launch description, never a reference to a changing editor.
use crate::question::Question;
use crate::{
    account::AccountId,
    agent::Provider,
    agent_execution::{Agent, Origin, Spec, Surface, Target},
    automations::{
        Automation, CommandChoice, Definition, Firing, HistoryCursor, PromptScope, Request,
        Response, RunDetail, Schedule, SchedulePattern, SessionMode, StartProblem, Summary,
        TriggerId, WEEKDAYS, When, builtin,
        prompts::{self, Decision, Outcome, devices::Devices},
        reuse_time_label,
    },
    candidates::steward::MAX_AT_ONCE,
    commands::{self, Accepts},
    design::space,
    ui_controls::{Calendar, CommonAction},
};
use cosmic::{
    Element,
    iced::{Alignment, Length, widget::text_editor},
    widget,
};
use std::{
    borrow::Cow,
    collections::{BTreeMap, BTreeSet, HashMap},
    sync::Arc,
};
use uuid::Uuid;

mod bot_action;
mod bot_page;
mod devices_row;
mod draft_view;
mod duplicate;
mod formatting;
pub mod import_review;
mod more_menu;
mod page;
mod request_review;
mod rows;
mod run_page;
mod run_result;
mod run_work;
mod shown;
mod trigger_form;
mod triggers;
mod unsent;
use bot_action::CHANGED_MEANWHILE;
pub use bot_action::{
    AGREEMENT_EVENTS, Seen, changed_since_on, enables_as_agreed, enables_unread, run_by_hand,
    runs_as_agreed,
};
use bot_action::{Agreement, Asked, OnPage, ReadFirst};
pub(crate) use bot_page::{Fact, agent_line, facts_card};
pub use cagents_ui_kit::bot::BotAction;
use cagents_ui_kit::bot::{held_reason, interrupted};
pub use devices_row::DevicesRead;
use draft_view::*;
use formatting::*;
pub use formatting::{
    confirmation_cancel_id, confirmation_confirm_id, draft_dialog_discard_id,
    draft_dialog_focus_id, draft_dialog_keep_id, draft_editor_focus_id, enable_button_id,
    open_run_agent_id, permission_allows, permission_label, remove_opener_id, retry_run_button_id,
    run_button_id, schedule_description, when_description,
};
pub use request_review::{RequestReview, starts_by};
use rows::{Derived, Tracked};
pub use run_work::{NamedIssue, RunWork, WorkItem};
pub use shown::{Returning, Shown};
pub use trigger_form::TriggerEdit;
use trigger_form::TriggerForm;
pub use triggers::Glance;
use triggers::{KINDS, TriggerRow, trigger_rows, triggers_card};

pub(super) const DEFAULT_TIMEOUT_TEXT: &str = "30";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TimeLimitTarget {
    Trigger(usize),
    Precheck,
}

#[derive(Debug, Clone)]
pub(super) struct TimeLimitForm {
    pub(super) bot: Uuid,
    pub(super) target: TimeLimitTarget,
    pub(super) value: String,
    pub(super) error: Option<String>,
}

const PAGE: usize = 50;
const CANCELLATION_REQUESTED: &str =
    "Cancellation requested. The run updates when the cancellation is confirmed.";
/// Shown until the reviewer reports its next decision.
const ANSWERING: &str = "Answering the prompts waiting for you.";
/// Said after saving an automation that is paused, and only while it is.
const SAVED_PAUSED: &str = "Saved. It’s off until you turn it on.";
/// Follows what was said of a save that went on without the devices chosen.
const DEVICES_KEPT: &str = "Your choice of devices wasn’t applied.";
/// Leads why a new automation's save failed when it couldn't be read either.
const SAVE_UNKNOWN: &str =
    "Couldn’t tell whether this bot was saved. What you wrote is still here.";
/// Heads why a saved automation couldn't be turned on.
const SAVED_STILL_PAUSED: &str = "Saved, but it’s off.";
/// Leads the refusal to turn an automation on again once its folder was
/// confirmed, until it is on.
const FOLDER_STILL_PAUSED: &str = "Folder confirmed, but it's still off.";
/// How many of an automation's newest lifecycle receipts are read to find
/// why it was paused: enough to reach past the edits made since.
const PAUSE_CAUSE_EVENTS: usize = 20;
/// The most of a pane's height that why a form wasn't saved takes from it.
const REFUSAL_SHARE: f32 = 0.4;
const SCHEDULES: [&str; 5] = [
    "Every hour",
    "Every day",
    "Every weekday",
    "Every week",
    "Custom (cron)",
];
/// The editor's index of a run started by a permission prompt.
const PERMISSION_PROMPT: usize = 1;
/// The editor's index of a run started by a worktree's pull request merging.
const PULL_REQUEST_MERGED: usize = 2;
/// The editor's index of an external / CLI push trigger.
const EXTERNAL_TRIGGER: usize = 3;
/// The editor's index of an arbitrary shell command trigger.
const SHELL_COMMAND_TRIGGER: usize = 4;
/// The editor's index of a run started by an item of the steward queue: the
/// last one, which only a daemon that has the queue is offered.
const STEWARD_QUEUE: usize = 5;
/// Why a trigger that starts a bot already can't be chosen for it again.
const REPEATS_TRIGGER: &str = "It already has this trigger. Choose another.";
/// Whose events start an automation's runs and where those work, as the one
/// choice the editor makes of it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Place {
    /// Every project's events, or no project where nothing is watched: runs
    /// work in a folder of the automation's own.
    OwnFolder,
    /// Every project's events, with runs in the project's checkout it was
    /// saved with: how built-ins are added, and automations were before they
    /// could have a folder of their own.
    KeptCheckout,
    /// One project, by the first target listed for it.
    Project(usize),
}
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

/// The decisions an answering automation's page shows until all are asked
/// for.
const RECENT_DECISIONS: usize = 10;

#[derive(Debug, Clone)]
pub struct TargetChoice {
    /// The project this is a directory of, as the sidebar names it.
    pub project: String,
    /// What tells the directory from the project's others.
    pub label: String,
    /// Whether that is the project's main checkout, or a folder that is the
    /// whole project: where its bots work unless someone chose otherwise.
    pub main: bool,
    pub target: Target,
    /// The account each provider's new work in this directory uses: the
    /// project's own choice, or else the application default. It is what an
    /// automation was saved with before anyone had to choose one for it.
    pub defaults: BTreeMap<Provider, AccountId>,
    /// The providers whose account in `defaults` the project chose, which its
    /// runs then stay on.
    pub own: BTreeSet<Provider>,
    /// The accounts that a run here may leave although its automation names
    /// them, where nobody chose them for it.
    pub may_leave: Arc<[AccountId]>,
}

impl AsRef<str> for TargetChoice {
    fn as_ref(&self) -> &str {
        &self.label
    }
}
/// The account option that leaves each run's account to cagents.
pub const AUTO: &str = "Auto";

#[derive(Debug, Clone)]
pub struct AccountChoice {
    pub label: String,
    pub provider: Provider,
    pub id: AccountId,
    /// Whether the person chose it for new chats, which work that names no
    /// account then starts on.
    pub new_chats: bool,
    /// What it has left, in the words a chat's account menu uses, where that
    /// is known.
    pub left: Option<String>,
}

pub use crate::launch_form::{ModelChoice, ModelSource, Models};
use crate::launch_form::{ModelSelection, PROVIDERS as AUTOMATION_PROVIDERS};

#[derive(Debug, Clone, Copy)]
pub enum Field {
    Name,
    Model,
    Timezone,
    /// The time of day a daily, weekday or weekly schedule runs at.
    Time,
    /// The minute of each hour an hourly schedule runs at.
    Minute,
    Cron,
    Timeout,
    TriggerLabel,
    TriggerCommand,
    TriggerInterval,
    TriggerTimeout,
}

#[derive(Debug, Clone)]
pub enum Action {
    /// Leaves the open run for the automation or history it was opened from.
    CloseRun,
    /// Reads what is shown again, in the background: the daemon said
    /// automations changed, or a read failed and is tried again.
    Tick,
    /// Reads what is shown again at once, where a read failed: it is tried
    /// again by itself too, but the person is waiting on it.
    Refresh,
    /// Reads more of the list, for the sidebar.
    More,
    /// Reads the list again, which couldn't be read.
    ReadList,
    New,
    /// Writes this one to a file the person picks.
    Export(Uuid),
    /// Has the person pick a file of bots to import, once they have said what
    /// becomes of what they haven't saved.
    PickImport,
    /// What is done on the page of a file being imported.
    Import(import_review::Message),
    Select(Uuid),
    /// Opens a pending automation proposal in the shared approval modal.
    SelectProposal(Uuid),
    /// Opens this automation and does with it what its page does, once it is
    /// read: from its row in the sidebar, which only says so much of it.
    /// It is done with the automation as it was drawn, at `revision`.
    Bot {
        id: Uuid,
        revision: u64,
        action: BotAction,
    },
    Edit,
    /// Opens the form of a new automation, filled in with what the open one
    /// does.
    Duplicate,
    CancelEdit,
    /// Saves the draft, and has it on from then.
    SaveAndEnable,
    /// What the saved command chosen in the form says; see
    /// [`State::command_to_read`].
    CommandRead {
        id: Uuid,
        result: std::sync::Arc<Result<commands::Command, String>>,
    },
    /// Reads that again after it couldn't be read.
    ReadCommand,
    /// The linked devices, and which of them the bot in the form answers; see
    /// [`State::devices_to_read`].
    DevicesRead {
        form: Uuid,
        result: std::sync::Arc<Result<Devices, String>>,
    },
    /// The linked devices whose prompts `automation` answers; see
    /// [`State::answers_to_read`].
    AnswersRead {
        automation: Uuid,
        result: std::sync::Arc<Result<Devices, String>>,
    },
    /// Reads those again after they couldn't be read.
    ReadDevices,
    /// What the reader does in the list of devices.
    Devices(devices_row::Action),
    /// Whether an [`Effect::ChooseDevices`] was done.
    DevicesChosen {
        sequence: u64,
        result: std::sync::Arc<Result<(), String>>,
    },
    KeepDraft(u64),
    DiscardDraft(u64),
    Save,
    Field(Field, String),
    /// Chooses the agent its runs use, as an index into the providers.
    Agent(usize),
    /// Chooses which of that agent's accounts they use; see
    /// [`Draft::account_choices`].
    Account(DraftAccount),
    Model(ModelChoice),
    Effort(Option<String>),
    /// Chooses whose events start it and where it runs, from
    /// [`Draft::places`].
    Place(Place),
    /// Chooses which of the project's checkouts it runs in.
    Target(usize),
    /// Chooses what its agent may do, from [`Draft::permission_choices`].
    Permission(usize),
    /// Writes one of [`crate::candidates::steward::PLACEHOLDERS`] at the
    /// prompt's cursor.
    Placeholder(usize),
    /// Chooses what starts its runs, from [`KINDS`].
    Trigger(usize),
    /// Chooses how many items of the steward queue it works on at once: one
    /// more than this.
    AtOnce(usize),
    Schedule(usize),
    Weekday(usize),
    /// Chooses how long one chat serves its runs: only the run it was made
    /// for, or, one further on, one of [`Draft::reuse_times`].
    Keep(usize),
    Precheck(bool),
    /// Shows all of the selected automation's instructions, or only their start.
    ToggleInstructions,
    /// Shows or hides the prompt the open run's agent was sent.
    ToggleRunPrompt,
    /// Has its runs follow this saved command, or the instructions written
    /// in the form.
    Command(Option<Uuid>),
    /// Types what the saved command asks for.
    CommandInput(String),
    Prompt(text_editor::Action),
    PromptCursor(text_editor::Cursor),
    Shell(text_editor::Action),
    ShellCursor(text_editor::Cursor),
    /// Turns it on, as it read when the button was drawn.
    Enable(Seen),
    /// Pauses the automation its button was drawn for.
    Pause(Uuid),
    /// Opens the form that gives the open automation another trigger.
    OpenTriggerForm,
    /// Writes in it.
    TriggerForm(TriggerEdit),
    CloseTriggerForm,
    /// Gives the open automation the trigger written there, as it read when the
    /// button was drawn.
    AddTrigger {
        revision: u64,
    },
    /// Takes a trigger from the automation, as it read when the button was
    /// drawn.
    RemoveTrigger {
        id: Uuid,
        revision: u64,
        trigger: TriggerId,
    },
    /// Gives up what a trigger command found and no run took up. The
    /// application handles it.
    DiscardFound {
        id: Uuid,
        found: String,
    },
    /// Copies the command that starts this automation. The application
    /// handles it.
    CopyTriggerCommand(Uuid),
    /// Takes the folder now at the automation's path for the one it runs in.
    UseFolder(FolderPress),
    /// Runs it once, as it read when the button was drawn.
    RunNow(Seen),
    Remove,
    /// Opens or closes the open automation's menu of what is done now and then.
    Menu(bool),
    /// Closes that menu from the keyboard, which goes back to its opener.
    DismissMenu(widget::Id),
    /// Opens the selected built-in in the editor with its current default
    /// filled in, to save over the person's edits.
    RestoreDefault,
    /// Opens a new automation from the built-in with this key, to add it
    /// back after it was removed.
    AddBuiltin(&'static str),
    /// Shows every decision the selected automation kept about prompts, or
    /// only the latest again.
    AllDecisions(bool),
    /// Retries loading decisions after a failed read.
    RetryDecisions,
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
    /// Follows a link in the open run's result. The application handles it.
    OpenLink(String),
    InspectRun(crate::model::RunId),
    /// Cancels the run its button was drawn for.
    CancelRun {
        automation: Uuid,
        firing: Uuid,
    },
    OpenSession,
    /// Opens this automation's latest chat. The application handles it.
    OpenChat(Uuid),
    /// Lists this automation among the pinned ones, or no longer. The
    /// application handles it.
    Pin {
        id: Uuid,
        pinned: bool,
    },
    /// Shows the pane's Commands view, which the application draws.
    ShowCommands,
    /// Resets a command time limit field back to 30 seconds.
    ResetTimeout(Field),
    /// Opens the inline time limit control for a command that timed out.
    OpenTimeLimit {
        bot: Uuid,
        target: TimeLimitTarget,
        seconds: u32,
    },
    TimeLimitInput(String),
    CloseTimeLimit,
    SaveTimeLimit,
    Received {
        sequence: u64,
        result: std::sync::Arc<Result<Response, String>>,
    },
}

impl Action {
    pub fn answers_draft_dialog(&self) -> bool {
        matches!(self, Self::KeepDraft(_) | Self::DiscardDraft(_))
    }
    /// Whether it changes only what is written in the form.
    fn edits_form(&self) -> bool {
        matches!(
            self,
            Self::Field(..)
                | Self::Model(..)
                | Self::Effort(..)
                | Self::Command(..)
                | Self::CommandInput(..)
                | Self::Precheck(..)
                | Self::Keep(_)
                | Self::Agent(..)
                | Self::Place(_)
                | Self::AtOnce(_)
                | Self::Trigger(_)
        )
    }
    pub fn background(&self) -> bool {
        matches!(
            self,
            Self::Received { .. }
                | Self::CommandRead { .. }
                | Self::DevicesRead { .. }
                | Self::AnswersRead { .. }
                | Self::DevicesChosen { .. }
                | Self::Tick
                | Self::More
                | Self::ReadList
        )
    }
}

// Returned by `update` and consumed at once, so boxing would only add allocations.
#[allow(clippy::large_enum_variant)]
pub enum Effect {
    Request {
        sequence: u64,
        request: Request,
    },
    /// Has the bot just saved answer these devices, for an
    /// [`Action::DevicesChosen`].
    ChooseDevices {
        sequence: u64,
        request: prompts::devices::Request,
    },
    OpenRun(RunDetail),
    ReadRun(RunRead),
    ReviewProposal {
        id: Uuid,
        revision: u64,
    },
    /// Puts the keyboard in the menu just opened, whose content this is.
    EnterMenu(widget::Id),
    /// Puts the keyboard back on what opened the menu just closed.
    ReturnFocus(widget::Id),
    /// Moves the keyboard and the list of a control in the form.
    Widget(cosmic::iced::Task<std::convert::Infallible>),
    /// Asks for the file to import; see [`Action::PickImport`].
    PickImport,
}

/// Run history can reopen a retained chat or a live terminal.
pub fn openable_run_agent(detail: &RunDetail) -> Option<&Agent> {
    run_agent_for_open(detail).ok()
}

/// The run's agent, or why it can't be opened, where nothing else on its page
/// says so.
fn run_agent_for_open(detail: &RunDetail) -> Result<&Agent, Option<&'static str>> {
    use crate::agent_execution::HostedSession;

    let active = detail.firing.state.is_active();
    let finished = !active
        || detail
            .run
            .as_ref()
            .is_some_and(|run| run.state.is_terminal());
    let agent = detail
        .agent
        .as_ref()
        .ok_or(if detail.firing.awaits_start() {
            None
        } else if active {
            Some("The agent is still starting.")
        } else {
            Some("This run has no chat.")
        })?;
    if agent.closed {
        return Err(Some("The agent was closed."));
    }
    if agent.origin
        != (Origin::Automation {
            id: detail.firing.automation,
        })
    {
        return Err(Some("The agent is unavailable."));
    }
    if agent.spec.surface == Surface::Terminal {
        if detail.definition.session_mode == SessionMode::Fresh && finished {
            return Err(Some("This run's terminal has ended."));
        }
        if agent
            .console
            .as_ref()
            .and_then(|console| console.continuity.live_proof())
            .is_none_or(|proof| !proof.is_complete())
        {
            return Err(if active {
                Some("The terminal is still starting.")
            } else {
                Some("The terminal is unavailable.")
            });
        }
    } else {
        let Some(source) = agent
            .session
            .as_ref()
            .filter(|source| source.has_complete_proof())
        else {
            return Err(if active {
                Some("The chat is still starting.")
            } else {
                Some("This run has no saved chat.")
            });
        };
        if let HostedSession::Chat(session) = source
            && session.launch.provider.keeps_history_by_session_id()
            && session.launch.session_id.is_none()
            && finished
        {
            return Err(Some("This run has no saved chat."));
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

/// The revision of the saved command `automation` runs, as it reads here.
fn shown_command(automation: &Automation) -> Option<u64> {
    automation.definition.command.as_ref()?.revision
}

/// What a saved command says, read for the form that chose it.
struct CommandRead {
    id: Uuid,
    /// The revision it was read for.
    listed: u64,
    /// `None` until it is back.
    text: Option<Result<Box<commands::Command>, String>>,
}

/// The button that confirms an automation's folder, as it was drawn.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FolderPress {
    automation: Uuid,
    revision: u64,
    /// What the person was told about the folder.
    doubt: StartProblem,
    /// The revision of the saved command it runs, as they read it: resuming
    /// goes by that one, whatever saving the folder reads back.
    shown_command: Option<u64>,
    /// Whether the automation is to be on afterwards: it still is, or only
    /// this doubt turned it off. One that its owner paused, that something
    /// else paused, or that runs a saved command stays off.
    resumes: bool,
}

/// A request in flight. `Reload` rereads the open automation for a retry,
/// then replaces its history with the newest page.
#[derive(Clone, Copy)]
enum Pending {
    List {
        append: bool,
    },
    Show {
        id: Uuid,
    },
    Reload,
    Save,
    /// The automation whose save failed, read to tell whether it was saved
    /// after all, or changed since the draft opened on it.
    Resave,
    Mutate,
    /// Asks a reviewer to answer prompts that were already waiting.
    AnswerWaiting,
    /// Turns the open automation on or off, which its switch shows at once.
    Turn {
        on: bool,
    },
    /// Has the daemon look at the folder of the open automation, which is on
    /// and is to stay on with other triggers.
    CheckTriggers {
        adds: bool,
    },
    /// Saves the open automation with another trigger, or one fewer.
    EditTriggers {
        adds: bool,
    },
    /// Loads the automation for a timed-out run opened from history or a
    /// notification so its time limit can be edited.
    LoadForTimeLimit {
        target: TimeLimitTarget,
    },
    /// Looks at the automation's folder before saving an edited time limit.
    CheckTimeLimit,
    /// Saves an edited trigger or first-command time limit.
    SaveTimeLimit,
    /// Has the daemon look at the folder of the automation being edited, which
    /// saving it to be on would agree to.
    CheckSave,
    /// Saves which devices the automation just saved answers.
    ChooseDevices,
    /// Turns on the automation just saved.
    EnableSaved {
        /// It was on before the edit, which paused it.
        was_on: bool,
        /// It was saved without the devices chosen in the form.
        dropped_devices: bool,
    },
    /// Has the daemon look at an automation's folder again before it is
    /// confirmed, so another one put there since the button was drawn is told
    /// rather than saved.
    CheckFolder(FolderPress),
    /// Saves an automation as it is, with the folder now at its path.
    SaveFolder(FolderPress),
    /// Turns the automation on again, which that save turned off.
    ResumeFolder(FolderPress),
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
    /// The open automation's newest lifecycle receipts, read to tell whether
    /// the person agreed before to what this would start; see
    /// [`State::do_once_read`].
    Agreed {
        id: Uuid,
        action: BotAction,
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
    ViewRun(AskedRun),
    OpenRun,
    /// What the selected automation decided about permission prompts.
    Decisions {
        id: Uuid,
    },
}

/// A run the person asked to see.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum AskedRun {
    /// As a notification names it, which doesn't say whose it is.
    Noticed(crate::model::RunId),
    /// As a list of runs does.
    Listed(Uuid),
}

impl AskedRun {
    /// Asks for it again.
    fn action(self) -> Action {
        match self {
            Self::Noticed(run) => Action::InspectRun(run),
            Self::Listed(id) => Action::Run(id),
        }
    }
}

impl Pending {
    fn command(self) -> bool {
        matches!(
            self,
            Self::Save
                | Self::Resave
                | Self::CheckSave
                | Self::ChooseDevices
                | Self::EnableSaved { .. }
                | Self::Mutate
                | Self::AnswerWaiting
                | Self::Turn { .. }
                | Self::CheckTriggers { .. }
                | Self::EditTriggers { .. }
                | Self::LoadForTimeLimit { .. }
                | Self::CheckTimeLimit
                | Self::SaveTimeLimit
                | Self::OpenRun
        ) || self.folder_press().is_some()
    }

    fn mutates_time_limit(self) -> bool {
        matches!(self, Self::CheckTimeLimit | Self::SaveTimeLimit)
    }

    fn adds_trigger(self) -> bool {
        matches!(
            self,
            Self::CheckTriggers { adds: true } | Self::EditTriggers { adds: true }
        )
    }

    /// The confirmed folder it is part of saving.
    fn folder_press(self) -> Option<FolderPress> {
        match self {
            Self::CheckFolder(press) | Self::SaveFolder(press) | Self::ResumeFolder(press) => {
                Some(press)
            }
            _ => None,
        }
    }

    fn reads_list(self) -> bool {
        matches!(
            self,
            Self::List { .. } | Self::RefreshList | Self::RefreshLoadedList(_)
        )
    }

    /// Reads the open automation itself.
    fn reads_automation(self) -> bool {
        matches!(
            self,
            Self::Show { .. } | Self::Reload | Self::RefreshAutomation
        )
    }

    fn background_read(self) -> bool {
        matches!(
            self,
            Self::RefreshList
                | Self::List { append: true }
                | Self::RefreshLoadedList(_)
                | Self::PauseCause { .. }
                | Self::Agreed { .. }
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

/// Whether to remove an automation, which is asked first.
struct Confirmation {
    generation: u64,
    automation: Automation,
}

/// The account a draft's runs use.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum DraftAccount {
    /// Each run is routed as it starts, as new chats are.
    #[default]
    Auto,
    /// One of the draft's accounts, by its index there.
    Listed(usize),
    /// The saved one, which is no longer listed. Nothing replaces it unasked.
    Gone,
}

/// What is chosen for one agent, as it is kept while another is.
#[derive(Clone, Default, PartialEq, Eq)]
struct AgentSettings {
    account: DraftAccount,
    unlisted_account: Option<AccountId>,
    account_chosen: bool,
    launch: ModelSelection,
    permission: String,
}

#[derive(PartialEq, Eq)]
struct DraftValues {
    name: String,
    model: String,
    effort: Option<String>,
    permission: String,
    timezone: String,
    time: String,
    minute: String,
    cron: String,
    timeout: String,
    trigger_label: String,
    trigger_command: String,
    trigger_interval: String,
    trigger_timeout: String,
    provider: usize,
    account: DraftAccount,
    account_chosen: bool,
    target: Option<usize>,
    own_folder: bool,
    pinned: bool,
    trigger: usize,
    /// Only while something is watched.
    scope: Option<PromptScope>,
    at_once: u32,
    schedule: usize,
    weekday: usize,
    reuse: bool,
    reuse_minutes: Option<u32>,
    precheck: bool,
    prompt: String,
    command: Option<Uuid>,
    command_input: String,
    command_question: Option<String>,
    shell: String,
}

pub struct Draft {
    baseline: Option<DraftValues>,
    /// The ID a new automation is saved under each time it is sent, so that
    /// one whose reply was lost is not made twice.
    new_id: Uuid,
    base: Option<(Uuid, u64)>,
    /// The saved definition this edits, as it was at that revision.
    saved: Option<Box<Definition>>,
    /// Whether that is on, and so stays on when an edit is saved.
    enabled: bool,
    /// Whether a run it is stopped at keeps it from being turned on.
    blocked: bool,
    /// Whether the person asked to have it on once it is saved.
    enables: bool,
    /// The revision of its saved command the form showed as Save was pressed,
    /// or why it showed none. Turning it on agrees to that one alone.
    agreed_command: Result<Option<u64>, String>,
    /// The revision whose folder the daemon has looked at since Save was
    /// pressed, or the person has agreed to; and why, if it couldn't.
    folder_look: Option<(u64, Result<(), String>)>,
    /// The doubt about that folder the form tells of, which saving again
    /// agrees to.
    folder_doubt: Option<StartProblem>,
    /// What the saved command its runs follow says, once read.
    command_read: Option<CommandRead>,
    /// The linked devices whose prompts it answers. Kept beside the bot rather
    /// than in it, so they are read and saved by themselves.
    devices: devices_row::FormDevices,
    /// Whose models were last asked for; see [`State::models_to_read`].
    models_asked: Option<ModelSource>,
    /// What was sent to be saved since then, whose replies may have been lost.
    sent: Vec<Definition>,
    /// Why its last save was refused, while the automation is read again.
    refusal: Option<String>,
    /// The next save replaces an edit made elsewhere.
    replaces: bool,
    name: String,
    /// The model and reasoning effort, for the chosen provider.
    launch: ModelSelection,
    permission: String,
    timezone: String,
    /// The saved automation's timezone exactly as stored. The daemon treats
    /// any change in its spelling as a material edit, so the same zone typed
    /// in another case saves this string unchanged.
    loaded_timezone: Option<String>,
    time: String,
    minute: String,
    cron: String,
    timeout: String,
    show_timeout: bool,
    trigger_label: String,
    trigger_command: String,
    trigger_interval: String,
    trigger_timeout: String,
    show_trigger_timeout: bool,
    provider: usize,
    account: DraftAccount,
    /// The one meant by [`DraftAccount::Gone`] where it isn't the saved one:
    /// chosen before the window went, and no longer listed.
    unlisted_account: Option<AccountId>,
    /// Whether that was picked for it here or before, rather than only saved
    /// with it; see [`Definition::account_chosen`].
    account_chosen: bool,
    /// What was chosen for the agents it had before, by their index, so that
    /// going back to one before saving finds that again.
    left_agents: BTreeMap<usize, AgentSettings>,
    /// What the agent it has came with, where nobody chose or saved that for
    /// it: the defaults of a new draft, or what the agent before had too.
    came_with: Option<AgentSettings>,
    /// Where it ran when its trigger was last changed from one that watches
    /// projects, so that changing it back keeps what it watched.
    left_watching: Option<Option<Place>>,
    /// The checkout of the project chosen, which stays while none is; see
    /// [`Draft::working_target`].
    target: Option<usize>,
    /// Whether it has no project, unless it watches something: then `scope`
    /// says.
    project_agnostic: bool,
    /// The checkout it was saved with where every project's events start it.
    kept_checkout: Option<usize>,
    /// Whether its runs work there while every project's events start it.
    in_kept_checkout: bool,
    /// The checkout it was saved with, which the form goes on offering.
    loaded_checkout: Option<usize>,
    /// The same, where that is no longer listed.
    gone_checkout: Option<usize>,
    pinned: bool,
    extra_triggers: Vec<When>,
    /// Which trigger is which, the first one's and then the others', as saved.
    trigger_ids: Vec<TriggerId>,
    last_trigger_id: TriggerId,
    /// What starts its runs: an index into [`KINDS`].
    trigger: usize,
    /// The same as it was read, which may be one of its others too.
    loaded_trigger: usize,
    /// Where the event that starts it may happen, when one does: whose
    /// prompts it answers, whose merges start it, or whose items it takes.
    scope: PromptScope,
    /// How many items of the steward queue it works on at once.
    at_once: u32,
    schedule: usize,
    weekday: usize,
    reuse: bool,
    /// How long its agent stays for the next run, when it reuses one.
    reuse_minutes: Option<u32>,
    precheck: bool,
    /// The built-in it began as, which saving keeps.
    builtin: Option<builtin::Reference>,
    prompt: text_editor::Content<cosmic::Renderer>,
    /// The saved command its runs follow instead of `prompt`, while what
    /// starts it lets one; see [`Draft::runs_command`].
    command: Option<Uuid>,
    /// What it is called, which names an automation nobody named.
    command_name: String,
    /// What that command asks for.
    command_input: String,
    /// The question that answers, as the command put it.
    command_question: Option<String>,
    /// Whether the person has put the cursor somewhere in the prompt.
    cursor_placed: bool,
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
            new_id: Uuid::new_v4(),
            base: None,
            saved: None,
            enabled: false,
            blocked: false,
            enables: false,
            agreed_command: Ok(None),
            folder_look: None,
            folder_doubt: None,
            command_read: None,
            devices: Default::default(),
            models_asked: None,
            sent: Vec::new(),
            refusal: None,
            replaces: false,
            name: String::new(),
            launch: ModelSelection::default(),
            permission: String::new(),
            timezone: own_timezone(),
            loaded_timezone: None,
            time: clock_time(9, 0),
            minute: "0".into(),
            cron: "0 9 * * 1-5".into(),
            timeout: DEFAULT_TIMEOUT_TEXT.into(),
            show_timeout: false,
            trigger_label: String::new(),
            trigger_command: String::new(),
            trigger_interval: "60".into(),
            trigger_timeout: DEFAULT_TIMEOUT_TEXT.into(),
            show_trigger_timeout: false,
            provider: 0,
            account: DraftAccount::Auto,
            unlisted_account: None,
            account_chosen: false,
            left_agents: BTreeMap::new(),
            came_with: Some(AgentSettings::default()),
            left_watching: None,
            target: (!targets.is_empty()).then_some(0),
            project_agnostic: targets.is_empty(),
            kept_checkout: None,
            in_kept_checkout: false,
            loaded_checkout: None,
            gone_checkout: None,
            pinned: false,
            extra_triggers: Vec::new(),
            trigger_ids: Vec::new(),
            last_trigger_id: 0,
            trigger: 0,
            loaded_trigger: 0,
            scope: PromptScope::default(),
            at_once: 1,
            builtin: None,
            schedule: 1,
            weekday: 0,
            reuse: false,
            reuse_minutes: None,
            precheck: false,
            prompt: text_editor::Content::new(),
            command: None,
            command_name: String::new(),
            command_input: String::new(),
            command_question: None,
            cursor_placed: false,
            shell: text_editor::Content::new(),
            targets: targets.to_vec(),
            accounts: accounts.to_vec(),
            surface: Surface::Chat,
        };
        if let Some(automation) = existing {
            value.base = Some((automation.id, automation.revision));
            value.saved = Some(Box::new(automation.definition.clone()));
            value.enabled = automation.enabled;
            value.blocked = automation.blocked.is_some();
            value.fill(&automation.definition);
        }
        value.baseline = Some(value.values());
        value
    }

    /// Shows `definition` in the draft's fields.
    fn fill(&mut self, definition: &Definition) {
        self.surface = definition.agent.surface;
        self.left_agents.clear();
        self.came_with = None;
        self.name = definition.name.clone();
        self.launch = ModelSelection::saved(
            definition.agent.model.as_deref(),
            definition.agent.reasoning_effort.as_deref(),
        );
        self.permission = definition.agent.permission_mode.clone().unwrap_or_default();
        self.provider = provider_index(definition.agent.provider).unwrap_or_default();
        self.account = match &definition.agent.account {
            None => DraftAccount::Auto,
            Some(saved) => self
                .accounts
                .iter()
                .position(|entry| entry.id == *saved)
                .map_or(DraftAccount::Gone, DraftAccount::Listed),
        };
        self.account_chosen = definition.account_chosen;
        self.project_agnostic = definition.bot.project_agnostic;
        self.pinned = definition.bot.pinned;
        self.extra_triggers = definition.bot.extra_triggers.clone();
        self.trigger_ids = definition.bot.trigger_ids.clone();
        self.last_trigger_id = definition.bot.last_trigger_id;
        self.target = self
            .targets
            .iter()
            .position(|entry| entry.target == definition.agent.target);
        // A removed worktree remains visible as the old choice, but its
        // next save/enable is revalidated by the daemon and can fail.
        if self.target.is_none() && !self.project_agnostic {
            self.target = Some(self.targets.len());
            // A project's directories all start work on its own accounts.
            let (project, defaults, own, may_leave) = self
                .targets
                .iter()
                .find(|entry| entry.target.repository == definition.agent.target.repository)
                .map_or_else(
                    || {
                        let checkout = crate::workspace_model::primary_checkout(
                            &definition.agent.target.repository,
                        );
                        // Its only checkout goes unlisted, so the project
                        // says that it is gone.
                        (
                            format!("{} (no longer listed)", folder_name(checkout)),
                            BTreeMap::new(),
                            BTreeSet::new(),
                            Arc::default(),
                        )
                    },
                    |entry| {
                        (
                            entry.project.clone(),
                            entry.defaults.clone(),
                            entry.own.clone(),
                            Arc::clone(&entry.may_leave),
                        )
                    },
                );
            let checkout = self
                .targets
                .iter()
                .find(|entry| entry.target.directory == definition.agent.target.directory);
            if checkout.is_none() {
                self.gone_checkout = self.target;
            }
            let label = checkout.map_or_else(
                || {
                    format!(
                        "{} (no longer listed)",
                        folder_name(&definition.agent.target.directory)
                    )
                },
                // The checkout is there; what differs is where its runs show.
                |entry| {
                    format!(
                        "{}, {}",
                        entry.label,
                        if definition.agent.target.channel().is_some() {
                            "in a chosen channel"
                        } else {
                            "shown with its worktree"
                        }
                    )
                },
            );
            self.targets.push(TargetChoice {
                project,
                label,
                main: false,
                target: definition.agent.target.clone(),
                defaults,
                own,
                may_leave,
            });
        }
        self.loaded_checkout = self.target;
        self.in_kept_checkout = definition.when.scope() == Some(PromptScope::Everywhere)
            && !definition.bot.project_agnostic;
        self.kept_checkout = self.target.filter(|_| self.in_kept_checkout);
        self.reuse = definition.session_mode == SessionMode::Reuse;
        self.reuse_minutes = definition.reuse_minutes;
        self.prompt = text_editor::Content::with_text(&definition.prompt);
        self.command = definition.command.as_ref().map(|command| command.id);
        self.command_name = definition
            .command
            .as_ref()
            .map(|command| command.name.clone())
            .unwrap_or_default();
        self.command_input = definition
            .command
            .as_ref()
            .and_then(|command| command.input.clone())
            .unwrap_or_default();
        self.command_question = definition
            .command
            .as_ref()
            .and_then(|command| command.question.clone());
        self.builtin = definition.builtin.clone();
        self.precheck = definition.precheck.is_some();
        self.show_timeout = false;
        if let Some(precheck) = &definition.precheck {
            self.shell = text_editor::Content::with_text(&precheck.command);
            self.timeout = precheck.timeout_seconds.to_string();
            self.show_timeout =
                precheck.timeout_seconds != crate::automations::DEFAULT_PRECHECK_SECONDS;
        }
        self.show_trigger_timeout = false;
        self.loaded_trigger = triggers::kind(&definition.when);
        let schedule = match &definition.when {
            When::Schedule(schedule) => schedule,
            When::PermissionPrompt { scope } => {
                self.trigger = PERMISSION_PROMPT;
                self.scope = *scope;
                return;
            }
            When::PullRequestMerged { scope } => {
                self.trigger = PULL_REQUEST_MERGED;
                self.scope = *scope;
                return;
            }
            When::External { label } => {
                self.trigger = EXTERNAL_TRIGGER;
                self.trigger_label = label.clone().unwrap_or_default();
                return;
            }
            When::ShellCommand {
                command,
                interval_seconds,
                timeout_seconds,
            } => {
                self.trigger = SHELL_COMMAND_TRIGGER;
                self.trigger_command = command.clone();
                self.trigger_interval = interval_seconds.to_string();
                self.trigger_timeout = timeout_seconds.to_string();
                self.show_trigger_timeout =
                    *timeout_seconds != crate::automations::DEFAULT_PRECHECK_SECONDS;
                return;
            }
            When::StewardQueue { scope, at_once } => {
                self.trigger = STEWARD_QUEUE;
                self.scope = *scope;
                self.at_once = *at_once;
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
                self.time = clock_time(*hour, *minute);
            }
            SchedulePattern::Weekdays { hour, minute } => {
                self.schedule = 2;
                self.time = clock_time(*hour, *minute);
            }
            SchedulePattern::Weekly {
                weekday,
                hour,
                minute,
            } => {
                self.schedule = 3;
                self.weekday = usize::from(*weekday).saturating_sub(1);
                self.time = clock_time(*hour, *minute);
            }
            SchedulePattern::Cron { expression } => {
                self.schedule = 4;
                self.cron = expression.clone();
            }
        }
    }

    /// Starts a new draft on the provider at `index` rather than the first,
    /// as though it had opened there: nothing is yet changed.
    fn start_on(&mut self, index: usize) {
        self.provider = index;
        self.launch = ModelSelection::default();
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
            time: self.time.clone(),
            minute: self.minute.clone(),
            cron: self.cron.clone(),
            timeout: self.timeout.clone(),
            trigger_label: self.trigger_label.clone(),
            trigger_command: self.trigger_command.clone(),
            trigger_interval: self.trigger_interval.clone(),
            trigger_timeout: self.trigger_timeout.clone(),
            provider: self.provider,
            account: self.account,
            account_chosen: self.account_chosen,
            target: self.working_target(),
            own_folder: self.has_own_folder(),
            pinned: self.pinned,
            trigger: self.trigger,
            scope: self.watches().then_some(self.scope),
            at_once: self.at_once,
            schedule: self.schedule,
            weekday: self.weekday,
            reuse: self.reuse,
            // One left from another choice is not saved without it.
            reuse_minutes: self.reuse_minutes.filter(|_| self.reuse),
            precheck: self.precheck,
            prompt: self.prompt.text(),
            command: self.command,
            command_input: self.command_input.clone(),
            command_question: self.command_question.clone(),
            shell: self.shell.text(),
        }
    }
    /// The reuse times offered: [`REUSE_TIMES`], with the saved and chosen
    /// times when neither is among them, shortest first and no limit last.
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
        times.sort_by_key(|time| (time.is_none(), *time));
        times
    }

    /// The first target of each project offered, by which the editor lists
    /// the projects.
    fn projects(&self) -> Vec<usize> {
        let mut seen = BTreeSet::new();
        (0..self.targets.len())
            .filter(|index| seen.insert(&self.targets[*index].target.repository))
            .collect()
    }

    /// The targets in the chosen one's project.
    fn project_targets(&self) -> Vec<usize> {
        let Some(chosen) = self.target.and_then(|index| self.targets.get(index)) else {
            return Vec::new();
        };
        (0..self.targets.len())
            .filter(|index| self.targets[*index].target.repository == chosen.target.repository)
            .collect()
    }

    /// The checkouts to choose from in that project, which are one when there
    /// is nothing to choose: its main one, and the one this was saved in. In
    /// a project without a main one, all.
    fn checkout_choices(&self) -> Vec<usize> {
        let mut choices = self.project_targets();
        if choices.iter().any(|index| self.targets[*index].main) {
            choices.retain(|index| {
                self.targets[*index].main
                    || [self.target, self.loaded_checkout].contains(&Some(*index))
            });
        }
        choices
    }

    /// Whether events of projects start it, so that whose do is to be chosen.
    fn watches(&self) -> bool {
        self.answers_prompts() || self.runs_on_merges() || self.stewards()
    }

    fn watches_every_project(&self) -> bool {
        self.watches() && self.scope == PromptScope::Everywhere
    }

    /// Whether its runs work in a folder of the automation's own, rather than
    /// in a project.
    fn has_own_folder(&self) -> bool {
        if self.watches() {
            self.watches_every_project() && !self.in_kept_checkout
        } else {
            self.project_agnostic
        }
    }

    /// The target its runs work in; none in a folder of its own, or while no
    /// project is chosen.
    fn working_target(&self) -> Option<usize> {
        if self.has_own_folder() {
            None
        } else if self.watches_every_project() {
            self.kept_checkout
        } else {
            self.target
        }
        .filter(|index| *index < self.targets.len())
    }

    /// The places the editor offers, with what each is called.
    fn places(&self) -> Vec<(String, Place)> {
        let own = if self.watches() {
            "Every project"
        } else {
            "None"
        };
        let mut places = Vec::new();
        match self.kept_checkout.filter(|_| self.watches()) {
            // Its agent has no work there, so where it runs is no choice to make
            // while it can start there.
            Some(kept) if self.only_answers_prompts() && self.gone_checkout != Some(kept) => {
                places.push((own.to_owned(), Place::KeptCheckout));
            }
            kept => {
                places.push((own.to_owned(), Place::OwnFolder));
                if let Some(kept) = kept {
                    let kept = &self.targets[kept];
                    let main = crate::workspace_model::primary_checkout(&kept.target.repository);
                    places.push((
                        if kept.target.directory == main {
                            format!("{own}, working in {}", kept.project)
                        } else {
                            format!("{own}, working in {}, {}", kept.project, kept.label)
                        },
                        Place::KeptCheckout,
                    ));
                }
            }
        }
        let projects = self.projects();
        places.extend(projects.iter().map(|index| {
            let choice = &self.targets[*index];
            let same = projects
                .iter()
                .filter(|other| self.targets[**other].project == choice.project)
                .count();
            let name = if same > 1 {
                format!(
                    "{} ({})",
                    choice.project,
                    crate::ui_controls::display_path(crate::workspace_model::primary_checkout(
                        &choice.target.repository
                    ))
                )
            } else {
                choice.project.clone()
            };
            (name, Place::Project(*index))
        }));
        places
    }

    /// The one of [`Self::places`] it has; none while its project has to be
    /// chosen again.
    fn place(&self) -> Option<Place> {
        if self.has_own_folder() {
            Some(Place::OwnFolder)
        } else if self.watches_every_project() {
            self.working_target().map(|_| Place::KeptCheckout)
        } else {
            self.project_targets().first().copied().map(Place::Project)
        }
    }

    /// Starts it another way, in the project it has.
    fn choose_trigger(&mut self, index: usize) {
        let (watched, place) = (self.watches(), self.place());
        self.trigger = index;
        if watched == self.watches() {
            return;
        }
        if watched {
            if self.scope == PromptScope::Project {
                self.project_agnostic = false;
            }
            self.left_watching = Some(self.place());
        } else if self.left_watching.take() != Some(place) {
            self.scope = if self.project_agnostic {
                PromptScope::Everywhere
            } else {
                PromptScope::Project
            };
        }
    }

    fn choose_place(&mut self, place: Place) {
        let watches = self.watches();
        match place {
            Place::OwnFolder | Place::KeptCheckout if watches => {
                self.scope = PromptScope::Everywhere;
                self.in_kept_checkout = place == Place::KeptCheckout;
            }
            Place::OwnFolder => self.project_agnostic = true,
            // Offered only where something is watched.
            Place::KeptCheckout => {}
            Place::Project(index) => {
                // The project it is already in keeps the worktree chosen, and
                // the one it was saved in has its own again.
                if !self.project_targets().contains(&index) {
                    self.target = Some(index);
                    let own = self
                        .loaded_checkout
                        .filter(|own| self.project_targets().contains(own));
                    self.target = own.or(self.target);
                }
                if watches {
                    self.scope = PromptScope::Project;
                } else {
                    self.project_agnostic = false;
                }
            }
        }
    }

    /// Whether it is to be on once saved: the person asked for that, or it is
    /// on and stays so.
    fn turns_on(&self) -> bool {
        self.enables || self.enabled
    }

    /// What the daemon found of its folder at the revision it is based on.
    fn folder_look(&self) -> Option<&Result<(), String>> {
        let (_, base) = self.base?;
        self.folder_look
            .as_ref()
            .filter(|(revision, _)| *revision == base)
            .map(|(_, looked)| looked)
    }

    /// `definition` as the daemon settles it before saving.
    fn settled(&self, mut definition: Definition) -> Definition {
        definition.settle_account(self.saved.as_deref());
        definition
    }

    /// Whether saving it pauses one that is on, since what its command says
    /// couldn't be shown.
    fn pauses_unread(&self, models: &Models, commands: &[commands::Summary]) -> bool {
        self.enabled
            && !self.reads_command()
            && self.shown_command(commands).is_err()
            && self.saved.as_ref().is_some_and(|saved| {
                self.definition(models, commands)
                    .is_ok_and(|edited| !self.settled(edited).same_execution_as(saved))
            })
    }

    /// Whether saving may turn it on, which one already on needs no button
    /// for.
    fn offers_enable(&self) -> bool {
        !self.enabled && !self.blocked
    }

    /// What the saved command its runs follow says, as the form shows it, or
    /// why it doesn't.
    fn command_text(
        &self,
        commands: &[commands::Summary],
    ) -> Option<Result<&commands::Command, &str>> {
        const REMOVED: &str = "That command was removed. Choose another";
        let id = self.runs_command()?;
        match self.command_read.as_ref().filter(|read| read.id == id) {
            Some(read) => read
                .text
                .as_ref()
                .map(|text| text.as_deref().map_err(String::as_str)),
            None => (!commands.is_empty() && !commands.iter().any(|command| command.id == id))
                .then_some(Err(REMOVED)),
        }
    }

    fn reads_command(&self) -> bool {
        self.runs_command().is_some_and(|id| {
            self.command_read
                .as_ref()
                .is_some_and(|read| read.id == id && read.text.is_none())
        })
    }

    /// The revision of the saved command its runs follow that the person
    /// could read in the form: none without one.
    fn shown_command(&self, commands: &[commands::Summary]) -> Result<Option<u64>, String> {
        if self.runs_command().is_none() {
            return Ok(None);
        }
        match self.command_text(commands) {
            Some(Ok(command)) => Ok(Some(command.revision)),
            Some(Err(why)) => Err(why.to_owned()),
            None => Err("What its command says couldn't be shown before it was saved.".into()),
        }
    }

    /// The permissions its agent can start with, as a definition names them.
    fn permission_choices(&self) -> Vec<String> {
        let saved = self
            .baseline
            .as_ref()
            .filter(|values| values.provider == self.provider)
            .map(|values| &values.permission);
        crate::launch_form::permission_choices(
            provider(self.provider),
            saved.into_iter().chain([&self.permission]),
        )
    }

    /// Whether a permission prompt starts its runs, rather than a schedule.
    fn answers_prompts(&self) -> bool {
        self.trigger == PERMISSION_PROMPT
    }

    /// Whether the app event chosen to start it does so already, which would
    /// answer or work on the same twice.
    fn repeats_trigger(&self) -> bool {
        self.watches()
            && self.trigger != self.loaded_trigger
            && self
                .extra_triggers
                .iter()
                .any(|when| triggers::kind(when) == self.trigger)
    }

    /// Whether saving would remove triggers that it has, as restoring a
    /// built-in's default does.
    fn drops_triggers(&self) -> bool {
        self.extra_triggers.is_empty()
            && self
                .saved
                .as_ref()
                .is_some_and(|saved| !saved.bot.extra_triggers.is_empty())
    }

    /// Whether a permission prompt starts any of its runs.
    fn answers_any_prompts(&self) -> bool {
        self.answers_prompts() || self.extra_triggers.iter().any(When::answers_prompts)
    }

    /// Whether nothing but permission prompts starts it, so that its agent has
    /// no work where it runs.
    fn only_answers_prompts(&self) -> bool {
        self.answers_prompts() && self.extra_triggers.iter().all(When::answers_prompts)
    }

    /// Whether the steward queue starts any of its runs.
    fn takes_items(&self) -> bool {
        self.stewards() || self.extra_triggers.iter().any(When::stewards)
    }

    /// What becomes of its runs while one waits for an answer.
    fn while_asking(&self) -> &'static str {
        Meanwhile::said(self.trigger_kinds().map(Meanwhile::of))
    }

    /// The kind of each trigger that starts its runs.
    fn trigger_kinds(&self) -> impl Iterator<Item = usize> {
        let others = self.extra_triggers.iter().map(triggers::kind);
        std::iter::once(self.trigger).chain(others)
    }

    /// Whether a worktree's pull request merging starts its runs.
    fn runs_on_merges(&self) -> bool {
        self.trigger == PULL_REQUEST_MERGED
    }

    /// Whether items of the steward queue start its runs.
    fn stewards(&self) -> bool {
        self.trigger == STEWARD_QUEUE
    }

    /// Whether an external / CLI push trigger starts its runs.
    fn is_external(&self) -> bool {
        self.trigger == EXTERNAL_TRIGGER
    }

    /// Whether an arbitrary shell command trigger starts its runs.
    fn is_shell_command(&self) -> bool {
        self.trigger == SHELL_COMMAND_TRIGGER
    }

    /// Whether its runs may follow a saved command, as the daemon has it: one
    /// that a schedule or a merge starts, whatever else does.
    fn takes_command(&self) -> bool {
        self.trigger_kinds()
            .any(|kind| kind == 0 || kind == PULL_REQUEST_MERGED)
            && !self.answers_any_prompts()
            && !self.takes_items()
    }

    /// The saved command its runs follow, if they follow one.
    fn runs_command(&self) -> Option<Uuid> {
        self.command.filter(|_| self.takes_command())
    }

    /// The answer to `question`, which the chosen command asks: none while
    /// what is here answers something it asked before.
    fn command_answer(&self, question: &str) -> &str {
        if self.command_question.as_deref() == Some(question) {
            &self.command_input
        } else {
            ""
        }
    }

    /// The saved command `id` as its runs would follow it: on what is typed
    /// here, where it asks for something. One no longer among `commands`
    /// stays as it was saved.
    fn command_choice(
        &self,
        id: Uuid,
        commands: &[commands::Summary],
    ) -> Result<CommandChoice, String> {
        let Some(command) = commands.iter().find(|command| command.id == id) else {
            return self
                .saved_command(id)
                .cloned()
                .ok_or_else(|| "That command was removed. Choose another".into());
        };
        let input = match &command.input_label {
            Some(label) => match self.command_answer(label) {
                answer if answer.trim().is_empty() => {
                    return Err(format!("Fill in “{label}”, which the command asks for"));
                }
                answer => Some(answer.to_owned()),
            },
            None => None,
        };
        Ok(CommandChoice {
            id,
            name: command.name.clone(),
            // The daemon says which it saved.
            revision: None,
            question: command.input_label.clone(),
            input,
        })
    }

    /// The saved command `id` as the automation being edited has it.
    fn saved_command(&self, id: Uuid) -> Option<&CommandChoice> {
        self.saved
            .as_deref()?
            .command
            .as_ref()
            .filter(|command| command.id == id)
    }

    /// Whether its runs may go on in one agent. Each item of the steward
    /// queue is other work, in another folder.
    fn reuses(&self) -> bool {
        self.reuse && !self.takes_items()
    }

    /// Whether a command may decide if a run starts. One would only keep a
    /// permission request waiting, and would take an item off the queue
    /// before it is known whether anything runs.
    fn takes_precheck(&self) -> bool {
        !self.answers_any_prompts() && !self.takes_items()
    }

    /// A new automation from the built-in `key`'s current default on
    /// `provider`, in the first target offered.
    fn from_builtin(
        targets: &[TargetChoice],
        accounts: &[AccountChoice],
        key: &str,
        provider: Provider,
    ) -> Option<Self> {
        let mut draft = Self::new(targets, accounts, None);
        let target = targets.first()?.target.clone();
        draft.fill(&builtin::default_for(key, target, provider)?);
        draft.baseline = Some(draft.values());
        Some(draft)
    }

    /// Shows the built-in's current default in place of the person's edits,
    /// keeping where it runs, its account, how it is shown and a reuse time
    /// the person chose, as an upgrade would. It runs on `runs_on`. Saving it is
    /// the restore.
    fn restore_default(&mut self, runs_on: Provider) -> bool {
        let Some(reference) = self.builtin.clone() else {
            return false;
        };
        let own_folder = self.has_own_folder();
        let target = if own_folder {
            self.saved.as_ref().map(|saved| saved.agent.target.clone())
        } else {
            self.working_target()
                .map(|index| self.targets[index].target.clone())
        };
        let Some(target) = target else {
            return false;
        };
        let default = builtin::default_for(&reference.key, target.clone(), runs_on);
        let Some(mut default) = default else {
            return false;
        };
        let reuse_minutes =
            builtin::chose_reuse_time(&reference, target, self.reuse, self.reuse_minutes)
                .then_some(self.reuse_minutes);
        let (account, chosen) = (self.account, self.account_chosen);
        let provider = self.provider;
        default.bot.pinned = self.pinned;
        default.bot.project_agnostic = own_folder;
        self.fill(&default);
        // An account belongs to one provider.
        if self.provider == provider {
            self.account = account;
            self.account_chosen = chosen;
        }
        if let Some(minutes) = reuse_minutes
            && self.reuse
        {
            self.reuse_minutes = minutes;
        }
        true
    }

    /// The name typed, or else the one suggested from the instructions.
    fn effective_name(&self) -> String {
        match self.name.trim() {
            "" => self.suggested_name(),
            name => name.into(),
        }
    }

    /// A name made of how the instructions begin, or the saved command's, so
    /// that one needn't be typed; empty while they are.
    fn suggested_name(&self) -> String {
        if self.runs_command().is_some() {
            return self.command_name.clone();
        }
        self.prompt
            .lines()
            .map(|line| name_from(&line.text))
            .find(|name| !name.is_empty())
            .unwrap_or_default()
    }

    fn dirty(&self) -> bool {
        self.baseline
            .as_ref()
            .is_some_and(|baseline| self.values() != *baseline)
            || self.changes_devices()
    }

    fn shows_trigger_timeout(&self) -> bool {
        self.show_trigger_timeout || self.trigger_timeout.trim() != DEFAULT_TIMEOUT_TEXT
    }

    fn shows_precheck_timeout(&self) -> bool {
        self.show_timeout || self.timeout.trim() != DEFAULT_TIMEOUT_TEXT
    }

    /// The timezones to choose from, which are one when there is nothing to
    /// choose: this computer's, then any other that this was saved with or is
    /// set to and that keeps another clock.
    fn timezone_choices(&self) -> Vec<String> {
        let mut choices = vec![own_timezone()];
        for zone in [self.loaded_timezone.as_deref(), Some(&self.timezone)] {
            let Some(zone) = zone.filter(|zone| !same_clock(zone, &choices[0])) else {
                continue;
            };
            if !choices.iter().any(|choice| choice == zone) {
                choices.push(zone.to_owned());
            }
        }
        choices
    }

    /// What is chosen for the agent it has.
    fn agent_settings(&self) -> AgentSettings {
        AgentSettings {
            account: self.account,
            unlisted_account: self.unlisted_account.clone(),
            account_chosen: self.account_chosen,
            launch: self.launch.clone(),
            permission: self.permission.clone(),
        }
    }

    /// Gives it the agent at `index` with those `settings`.
    fn set_agent(&mut self, index: usize, settings: AgentSettings) {
        self.provider = index;
        self.account = settings.account;
        self.unlisted_account = settings.unlisted_account;
        self.account_chosen = settings.account_chosen;
        self.launch = settings.launch;
        self.permission = settings.permission;
    }

    /// Sets aside what is chosen for the agent it has, before another takes
    /// its place, unless nothing was: only what it came with.
    fn leave_agent(&mut self) -> AgentSettings {
        let left = self.agent_settings();
        if self.came_with.take().as_ref() != Some(&left) {
            self.left_agents.insert(self.provider, left.clone());
        }
        left
    }

    /// Someone picks the agent at `index`. What was chosen for it here before
    /// comes back. Another starts on Auto, and keeps the model, effort and
    /// permissions of the last one where it has the same.
    fn choose_agent(&mut self, index: usize, models: &Models) {
        if index == self.provider {
            return;
        }
        let before = provider(self.provider);
        let left = self.leave_agent();
        if let Some(settings) = self.left_agents.remove(&index) {
            self.set_agent(index, settings);
            return;
        }
        self.set_agent(index, AgentSettings::default());
        let agent = provider(index);
        if !left.launch.custom
            && let Some(model) = left.launch.listed(self.models(models))
        {
            self.launch = ModelSelection::default().resumed(
                model.id.clone(),
                false,
                left.launch
                    .effort
                    .filter(|effort| model.reasoning.contains(effort)),
            );
        }
        if let Some(mode) = optional(&left.permission) {
            // Each agent has its own names for them, and one name may mean
            // another thing to another agent. What people see says which.
            let label = permission_label(before, Some(&mode));
            self.permission = crate::chat::permission_mode::unattended_modes(agent)
                .into_iter()
                .find(|offered| permission_label(agent, Some(offered)) == label)
                .unwrap_or_default();
        }
        self.came_with = Some(self.agent_settings());
    }

    /// Whether the agent it has can be given `account`, which belongs to one.
    fn offers_account(&self, account: DraftAccount) -> bool {
        match account {
            DraftAccount::Auto => true,
            DraftAccount::Listed(listed) => self
                .accounts
                .get(listed)
                .is_some_and(|account| account.provider == provider(self.provider)),
            DraftAccount::Gone => false,
        }
    }

    /// Someone picks `account` here, even the one it already has.
    fn choose_account(&mut self, account: DraftAccount) {
        self.account = account;
        self.account_chosen = account != DraftAccount::Auto;
    }

    /// Whether its runs may leave the account it names, which nobody is known
    /// to have chosen for it.
    fn may_leave_account(&self) -> bool {
        let DraftAccount::Listed(account) = self.account else {
            return false;
        };
        !self.account_chosen
            && self
                .working_target()
                .map(|index| &self.targets[index])
                .zip(self.accounts.get(account))
                .is_some_and(|(target, account)| target.may_leave.contains(&account.id))
    }

    /// The account its target starts the chosen provider's work on.
    fn default_account(&self) -> Option<&AccountId> {
        self.targets[self.working_target()?]
            .defaults
            .get(&provider(self.provider))
    }

    /// Which account its runs use under Auto: the project's, or else the one
    /// chosen for new chats while that has usage. Nothing where that can't be
    /// said yet.
    fn auto_account(&self) -> Option<String> {
        let agent = provider(self.provider);
        // It signs in by itself, so it has no accounts to tell apart.
        if agent == Provider::Omp {
            return None;
        }
        let target = self.working_target().map(|index| &self.targets[index]);
        if target.is_none() && !self.has_own_folder() {
            return None;
        }
        if let Some(target) = target {
            // Unknown for a project that isn't open, which may have its own.
            let id = target.defaults.get(&agent)?;
            if target.own.contains(&agent) {
                let account = self.accounts.iter().find(|account| account.id == *id)?;
                return Some(format!(
                    "Runs use {}, this project’s account.",
                    account.label
                ));
            }
        }
        let accounts: Vec<_> = self
            .accounts
            .iter()
            .filter(|account| account.provider == agent)
            .collect();
        match accounts.as_slice() {
            [] => None,
            [only] => Some(format!("Runs use {}.", only.label)),
            several => Some(match several.iter().find(|account| account.new_chats) {
                Some(first) => format!(
                    "Runs use {}, or another account while it’s out of usage.",
                    first.label
                ),
                None => "Each run uses whichever account has the most usage to spare.".into(),
            }),
        }
    }

    /// Whether its runs would use another account than the one it was opened
    /// with, whose models may take other efforts. A project's checkouts all
    /// use the same ones.
    fn moved_account(&self) -> bool {
        let project = |target: Option<usize>| {
            target
                .and_then(|index| self.targets.get(index))
                .map(|target| &target.target.repository)
        };
        self.baseline.as_ref().is_some_and(|baseline| {
            baseline.account != self.account
                || self.account == DraftAccount::Auto
                    && project(baseline.target) != project(self.working_target())
        })
    }

    /// The models its runs can choose from: those of the account it names, or
    /// of its target's own under Auto.
    fn models<'a>(&self, models: &'a Models) -> &'a [crate::chat::Model] {
        models.of(provider(self.provider), self.models_account())
    }

    /// The account whose models those are, where that is known.
    fn models_account(&self) -> Option<&AccountId> {
        match self.account {
            DraftAccount::Listed(index) => self.accounts.get(index).map(|account| &account.id),
            DraftAccount::Auto => self.default_account(),
            DraftAccount::Gone => None,
        }
    }

    /// The accounts of its agent to choose from, cagents' choice first. None
    /// where there is nothing to choose: it has one account at most, and isn't
    /// kept to it.
    fn account_choices(&self) -> Option<Vec<DraftAccount>> {
        let accounts = (0..self.accounts.len())
            .map(DraftAccount::Listed)
            .filter(|account| self.offers_account(*account));
        let choices: Vec<_> = std::iter::once(DraftAccount::Auto)
            .chain(accounts)
            .collect();
        let was_kept = self.baseline.as_ref().is_some_and(|baseline| {
            baseline.provider == self.provider && baseline.account != DraftAccount::Auto
        });
        (choices.len() > 2 || was_kept || self.account != DraftAccount::Auto).then_some(choices)
    }

    /// Validates the shell-command trigger fields as entered.
    fn shell_command_when(&self) -> Result<When, String> {
        let command = self.trigger_command.clone();
        if command.trim().is_empty() {
            return Err("Enter the trigger command".into());
        }
        if command.len() > crate::automations::MAX_PRECHECK_BYTES || command.contains('\0') {
            return Err(format!(
                "The trigger command must fit in {} bytes, without NUL characters",
                crate::automations::MAX_PRECHECK_BYTES
            ));
        }
        let interval_seconds = self
            .trigger_interval
            .trim()
            .parse::<u32>()
            .ok()
            .filter(|s| {
                (crate::automations::MIN_COMMAND_TRIGGER_INTERVAL_SECONDS
                    ..=crate::automations::MAX_COMMAND_TRIGGER_INTERVAL_SECONDS)
                    .contains(s)
            })
            .ok_or_else(|| {
                format!(
                    "Enter how often to run the command, from {} to {} seconds",
                    crate::automations::MIN_COMMAND_TRIGGER_INTERVAL_SECONDS,
                    crate::automations::MAX_COMMAND_TRIGGER_INTERVAL_SECONDS
                )
            })?;
        let timeout_seconds = self
            .trigger_timeout
            .trim()
            .parse::<u32>()
            .ok()
            .filter(|s| (1..=crate::automations::MAX_PRECHECK_SECONDS).contains(s))
            .ok_or_else(|| {
                format!(
                    "Enter how long the command may take, from 1 to {} seconds",
                    crate::automations::MAX_PRECHECK_SECONDS
                )
            })?;
        Ok(When::ShellCommand {
            command,
            interval_seconds,
            timeout_seconds,
        })
    }

    #[cfg(test)]
    fn efforts(&self, models: &Models) -> Vec<String> {
        self.launch.efforts(self.models(models))
    }

    fn choose_model(&mut self, choice: ModelChoice, models: &Models) {
        let models = self.models(models);
        self.launch.choose(choice, models);
    }

    /// How often and when it runs, as entered.
    fn pattern(&self) -> Result<SchedulePattern, String> {
        let time =
            || parse_time(&self.time).ok_or("Enter a time, such as 9:30 or 21:30".to_owned());
        let pattern = match self.schedule {
            0 => SchedulePattern::Hourly {
                minute: self
                    .minute
                    .trim()
                    .parse::<u8>()
                    .ok()
                    .filter(|minute| *minute < 60)
                    .ok_or("Enter how many minutes past the hour, from 0 to 59")?,
            },
            1 => {
                let (hour, minute) = time()?;
                SchedulePattern::Daily { hour, minute }
            }
            2 => {
                let (hour, minute) = time()?;
                SchedulePattern::Weekdays { hour, minute }
            }
            3 => {
                let (hour, minute) = time()?;
                SchedulePattern::Weekly {
                    weekday: self.weekday as u8 + 1,
                    hour,
                    minute,
                }
            }
            _ => SchedulePattern::Cron {
                expression: self.cron.clone(),
            },
        };
        pattern.expression()?;
        Ok(pattern)
    }

    /// The schedule as entered, with a timezone the database knows. The daemon
    /// checks the same again when saving.
    fn schedule(&self) -> Result<Schedule, String> {
        let pattern = self.pattern()?;
        let typed = self.timezone.trim();
        // The daemon resolves the zone the same way, ignoring case; the saved
        // name is the database's own spelling of it, except that the saved
        // automation's zone keeps its stored spelling so an unchanged zone is
        // not a material edit.
        let zone = jiff::tz::db()
            .get(typed)
            .map_err(|_| format!("This computer doesn’t know the timezone {typed:?}"))?;
        let timezone = match &self.loaded_timezone {
            Some(loaded) if loaded.trim().eq_ignore_ascii_case(typed) => loaded.clone(),
            _ => zone.iana_name().unwrap_or(typed).into(),
        };
        Ok(Schedule { pattern, timezone })
    }

    fn definition(
        &self,
        models: &Models,
        commands: &[commands::Summary],
    ) -> Result<Definition, String> {
        self.launch
            .check(self.models(models), self.moved_account(), None)?;
        if self.repeats_trigger() {
            return Err(REPEATS_TRIGGER.into());
        }
        let when = match self.trigger {
            PERMISSION_PROMPT => When::PermissionPrompt { scope: self.scope },
            PULL_REQUEST_MERGED => When::PullRequestMerged { scope: self.scope },
            EXTERNAL_TRIGGER => When::External {
                label: optional(&self.trigger_label),
            },
            SHELL_COMMAND_TRIGGER => self.shell_command_when()?,
            STEWARD_QUEUE => When::StewardQueue {
                scope: self.scope,
                at_once: self.at_once,
            },
            _ => When::Schedule(self.schedule()?),
        };
        let account = match self.account {
            DraftAccount::Auto => None,
            DraftAccount::Listed(index) => self.accounts.get(index).map(|account| &account.id),
            DraftAccount::Gone => {
                return Err(
                    "The account it was saved with is no longer listed. Choose another".into(),
                );
            }
        };
        let target = if self.has_own_folder() {
            if let Some(saved) = self.saved.as_ref().filter(|saved| {
                saved.bot.project_agnostic && !saved.agent.target.directory.as_os_str().is_empty()
            }) {
                saved.agent.target.clone()
            } else {
                Target {
                    repository: std::path::PathBuf::new(),
                    directory: std::path::PathBuf::new(),
                    placement: None,
                }
            }
        } else {
            self.working_target()
                .map(|index| self.targets[index].target.clone())
                .ok_or("Choose a project")?
        };
        let command = self
            .runs_command()
            .map(|id| self.command_choice(id, commands))
            .transpose()?;
        if command.is_none() && self.prompt.text().trim().is_empty() {
            return Err("Say what the agent should do".into());
        }
        let value = Definition {
            name: self.effective_name(),
            // The daemon fills in the command's own.
            prompt: match &command {
                Some(_) => String::new(),
                None => self.prompt.text(),
            },
            agent: Spec {
                provider: provider(self.provider),
                account: account.cloned(),
                target,
                surface: self.surface,
                model: self.launch.model(),
                permission_mode: optional(&self.permission),
                reasoning_effort: self.launch.effort.clone(),
            },
            when,
            visibility: None,
            session_mode: if self.reuses() {
                SessionMode::Reuse
            } else {
                SessionMode::Fresh
            },
            reuse_minutes: self.reuse_minutes.filter(|_| self.reuses()),
            account_chosen: self.account_chosen,
            command,
            precheck: if self.precheck && self.takes_precheck() {
                let command = self.shell.text();
                if command.trim().is_empty() {
                    return Err("Enter the command to run first".into());
                }
                if command.len() > crate::automations::MAX_PRECHECK_BYTES || command.contains('\0')
                {
                    return Err(format!(
                        "The first command must fit in {} bytes, without NUL characters",
                        crate::automations::MAX_PRECHECK_BYTES
                    ));
                }
                let timeout_seconds = self
                    .timeout
                    .trim()
                    .parse::<u32>()
                    .ok()
                    .filter(|seconds| {
                        (1..=crate::automations::MAX_PRECHECK_SECONDS).contains(seconds)
                    })
                    .ok_or_else(|| {
                        format!(
                            "Enter how many seconds the first command may run, from 1 to {}",
                            crate::automations::MAX_PRECHECK_SECONDS
                        )
                    })?;
                Some(crate::automations::Precheck {
                    command,
                    timeout_seconds,
                })
            } else {
                None
            },
            builtin: self.builtin.clone(),
            bot: crate::automations::BotOptions {
                pinned: self.pinned,
                project_agnostic: self.has_own_folder(),
                extra_triggers: self.extra_triggers.clone(),
                trigger_ids: self.trigger_ids.clone(),
                last_trigger_id: self.last_trigger_id,
            },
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

/// What the pane shows. A run opened from a bot or from Run history stays inside
/// it, so leaving the run returns there. Commands is drawn by
/// [`crate::command_ui`], while [`State`] owns which section the pane shows.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Section {
    /// The automation the person chose. With none chosen, the pane goes on to
    /// the runs of them all; see [`State::rest`].
    #[default]
    Automations,
    RunHistory,
    Commands,
}

/// What going on would lose, which the person is asked about.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Loses {
    /// What was changed in the open form.
    Form,
    /// What was chosen for the bots of a file.
    Import,
}

/// What the person chose over unsaved changes, which waits for whether to
/// discard them.
struct HeldBack {
    generation: u64,
    loses: Loses,
    action: Action,
    /// What is done with the automation it opens, once that is read.
    asks: Option<(Uuid, Asked)>,
}

#[derive(Default)]
pub struct State {
    /// The clock and zone a test reads the pane against, in place of the
    /// computer's.
    #[cfg(test)]
    calendar: Option<Calendar>,
    manual_requests: std::collections::BTreeMap<Uuid, (u64, Uuid)>,
    sequence: u64,
    pending: Option<(u64, Pending)>,
    /// The read of an automation that something is done with, once it is
    /// back. A read that takes its place does nothing.
    asks: Option<(u64, Asked)>,
    rows: Tracked<Vec<Summary>>,
    /// Pending automation proposals waiting for user approval, which the
    /// sidebar lists and the shared approval modal reviews.
    proposals: Vec<crate::automations::ProposalSummary>,
    /// Whether the daemon has a steward queue to start automations.
    steward_queue: bool,
    list_status: ListStatus,
    /// Whether the list was read before, however its last read went.
    list_known: bool,
    /// Why the next page couldn't be read. It is read again when asked for.
    more_failure: Option<String>,
    /// The next page was asked for, and what was asked since went first.
    more_owed: bool,
    /// Every bot is wanted, as a search does, rather than the pages read.
    every_page: bool,
    // The newest firing learned from an authoritative first history page.
    // Older pages and detail reads may update it, but cannot replace it.
    last_firings: BTreeMap<Uuid, (u64, Uuid)>,
    more: bool,
    after: Option<Uuid>,
    loaded_list_refresh: Option<LoadedListRefresh>,
    selected: Option<Automation>,
    /// The automation whose instructions are all shown. Any other opens with
    /// long ones cut short.
    instructions_open: Option<Uuid>,
    /// The trigger being written on an automation's page.
    trigger_form: Option<TriggerForm>,
    /// The inline time limit being edited where a command timed out.
    time_limit_form: Option<TimeLimitForm>,
    /// The bot loaded to edit a precheck time limit from a run page when the
    /// bot's own page is not underneath (e.g. Run history or a notification).
    time_limit_bot: Option<Box<Automation>>,
    /// The computers whose prompts each paused bot answers, if not only its
    /// own, and the revision of the bot they were read for.
    answers: HashMap<Uuid, (u64, Option<String>)>,
    draft: Option<Draft>,
    /// The file being imported, over whatever else is open.
    import: Option<import_review::ImportReview>,
    /// What was written when the window last went, until its form opens.
    unsent: Vec<crate::automations::UnsentAutomation>,
    /// What each automation did as the person last saved it or turned it on
    /// here; see [`State::agree_to`].
    agreed: BTreeMap<Uuid, String>,
    read_first: Option<ReadFirst>,
    /// The open automation with other triggers, which is saved once the folder
    /// of one that is on was looked at.
    other_triggers: Option<Box<Definition>>,
    /// What it showed in the window's last process, until it shows that.
    returning: Option<Returning>,
    discard_draft: Option<HeldBack>,
    /// The automation asked for while a command was under way, which opens
    /// once that is done. One that fails stays on screen with why instead.
    open_after_command: Option<Uuid>,
    /// The list is to be read by the next background read, behind an
    /// automation opened from elsewhere before it; see
    /// [`State::read_list_later`].
    list_wanted: bool,
    /// What is shown may be out of date: the daemon said automations
    /// changed, a read failed, or one was set aside, since the last
    /// background read began; see [`State::read_owed`].
    changed: bool,
    /// The list may be out of date likewise. The sidebar shows its bots
    /// whatever covers it here, so it is read by itself behind a run, a run
    /// history or Commands, which the reads for `changed` leave it out of.
    list_changed: bool,
    /// What covers the list was read last, so the list goes next: neither
    /// holds the other back by failing or by changing again.
    list_next: bool,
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
    history: Tracked<Vec<Firing>>,
    lifecycle: Option<crate::automations::LifecyclePage>,
    /// The automation whose lifecycle receipts are shown.
    lifecycle_open: Option<Uuid>,
    /// Why the system paused an automation, as of its last change, read
    /// from its newest lifecycle receipts by themselves; `None` inside when
    /// they named no system cause or couldn't be read, so each pause is read
    /// for once however the read turns out. The Lifecycle list stays as the
    /// user left it.
    pause_cause: Option<PauseCause>,
    /// The automation, at its revision, that was to be on again once its
    /// folder was confirmed, but couldn't be turned on.
    unresumed: Option<(Uuid, u64)>,
    history_status: HistoryStatus,
    history_next: Option<HistoryCursor>,
    history_refresh: Option<HistoryRefresh>,
    /// What the pane shows (#7937).
    section: Section,
    /// The non-Commands section (`Automations` or `RunHistory`) to return to
    /// when leaving `Section::Commands` without picking an explicit section.
    last_automation_section: Section,
    run: Option<RunDetail>,
    /// What the open run said, read as Markdown.
    run_result: run_result::RunResult,
    /// The work the open run's chat did, as the window last read it.
    run_work: Option<RunWork>,
    /// The run whose prompt is shown. Any other opens with it folded.
    run_prompt_open: Option<Uuid>,
    error: Option<String>,
    /// A command failure belongs to the user's action, not to later reads.
    error_is_command: bool,
    /// The run that `error` says why it couldn't be read, unless it is gone
    /// for good.
    unopened: Option<AskedRun>,
    notice: Option<String>,
    /// The run `notice` says was asked for, until it has started.
    requested_run: Option<Uuid>,
    /// A poll of the open automation still owes a read of the list beside
    /// it, at the end of its own reads.
    list_owed: bool,
    targets: Vec<TargetChoice>,
    accounts: Vec<AccountChoice>,
    models: Models,
    /// The saved commands an automation can run, as the window last read them.
    commands: Vec<commands::Summary>,
    archived_accounts: Vec<AccountChoice>,
    /// The accounts runs named that were not among them, which were asked
    /// for once; see [`State::take_unlisted_account`].
    unlisted_accounts: BTreeSet<AccountId>,
    /// Providers turned off in the settings, which the editor does not offer.
    turned_off: BTreeSet<Provider>,
    /// See [`State::set_builtin_provider`].
    builtin_provider: Option<Provider>,
    /// The bots whose rows are under their projects; see
    /// [`State::set_listed_in_projects`].
    listed_in_projects: BTreeSet<Uuid>,
    /// The main checkouts that their project's key doesn't name, by that key.
    main_checkouts: HashMap<std::path::PathBuf, std::path::PathBuf>,
    /// The automation the user last opened, until the
    /// application takes it; see [`State::take_opened`].
    opened: Option<Uuid>,
    /// The runs listed since the application last took them; see
    /// [`State::take_listed_runs`].
    listed_runs: Vec<crate::model::RunId>,
    /// Whether the user came back to the runs shown since they were last
    /// read, so that what the next read adds is seen too.
    returned: bool,
    /// The selected automation's decisions about permission prompts, when
    /// one starts it.
    decisions: Option<Decisions>,
    /// The automation whose menu is open.
    menu_open: Option<Uuid>,
    /// The control the keyboard goes to next; see [`State::take_focus`].
    focus: Option<widget::Id>,
    /// The run in flight is read again after it couldn't be, by a button that
    /// is gone meanwhile.
    reads_again: bool,
    /// The titles of the sessions open in the window, which name the
    /// sessions decisions answered.
    session_titles: HashMap<crate::model::TerminalId, String>,
    runs_derived: Derived<rows::RunsKey, rows::RunRow>,
    /// Whether a project is open for a new automation to run in. The
    /// directories to choose from are only worked out for a draft; see
    /// [`State::starts_draft`].
    has_targets: bool,
    /// An automation that may have changed since it was read, while it was
    /// out of sight. It is shown but not to be acted on until it is read
    /// again; see [`State::reopened`].
    unconfirmed: Option<Uuid>,
}

/// The run that keeps a blocked `automation` from starting others. Of several
/// it holds, nothing says which.
fn blocking_run(automation: &Automation) -> Option<Uuid> {
    let mut held = automation.held();
    let run = held.next().filter(|_| held.next().is_none());
    run.filter(|_| automation.blocked.is_some())
}

/// Said over the runs of them all once `automation` is gone.
fn removed(automation: &Automation) -> String {
    let name = crate::hidden_text::shown_line(&automation.definition.name);
    format!("\u{201c}{name}\u{201d} was removed. Its past runs stay in history.")
}

/// Why `automation`, which the system last paused with `pause`, is paused or
/// blocked, and what to do.
fn paused_reason(automation: &Automation, pause: Option<SystemPause>) -> Option<&str> {
    use crate::automations::LifecycleCause;
    let blocked = automation.blocked.as_deref();
    let why = automation.paused_because.as_deref();
    if why.is_some() && why == LifecycleCause::ReleaseBlocked.why_paused(None) {
        // The block has the particulars, such as what keeps the chat open.
        return blocked.or(why);
    }
    // What it is blocked over is in the daemon's words, for a pause that none
    // of its receipts explain. A daemon from before it said why is spoken for
    // while nothing changed since the pause.
    why.or(blocked).or_else(|| {
        pause
            .filter(|pause| !pause.cause.blocks() && pause.occurred_ms >= automation.updated_ms)?
            .cause
            .why_paused(None)
    })
}

/// `button`, saying `reason` while it can't be pressed.
fn explained<'a>(
    button: crate::ui_controls::button::Button<'a, Action>,
    reason: Option<&'static str>,
) -> Element<'a, Action> {
    match reason {
        Some(reason) => button.disabled_reason(reason).into(),
        None => button.into(),
    }
}

/// `saved`, and that the devices chosen weren't, if so.
fn saved_notice(saved: &str, dropped_devices: bool) -> String {
    if dropped_devices {
        format!("{saved} {DEVICES_KEPT}")
    } else {
        saved.to_owned()
    }
}

impl State {
    /// What the pane shows (#7937).
    pub fn section(&self) -> Section {
        self.section
    }

    /// Whether the Automations pane currently shows its Commands section.
    pub fn shows_commands(&self) -> bool {
        self.section == Section::Commands
    }

    /// Switches the Automations pane to its Commands section, remembering the
    /// current non-Commands section to return to when leaving Commands.
    pub fn show_commands(&mut self) {
        if self.section != Section::Commands {
            self.list_changed |= std::mem::take(&mut self.list_owed);
            self.last_automation_section = self.section;
            self.section = Section::Commands;
            self.returning = None;
        }
    }

    /// Leaves the Commands section back to whichever Automations view was
    /// active before entering it (`Automations` or `RunHistory`).
    pub fn leave_commands(&mut self) {
        if self.section == Section::Commands {
            self.section = match self.last_automation_section {
                Section::RunHistory => Section::RunHistory,
                Section::Automations | Section::Commands => Section::Automations,
            };
        }
    }

    fn set_section(&mut self, section: Section) {
        if section != Section::Commands {
            self.last_automation_section = section;
        }
        self.section = section;
    }

    /// Updates the underlying Automations view section (`Automations` or
    /// `RunHistory`) without yanking the user away if `Section::Commands` is
    /// currently visible.
    fn set_automation_section(&mut self, section: Section) {
        if self.shows_commands() {
            self.last_automation_section = section;
        } else {
            self.set_section(section);
        }
    }

    /// The underlying Automations section (`Automations` or `RunHistory`), even
    /// while `Section::Commands` is shown over it.
    fn automation_section(&self) -> Section {
        if self.shows_commands() {
            match self.last_automation_section {
                Section::RunHistory => Section::RunHistory,
                Section::Automations | Section::Commands => Section::Automations,
            }
        } else {
            self.section
        }
    }

    /// The bot whose page, form or run the pane shows, by name; one being made
    /// is called what its form is until it is saved.
    pub fn shown_bot(&self) -> Option<&str> {
        if self.shows_commands() || self.shows_import() {
            return None;
        }
        if self
            .draft
            .as_ref()
            .is_some_and(|draft| draft.base.is_none())
        {
            return Some("New bot");
        }
        let name = match (&self.selected, self.opening()) {
            (Some(selected), None) => &selected.definition.name,
            (_, Some(id)) => &self.rows.iter().find(|row| row.id == id)?.name,
            (None, None) => return None,
        };
        // One that says otherwise than it reads isn't repeated.
        match crate::hidden_text::shown_line(name) {
            Cow::Borrowed(name) if !name.is_empty() => Some(name),
            _ => None,
        }
    }

    /// The bot whose page, or a run opened from it, the pane shows or is
    /// opening. `None` while it shows what concerns every bot.
    pub fn page_bot(&self) -> Option<Uuid> {
        if self.shows_commands() || self.reviews_import() {
            return None;
        }
        if self.draft.is_some() {
            return self.draft_bot();
        }
        if self.is_all_history() {
            return None;
        }
        // One chosen while another is being changed opens once that is done.
        self.open_after_command
            .or_else(|| self.opening())
            .or_else(|| self.selected.as_ref().map(|bot| bot.id))
            // One opened from a notification.
            .or_else(|| self.run.as_ref().map(|run| run.firing.automation))
    }

    /// The bot whose form is open; one being made is none yet.
    pub fn draft_bot(&self) -> Option<Uuid> {
        self.draft.as_ref()?.base.map(|(id, _)| id)
    }

    /// Whether the pane holds what going on to anything else would lose, or
    /// has to wait for: that is asked about, or awaited, where it is.
    pub fn holds_unsaved(&self) -> bool {
        self.draft_dirty()
            || self.save_blocker().is_some()
            || self.importing()
            || self
                .import
                .as_ref()
                .is_some_and(import_review::ImportReview::touched)
    }

    /// Whether `action` leaves the open form or file of bots, for nothing else.
    pub fn gives_up(&self, action: &Action) -> bool {
        let leaves = |action: &Action| {
            matches!(
                action,
                Action::CancelEdit | Action::Import(import_review::Message::Close)
            )
        };
        match action {
            Action::DiscardDraft(generation) => self
                .discard_draft
                .as_ref()
                .is_some_and(|held| held.generation == *generation && leaves(&held.action)),
            action => leaves(action),
        }
    }

    /// Takes what came of the last thing done, to be said elsewhere.
    pub fn take_notice(&mut self) -> Option<String> {
        self.notice.take()
    }

    /// What the pane is called for what it shows.
    pub fn title(&self) -> &str {
        if self.shows_commands() {
            "Commands"
        } else if self.shows_import() {
            "Import bots"
        } else if let Some(bot) = self.shown_bot() {
            bot
        } else if self.draft.is_some() || self.selected.is_some() || self.opening().is_some() {
            "Bot"
        } else {
            "Run history"
        }
    }

    /// Whether the pane shows the runs of every bot, or one opened from there.
    pub fn shows_all_history(&self) -> bool {
        self.is_all_history() && self.draft.is_none()
    }

    fn is_all_history(&self) -> bool {
        self.section == Section::RunHistory
    }

    /// Goes on to the runs of every automation once no automation, run, form or
    /// question is open and none is being opened: there is nothing else for the
    /// pane to say then. What came of leaving stays said over them.
    fn rest(&mut self) {
        let opens = self
            .pending
            .is_some_and(|(_, pending)| !pending.reads_list() && !pending.background_read());
        if self.section != Section::Automations
            || opens
            || self.selected.is_some()
            || self.run.is_some()
            || self.draft.is_some()
            || self.confirmation.is_some()
            || self.returning.is_some()
        {
            return;
        }
        self.decisions = None;
        self.set_section(Section::RunHistory);
        self.history.clear();
        self.history_next = None;
        self.history_refresh = None;
        self.history_status = HistoryStatus::Unrequested;
        self.changed = true;
    }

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
        self.list_changed = true;
    }

    /// The daemon says automations, their runs or their receipts changed,
    /// so what is shown is read again once nothing holds that back. The
    /// daemon answering is reason to read now rather than wait out earlier
    /// failures.
    pub fn told_changed(&mut self) {
        self.changed();
        self.read_failures = 0;
    }

    /// Offers the steward queue among what starts an automation, or not.
    pub fn offer_steward_queue(&mut self, offered: bool) {
        self.steward_queue = offered;
    }

    /// The pane is opened again on what it last showed, which is read again
    /// behind it. An automation that may have changed out of sight is not to
    /// be acted on, or edited from an old revision, before that read; the
    /// rest can be used at once.
    pub fn reopened(&mut self) {
        if self
            .pending
            .is_none_or(|(_, pending)| pending.background_read())
        {
            self.clear_error();
            self.confirmation = None;
        }
        if self.changed {
            self.unconfirmed = self.selected.as_ref().map(|selected| selected.id);
        }
        self.changed = true;
        self.returned = true;
        self.rest();
    }

    /// Whether the open automation is only shown until it is read again.
    fn selected_unconfirmed(&self) -> bool {
        self.selected
            .as_ref()
            .is_some_and(|selected| self.unconfirmed == Some(selected.id))
    }

    /// Whether the view the pane opens on has been read, so opening it can
    /// show that at once; see [`State::reopened`].
    pub fn has_read(&self) -> bool {
        self.read_failures == 0
            && (self.run.is_some()
                || if self.is_all_history() {
                    self.history_status == HistoryStatus::Loaded
                } else {
                    self.list_status == ListStatus::Loaded
                })
    }

    /// Whether the list is still to be read for the first time, with nothing
    /// in the way, so that it is there when the pane first opens. A read
    /// that failed is left for the pane to ask for again.
    pub fn read_ahead_owed(&self) -> bool {
        self.read_owed()
            && self.list_status == ListStatus::Unread
            && self.read_failures == 0
            && self.selected.is_none()
            && self.run.is_none()
    }

    /// Whether more than the list alone is to be read again.
    fn page_owed(&self) -> bool {
        !self.shows_commands()
            && (self.changed
                || (self.run.is_none()
                    && (self.selected_unconfirmed() || (self.returned && self.is_all_history()))))
    }

    /// Whether what is shown is to be read again with [`Action::Tick`] now:
    /// it may be out of date, and no read is in flight, nor an editor or a
    /// question open, which a read would wait for anyway. Behind Commands
    /// only the list is, for the sidebar's bots. An automation whose
    /// controls wait to be read, or a run history the user came back to, is
    /// owed that once no run covers it, however the run was left.
    pub fn read_owed(&self) -> bool {
        (self.page_owed() || self.list_changed || self.list_pages_owed || self.next_page_owed())
            && self.pending.is_none()
            && self.draft.is_none()
            && self.discard_draft.is_none()
            && self.confirmation.is_none()
    }

    /// Background passes that failed in a row since the last that read
    /// everything it asked for.
    pub fn summaries(&self) -> &[Summary] {
        &self.rows
    }

    /// Revision advanced whenever [`Self::summaries`] is mutably modified.
    pub fn summaries_revision(&self) -> u64 {
        self.rows.revision()
    }
    pub fn selected_automation(&self) -> Option<&Automation> {
        self.selected.as_ref()
    }
    pub fn list_loaded(&self) -> bool {
        matches!(self.list_status, ListStatus::Loaded)
    }
    /// Whether the list was read before, so that what is loaded of it stands
    /// even where it couldn't be read again.
    pub fn list_known(&self) -> bool {
        self.list_known
    }
    /// Why the list couldn't be read the last time.
    pub fn list_failure(&self) -> Option<&str> {
        match &self.list_status {
            ListStatus::Failed(error) => Some(error),
            _ => None,
        }
    }
    /// Why more of the list couldn't be read.
    pub fn more_failure(&self) -> Option<&str> {
        self.more_failure.as_deref()
    }
    /// Has every page of the list read, as a search of it needs, or no more
    /// than is asked for. Whether there is one to ask for now.
    pub fn want_every_bot(&mut self, wanted: bool) -> bool {
        self.every_page = wanted;
        if wanted {
            self.more_failure = None;
        }
        wanted && self.next_page_owed()
    }
    fn next_page_owed(&self) -> bool {
        self.more && self.more_failure.is_none() && (self.every_page || self.more_owed)
    }
    fn read_next_page(&mut self) -> Option<Effect> {
        self.more_owed = false;
        self.more_failure = None;
        self.request(
            Pending::List { append: true },
            Request::List {
                after: self.after,
                limit: PAGE,
            },
        )
    }
    /// Whether the rest of the list is on its way, for a search to go on in.
    pub fn reads_every_page(&self) -> bool {
        self.every_page && self.next_page_owed()
    }
    /// Has the row of `automation` say how it is now, as another part of the
    /// window just changed it. A read of the list still settles it.
    pub fn changed_to(&mut self, automation: &Automation) {
        if let Some(row) = self.rows.iter_mut().find(|row| row.id == automation.id)
            && row.revision <= automation.revision
        {
            *row = Summary {
                waiting: row.waiting.take().filter(|_| automation.enabled),
                ..automation.summary(row.last_state)
            };
        }
    }
    /// Whether the daemon has more than are loaded.
    pub fn lists_more(&self) -> bool {
        self.more
    }
    pub fn proposals(&self) -> &[crate::automations::ProposalSummary] {
        &self.proposals
    }
    /// Whether a project is open for a built-in to run in.
    pub fn has_targets(&self) -> bool {
        self.has_targets
    }
    /// Whether an unsaved create/edit form is currently open.
    pub fn has_unsaved_draft(&self) -> bool {
        self.draft.is_some()
    }
    /// Selects `automation` and opens its edit form immediately without racing
    /// an asynchronous `Show` request. Returns `false` (leaving the existing
    /// draft untouched) if one with unsaved changes is already open.
    pub fn edit_automation(&mut self, automation: Automation) -> bool {
        if self.draft_close_blocker().is_some() {
            return false;
        }
        self.leave_commands();
        let draft = self.draft_of(&automation);
        self.selected = Some(automation);
        self.open_draft(draft);
        self.notice = None;
        true
    }
    /// Opens a draft preconfigured as a persistent, pinned bot that works in
    /// the main checkout of the project at `repository`, or without a project.
    pub fn start_new_bot_draft(&mut self, repository: Option<&std::path::Path>) {
        self.notice = None;
        let mut draft = Draft::new(&self.targets, &self.accounts, None);
        // A project's main checkout comes before its worktrees.
        let target = repository.and_then(|repository| {
            self.targets
                .iter()
                .position(|entry| entry.target.repository == repository)
        });
        draft.project_agnostic = target.is_none();
        if target.is_some() {
            draft.target = target;
        }
        draft.pinned = true;
        draft.reuse = true;
        if let Some(index) = AUTOMATION_PROVIDERS
            .iter()
            .position(|provider| !self.turned_off.contains(provider))
            && index != draft.provider
        {
            draft.start_on(index);
        } else {
            draft.baseline = Some(draft.values());
        }
        self.open_draft(draft);
        self.run = None;
    }
    pub fn read_failures(&self) -> u32 {
        self.read_failures
    }
    /// Shows what a file holds, for the person to say what to import. One
    /// being imported stays.
    /// `taken` are the names of the bots there are.
    pub fn review_import(
        &mut self,
        found: Vec<import_review::Found>,
        places: Vec<import_review::Place>,
        taken: &[String],
    ) {
        if self.importing() {
            return;
        }
        self.leave_commands();
        self.import = Some(import_review::ImportReview::new(found, places, taken));
    }

    pub fn update_import(
        &mut self,
        message: import_review::Message,
    ) -> Option<import_review::Step> {
        self.import.as_mut()?.update(message)
    }

    /// Leaves the file being reviewed, unless its bots are being added.
    pub fn close_import(&mut self) {
        if !self.importing() {
            self.import = None;
        }
    }

    /// Leaves the file being reviewed if nothing was chosen there, and says
    /// whether it is out of the way.
    pub fn import_makes_way(&mut self) -> bool {
        if self.import.as_ref().is_some_and(|import| !import.touched()) {
            self.close_import();
        }
        !self.reviews_import()
    }

    /// Whether a file's bots are being reviewed, which Commands may hide.
    pub fn reviews_import(&self) -> bool {
        self.import.is_some()
    }

    /// Whether the page of a file's bots is what the pane shows.
    pub fn shows_import(&self) -> bool {
        self.reviews_import() && !self.shows_commands()
    }

    /// Whether bots of a file are being added.
    pub fn importing(&self) -> bool {
        self.import
            .as_ref()
            .is_some_and(import_review::ImportReview::importing)
    }

    pub fn has_draft(&self) -> bool {
        self.draft.is_some()
    }
    pub fn draft_dirty(&self) -> bool {
        self.draft.as_ref().is_some_and(Draft::dirty)
    }
    /// Why even a window that comes back can't go yet: a form is being saved,
    /// and would come back as if it weren't. What is written in one and not
    /// saved is kept with the window ([`Self::unsent`]).
    pub fn save_blocker(&self) -> Option<&'static str> {
        (self.draft.is_some() && self.saving()).then_some("Wait for the bot to be saved.")
    }
    pub fn draft_close_blocker(&self) -> Option<&'static str> {
        self.save_blocker().or_else(|| {
            self.draft_dirty()
                .then_some("The bot has unsaved changes. Save your changes or discard the draft.")
        })
    }
    fn saving(&self) -> bool {
        matches!(
            self.pending,
            Some((
                _,
                Pending::Save | Pending::Resave | Pending::CheckSave | Pending::ChooseDevices
            ))
        )
    }
    pub fn can_discard_draft(&self) -> bool {
        self.draft.is_some() && !self.saving()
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
            .map(|confirmation| (confirmation.generation, Question::RemoveAutomation))
    }
    /// Which question of unsaved changes is open, each having its own number.
    pub fn draft_question(&self) -> Option<u64> {
        self.discard_draft.as_ref().map(|held| held.generation)
    }
    pub fn draft_dialog_open(&self) -> bool {
        self.discard_draft.is_some()
    }
    pub fn keep_draft_action(&self) -> Option<Action> {
        self.discard_draft
            .as_ref()
            .map(|held| Action::KeepDraft(held.generation))
    }
    pub fn draft_dialog(&self) -> Option<Element<'_, Action>> {
        let held = self.discard_draft.as_ref()?;
        let generation = held.generation;
        // It may be another bot than the one just chosen.
        let changed = match self.draft.as_ref().and_then(|draft| draft.saved.as_ref()) {
            Some(bot) => format!(
                "Discard your changes to “{}”?",
                crate::hidden_text::shown_line(&bot.name)
            ),
            None => "Discard this new bot?".to_owned(),
        };
        let (title, lost, keep, discard) = match (held.loses, &self.import) {
            (Loses::Import, Some(import)) => (
                "Leave this import?",
                import.lost(),
                "Keep reviewing",
                "Leave",
            ),
            _ => (
                changed.as_str(),
                "Your unsaved changes will be lost.".into(),
                "Keep editing",
                "Discard changes",
            ),
        };
        Some(crate::question::confirmation_surface(
            crate::question::Question::DiscardAutomationDraft,
            widget::column::with_children(vec![
                crate::design::title(title.to_owned()).into(),
                crate::design::body(lost).into(),
            ])
            .spacing(space::M),
            widget::row::with_children(vec![
                crate::ui_controls::button::secondary(keep)
                    .id(draft_dialog_keep_id())
                    .on_press(Action::KeepDraft(generation))
                    .into(),
                crate::ui_controls::button::destructive(discard)
                    .id(draft_dialog_discard_id())
                    .on_press(Action::DiscardDraft(generation))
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

    /// A draft of `automation`, which may keep the archived account it uses.
    fn draft_of(&self, automation: &Automation) -> Draft {
        let agent = &automation.definition.agent;
        let mut accounts = self.accounts.clone();
        accounts.extend(
            self.archived_accounts
                .iter()
                .find(|account| {
                    Some(&account.id) == agent.account.as_ref()
                        && account.provider == agent.provider
                })
                .cloned(),
        );
        let mut draft = Draft::new(&self.targets, &accounts, Some(automation));
        if automation
            .trigger_notes
            .iter()
            .any(|note| note.index == 0 && is_command_timeout_note(&note.said))
        {
            draft.show_trigger_timeout = true;
        }
        if automation.definition.precheck.is_some() {
            let newest = self
                .history
                .iter()
                .find(|firing| firing.automation == automation.id);
            let current_run = self
                .run
                .as_ref()
                .filter(|detail| detail.firing.automation == automation.id)
                .map(|detail| &detail.firing);
            let timed_out = |firing: &Firing| {
                firing.state == crate::automations::FiringState::Failed
                    && firing.run.is_none()
                    && firing.diagnostic.as_deref().is_some_and(|diagnostic| {
                        precheck_timeout_diagnostic(
                            diagnostic,
                            crate::automations::DEFAULT_PRECHECK_SECONDS,
                        )
                        .is_some()
                    })
            };
            if newest.is_some_and(timed_out) || current_run.is_some_and(timed_out) {
                draft.show_timeout = true;
            }
        }
        draft
    }

    pub fn can_open_run(&self) -> bool {
        self.draft.is_none()
            && self.confirmation.is_none()
            && !self.pending.is_some_and(|(_, pending)| pending.command())
    }

    /// Has what is being read, if anything, read again later: it is let go.
    fn set_aside_read(&mut self) {
        if let Some((_, pending)) = self.pending {
            self.changed = true;
            self.list_changed |= pending.reads_list();
            self.more_owed |= matches!(pending, Pending::List { append: true });
        }
    }

    /// Makes way for a notice or link that opens an automation: what was
    /// being read behind it is let go, and read again after it.
    pub fn make_way(&mut self) {
        self.set_aside_read();
        self.sequence = self.sequence.wrapping_add(1);
        self.pending = None;
        self.history_refresh = None;
        self.clear_error();
    }

    /// Does `action` with automation `id` once the read that
    /// [`Action::Select`] just began is back: what is done is then what the
    /// daemon has. Where unsaved changes hold that back, it is done once they
    /// are discarded.
    pub fn do_once_read(&mut self, id: Uuid, action: BotAction, seen: Option<u64>) {
        let asks = Asked { action, seen };
        if let Some(held) = &mut self.discard_draft {
            held.asks =
                matches!(held.action, Action::Select(next) if next == id).then_some((id, asks));
            return;
        }
        self.asks = self.pending.and_then(|(sequence, pending)| match pending {
            Pending::Show { id: read } if read == id => Some((sequence, asks)),
            _ => None,
        });
    }

    pub fn set_choices(
        &mut self,
        targets: Vec<TargetChoice>,
        accounts: Vec<AccountChoice>,
        models: Models,
    ) {
        self.has_targets = !targets.is_empty();
        self.targets = targets;
        self.accounts = accounts;
        self.models = models;
    }

    /// The saved commands as the window has them now. An open editor offers
    /// them too.
    pub fn set_commands(&mut self, commands: &[commands::Summary]) {
        self.commands = commands.to_vec();
    }

    /// Whether `action` opens a draft, which copies the targets, accounts and
    /// models of the last [`State::set_choices`]: they must be current then,
    /// and only then.
    pub fn starts_draft(&self, action: &Action) -> bool {
        match action {
            Action::New
            | Action::Edit
            | Action::Duplicate
            | Action::AddBuiltin(_)
            | Action::RestoreDefault => true,
            Action::Bot { action, .. } => action.opens_form(),
            // The one read may be opened to be edited or duplicated.
            Action::Received { sequence, .. } => self
                .asks
                .is_some_and(|(read, asks)| read == *sequence && asks.action.opens_form()),
            Action::DiscardDraft(generation) => self.discard_draft.as_ref().is_some_and(|held| {
                held.generation == *generation && self.starts_draft(&held.action)
            }),
            _ => false,
        }
    }

    /// The accounts that automations are named by, and whether a project is
    /// open to add one to: what the pane shows of its choices outside a
    /// draft.
    pub fn set_labels(&mut self, accounts: Vec<AccountChoice>, has_targets: bool) {
        self.accounts = accounts;
        self.has_targets = has_targets;
    }

    /// Colours the code in a run's result in `theme`.
    pub fn set_syntax_theme(&mut self, theme: crate::settings::SyntaxTheme) {
        self.run_result.restyle(theme);
    }

    /// The providers the settings turn off, which the editor no longer
    /// offers for an automation that does not already run on one.
    pub fn set_turned_off(&mut self, turned_off: BTreeSet<Provider>) {
        self.turned_off = turned_off;
    }

    /// The provider a built-in bot is added on, which the person has.
    pub fn set_builtin_provider(&mut self, provider: Provider) {
        self.builtin_provider = Some(provider);
    }

    /// The bots the sidebar lists under their projects, where it lists every
    /// one, so that there is nothing to pin.
    pub fn set_listed_in_projects(&mut self, bots: BTreeSet<Uuid>) {
        self.listed_in_projects = bots;
    }

    /// The main checkouts kept apart from the Git directory that keys their
    /// project, by that key.
    pub fn set_main_checkouts(
        &mut self,
        main_checkouts: HashMap<std::path::PathBuf, std::path::PathBuf>,
    ) {
        self.main_checkouts = main_checkouts;
    }

    fn main_checkout<'a>(&'a self, repository: &'a std::path::Path) -> &'a std::path::Path {
        self.main_checkouts.get(repository).map_or_else(
            || crate::workspace_model::primary_checkout(repository),
            |checkout| checkout.as_path(),
        )
    }

    fn clear_error(&mut self) {
        self.error = None;
        self.error_is_command = false;
        self.unopened = None;
    }

    /// Whether a run or the run history of every automation is shown in the
    /// list's place.
    fn covers_list(&self) -> bool {
        self.run.is_some() || self.is_all_history()
    }

    /// The list couldn't be read, which the sidebar says where it would be.
    fn list_failed(&mut self, error: String) {
        self.list_status = ListStatus::Failed(error);
    }

    fn set_error(&mut self, error: String, command: bool) {
        if command || !self.error_is_command {
            self.error = Some(error);
            self.error_is_command = command;
            self.unopened = None;
        }
    }

    /// The run a notification named, while it is read or once it couldn't be.
    pub fn unread_run(&self) -> Option<crate::model::RunId> {
        let reading = match self.pending {
            Some((_, Pending::ViewRun(run))) => Some(run),
            _ => None,
        };
        match reading.or(self.unopened)? {
            AskedRun::Noticed(run) => Some(run),
            AskedRun::Listed(_) => None,
        }
    }

    /// The run shown, if it is `firing` of `automation` and can be cancelled.
    fn cancellable_run(&self, automation: Uuid, firing: Uuid) -> Option<&RunDetail> {
        self.run.as_ref().filter(|run| {
            run.firing.automation == automation && run.firing.id == firing && can_cancel_run(run)
        })
    }

    fn acknowledges_error(&self, action: &Action) -> bool {
        match action {
            Action::Refresh
            | Action::New
            | Action::Select(_)
            | Action::AllHistory
            | Action::Run(_) => true,
            Action::Edit
            | Action::Duplicate
            | Action::Enable(_)
            | Action::RunNow(_)
            | Action::OpenTriggerForm
            | Action::AddTrigger { .. }
            | Action::RemoveTrigger { .. }
            | Action::Remove
            | Action::RestoreDefault => self.selected.is_some(),
            Action::OpenTimeLimit { .. } | Action::SaveTimeLimit | Action::CloseTimeLimit => {
                self.selected.is_some() || self.run.is_some()
            }
            Action::Pause(id) => self.selected.as_ref().is_some_and(|it| it.id == *id),
            Action::AddBuiltin(_) => true,
            Action::Trigger(index) => self.draft.is_some() && *index < KINDS.len(),
            Action::Place(_) => self.draft.is_some(),
            Action::AtOnce(index) => self.draft.is_some() && *index < MAX_AT_ONCE as usize,
            Action::CloseRun => self.run.is_some(),
            Action::CancelRun { automation, firing } => {
                self.cancellable_run(*automation, *firing).is_some()
            }
            Action::OpenSession => self.run.as_ref().and_then(openable_run_agent).is_some(),
            Action::CancelEdit
            | Action::Save
            | Action::SaveAndEnable
            | Action::Field(..)
            | Action::ResetTimeout(..)
            | Action::Model(..)
            | Action::Effort(..)
            | Action::Command(..)
            | Action::CommandInput(..)
            | Action::Precheck(..) => self.draft.is_some(),
            Action::Keep(index) => self
                .draft
                .as_ref()
                .is_some_and(|draft| *index <= draft.reuse_times().len()),
            Action::Agent(index) => self.draft.is_some() && *index < AUTOMATION_PROVIDERS.len(),
            Action::Account(account) => self
                .draft
                .as_ref()
                .is_some_and(|draft| draft.offers_account(*account)),
            Action::Target(index) => self
                .draft
                .as_ref()
                .is_some_and(|draft| *index < draft.targets.len()),
            Action::Permission(index) => self
                .draft
                .as_ref()
                .is_some_and(|draft| *index < draft.permission_choices().len()),
            Action::Placeholder(index) => {
                self.draft.is_some() && *index < crate::candidates::steward::PLACEHOLDERS.len()
            }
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

    /// What can't be saved in the open edit for now: the daemon keeps how an
    /// automation runs as it is while that has a run.
    fn edit_limit(&self) -> Option<&'static str> {
        let (id, _) = self.draft.as_ref()?.base?;
        let automation = self.selected.as_ref().filter(|open| open.id == id)?;
        if automation.blocked.is_some() {
            Some(
                "It’s stopped at a run. Until that is settled, only its name and when its chat starts over can be changed.",
            )
        } else if automation.active_firing.is_some() {
            Some(
                "It has a run under way. Until that ends or is cancelled, only its name and when its chat starts over can be changed.",
            )
        } else {
            None
        }
    }

    /// Sends the draft to be saved over the revision it is based on.
    fn save(&mut self) -> Option<Effect> {
        let draft = self.draft.as_mut()?;
        match draft.definition(&self.models, &self.commands) {
            Ok(definition) => {
                let sent = draft.settled(definition.clone());
                // Saving gives it whatever folder is now at its path, which
                // turning it on would agree to unseen. An edit of how it
                // looks leaves it the folder it has.
                if let Some((id, revision)) = draft.base
                    && draft.turns_on()
                    && draft.folder_look().is_none()
                    && draft.saved.as_ref().is_some_and(|saved| {
                        saved.agent.target == sent.agent.target && !sent.only_looks_unlike(saved)
                    })
                {
                    let request = Request::SetEnabled {
                        id,
                        revision,
                        enabled: true,
                        confirmed: false,
                        shown_command: None,
                    };
                    return self.request(Pending::CheckSave, request);
                }
                draft.sent.push(sent);
                let request = match draft.base {
                    Some((id, revision)) => Request::Edit {
                        id,
                        revision,
                        definition,
                    },
                    None => Request::Create {
                        id: Some(draft.new_id),
                        definition,
                    },
                };
                self.request(Pending::Save, request)
            }
            Err(error) => {
                self.set_error(error, true);
                None
            }
        }
    }

    /// The daemon looked at the folder of the automation being saved. A doubt
    /// about it is told before anything is saved. Where it couldn't tell, the
    /// edit is saved and not turned on.
    fn save_checked(&mut self, result: &Result<Response, String>) -> Option<Effect> {
        let draft = self.draft.as_mut()?;
        let doubt = result
            .as_ref()
            .err()
            .and_then(|refusal| StartProblem::folder_doubt(refusal));
        if let Some(doubt) = doubt {
            draft.folder_doubt = Some(doubt);
            let folder = draft
                .saved
                .as_ref()
                .map(|saved| {
                    crate::ui_controls::display_path(&saved.agent.target.directory).into_owned()
                })
                .unwrap_or_default();
            let why = if doubt == StartProblem::FolderDifferent {
                format!("A different folder is now at {folder}.")
            } else {
                format!("cagents can't tell whether {folder} is still the same folder.")
            };
            self.set_error(
                format!("{why} If it's the right one, save again to use it."),
                true,
            );
            return None;
        }
        let looked = match result {
            Err(refusal) if refusal.contains(crate::automations::CONFIRM_ENABLING) => Ok(()),
            // That is about what the edit replaces, and may have put right.
            _ if draft
                .saved
                .as_ref()
                .is_some_and(|saved| saved.startable().is_err()) =>
            {
                Err(
                    "Its folder couldn’t be checked first. If it’s the right one, turn it on."
                        .to_owned(),
                )
            }
            Err(refusal) => Err(format!(
                "Its folder couldn’t be checked first: {}",
                crate::design::failure_cause(refusal)
            )),
            Ok(_) => Err("Its folder couldn’t be checked first.".to_owned()),
        };
        draft.folder_look = draft.base.map(|(_, revision)| (revision, looked));
        self.save()
    }

    /// Saves the open automation with the triggers of `definition`. One that is
    /// on stays on, so its folder is looked at first: saving gives it whatever
    /// is now at that path.
    fn edit_triggers(&mut self, definition: Definition, adds: bool) -> Option<Effect> {
        let selected = self.selected.as_ref()?;
        let (id, revision) = (selected.id, selected.revision);
        if selected.enabled {
            self.other_triggers = Some(Box::new(definition));
            let request = Request::SetEnabled {
                id,
                revision,
                enabled: true,
                confirmed: false,
                shown_command: None,
            };
            return self.request(Pending::CheckTriggers { adds }, request);
        }
        let request = Request::Edit {
            id,
            revision,
            definition,
        };
        self.request(Pending::EditTriggers { adds }, request)
    }

    /// The daemon looked at that folder, and refused only for want of a
    /// confirmation if it is the one the automation has. Otherwise nothing is
    /// saved.
    fn triggers_checked(
        &mut self,
        adds: bool,
        looked: Result<Response, String>,
    ) -> Result<Option<Effect>, String> {
        self.checked_edit(Pending::EditTriggers { adds }, looked)
    }

    pub(super) fn time_limit_target_bot(&self, bot: Uuid) -> Option<&Automation> {
        self.selected
            .as_ref()
            .filter(|selected| selected.id == bot && !self.is_all_history())
            .or_else(|| {
                self.time_limit_bot
                    .as_deref()
                    .filter(|loaded| loaded.id == bot)
            })
    }

    fn edit_time_limit(&mut self, bot: Uuid, definition: Definition) -> Option<Effect> {
        let target = self.time_limit_target_bot(bot)?;
        let (id, revision, enabled) = (target.id, target.revision, target.enabled);
        if enabled {
            self.other_triggers = Some(Box::new(definition));
            let request = Request::SetEnabled {
                id,
                revision,
                enabled: true,
                confirmed: false,
                shown_command: None,
            };
            return self.request(Pending::CheckTimeLimit, request);
        }
        let request = Request::Edit {
            id,
            revision,
            definition,
        };
        self.request(Pending::SaveTimeLimit, request)
    }

    fn checked_edit(
        &mut self,
        next: Pending,
        looked: Result<Response, String>,
    ) -> Result<Option<Effect>, String> {
        let definition = self.other_triggers.take();
        match looked {
            Err(refusal) if refusal.contains(crate::automations::CONFIRM_ENABLING) => {}
            Err(refusal) => return Err(refusal),
            Ok(_) => return Err("Its folder couldn’t be checked, so nothing was saved.".into()),
        }
        let target = if next == Pending::SaveTimeLimit {
            self.time_limit_form
                .as_ref()
                .and_then(|form| self.time_limit_target_bot(form.bot))
        } else {
            self.selected.as_ref()
        };
        let Some((selected, definition)) = target.zip(definition) else {
            return Ok(None);
        };
        let request = Request::Edit {
            id: selected.id,
            revision: selected.revision,
            definition: *definition,
        };
        Ok(self.request(next, request))
    }

    pub(super) fn current_precheck_timeout(&self, run: &RunDetail) -> Option<u32> {
        self.time_limit_target_bot(run.firing.automation)
            .map_or_else(
                || run.definition.precheck.as_ref().map(|p| p.timeout_seconds),
                |selected| {
                    selected
                        .definition
                        .precheck
                        .as_ref()
                        .map(|p| p.timeout_seconds)
                },
            )
    }

    /// The ID to ask for a run of `id` by hand with. One whose reply was lost is
    /// asked for again rather than twice.
    pub fn manual_request(&mut self, id: Uuid, execution_revision: u64) -> Uuid {
        let request = self
            .manual_requests
            .get(&id)
            .filter(|(revision, _)| *revision == execution_revision)
            .map_or_else(Uuid::new_v4, |(_, request)| *request);
        self.manual_requests
            .insert(id, (execution_revision, request));
        request
    }

    /// The run of `id` that was asked for by hand is under way.
    pub fn manual_request_answered(&mut self, id: Uuid) {
        self.manual_requests.remove(&id);
    }

    /// All that `draft` changes is saved: shows the automation, and has it on
    /// if it is to be.
    fn saved(&mut self, draft: Option<Draft>) -> Option<Effect> {
        self.set_automation_section(Section::Automations);
        self.history.clear();
        self.history_status = HistoryStatus::Unrequested;
        self.history_next = None;
        self.requested_run = None;
        let enabled = self.selected.as_ref().is_some_and(|saved| saved.enabled);
        let dropped_devices = draft.as_ref().is_some_and(Draft::dropped_devices);
        if let Some(draft) = draft.filter(|draft| !enabled && draft.turns_on()) {
            return self.enable_saved(&draft);
        }
        let saved = if enabled { "Saved." } else { SAVED_PAUSED };
        self.notice = Some(saved_notice(saved, dropped_devices));
        None
    }

    /// The automation was saved, and is to be on. An edit that changes what
    /// its runs do paused it, so it is turned on again at the revision saved.
    fn enable_saved(&mut self, draft: &Draft) -> Option<Effect> {
        let saved = self.selected.as_ref()?;
        let looked = draft.folder_look().cloned().unwrap_or(Ok(()));
        let shown_command = match looked.and_then(|()| draft.agreed_command.clone()) {
            Ok(shown) => shown,
            Err(why) => {
                let paused = saved_notice(SAVED_STILL_PAUSED, draft.dropped_devices());
                self.set_error(format!("{paused}\n{why}"), true);
                return None;
            }
        };
        let request = Request::SetEnabled {
            id: saved.id,
            revision: saved.revision,
            enabled: true,
            confirmed: true,
            shown_command,
        };
        self.request(
            Pending::EnableSaved {
                was_on: draft.enabled,
                dropped_devices: draft.dropped_devices(),
            },
            request,
        )
    }

    /// What can be chosen in the open form, as it is known now.
    pub fn set_models(&mut self, models: Models) {
        self.models = models;
    }

    /// Whose models the open form offers, if they weren't asked for since it
    /// opened or changed to them. No account means the one its provider's
    /// work would start on.
    pub fn models_to_read(&mut self) -> Option<ModelSource> {
        let draft = self.draft.as_mut()?;
        let source = (provider(draft.provider), draft.models_account().cloned());
        if draft.models_asked.as_ref() == Some(&source) {
            return None;
        }
        draft.models_asked = Some(source.clone());
        Some(source)
    }

    /// The saved command whose text the open form is to show and hasn't
    /// asked for as it is listed now. The answer is an
    /// [`Action::CommandRead`].
    pub fn command_to_read(&mut self) -> Option<Uuid> {
        let draft = self.draft.as_mut()?;
        let id = draft.runs_command()?;
        let listed = self
            .commands
            .iter()
            .find(|command| command.id == id)?
            .revision;
        if draft
            .command_read
            .as_ref()
            .is_some_and(|read| (read.id, read.listed) == (id, listed))
        {
            return None;
        }
        draft.command_read = Some(CommandRead {
            id,
            listed,
            text: None,
        });
        Some(id)
    }

    /// Whether `result`, read after a save failed, has that save in it: only
    /// its reply was lost.
    fn save_landed(&self, result: &Result<Response, String>) -> bool {
        let (Some(draft), Ok(Response::Automation(current))) = (&self.draft, result) else {
            return false;
        };
        let saved = match draft.base {
            Some((id, revision)) => current.id == id && current.revision != revision,
            None => current.id == draft.new_id,
        };
        saved
            && draft
                .sent
                .last()
                .filter(|sent| {
                    !draft
                        .saved
                        .as_ref()
                        .is_some_and(|saved| sent.saved_as(saved))
                })
                .is_some_and(|sent| sent.saved_as(&current.definition))
    }

    /// A save was refused, and `result` is the automation as it is now. One
    /// only turned on, paused or run since is saved over at once: the draft
    /// was written against the same definition. So is a new one an earlier
    /// try had made after all. Another edit is not replaced unasked, but the
    /// next save does. Anything else is why it was refused, unless a new one
    /// may have been made without that being known.
    fn read_after_refusal(&mut self, result: Result<Response, String>) -> Option<Effect> {
        let draft = self.draft.as_mut()?;
        let refusal = draft.refusal.take().unwrap_or_default();
        let (id, revision) = draft.base.unwrap_or((draft.new_id, 0));
        let unknown = draft.base.is_none()
            && !matches!(&result, Err(error) if error.contains(crate::automations::NOT_FOUND));
        let changed = match result {
            Ok(Response::Automation(current)) if current.id == id => {
                let changed = current.revision != revision;
                draft.base = Some((id, current.revision));
                // Nobody else has written to a new one still at its first.
                let first = revision == 0 && current.revision == 1;
                let edited = !first
                    && !draft
                        .saved
                        .as_ref()
                        .is_some_and(|saved| saved.saved_as(&current.definition))
                    && !draft
                        .sent
                        .iter()
                        .any(|sent| sent.saved_as(&current.definition));
                draft.saved = Some(Box::new(current.definition.clone()));
                draft.enabled = current.enabled;
                draft.blocked = current.blocked.is_some();
                self.selected = Some(*current);
                changed.then_some(edited)
            }
            _ => None,
        };
        match changed {
            Some(false) => return self.save(),
            // The form says so until it is saved or closed.
            Some(true) => draft.replaces = true,
            None if refusal.contains(crate::automations::REMOVED_SINCE) => {
                // What was written is a new one from here, once the person
                // has read that and saves again.
                draft.new_id = Uuid::new_v4();
                self.set_error(refusal, true);
            }
            None if refusal.contains(crate::automations::SAVED_OTHERWISE) => {
                self.set_error(refusal, true);
            }
            None if unknown => {
                // An earlier daemon doesn't know a new one sent again, so
                // this doesn't promise that saving again makes no second.
                let why = crate::design::failure_cause(&refusal);
                self.set_error(format!("{SAVE_UNKNOWN}\n{why}"), true);
            }
            None => self.set_error(refusal, true),
        }
        None
    }

    fn refresh_last_outcome(&mut self, firing: &Firing, newest_page: bool) {
        // As the daemon lists it: a time skipped because a run was under way
        // would hide how that run stands.
        if firing.skip == Some(crate::automations::SkipReason::Overlap) {
            return;
        }
        let key = (firing.created_ms, firing.id);
        let known = self.last_firings.get(&firing.automation).copied();
        if known.is_some_and(|latest| key < latest) || (!newest_page && known != Some(key)) {
            return;
        }
        if let Some(row) = self.rows.iter_mut().find(|row| row.id == firing.automation) {
            // One that may have several under way tells of the one that needs
            // the person first, which only the list knows.
            if row.active_firing.is_some() && row.has_steward() {
                return;
            }
            // Nor does one that is over tell of an automation still at another.
            if !firing.state.is_active()
                && row.active_firing.is_some_and(|active| active != firing.id)
            {
                return;
            }
            row.last_state = Some(firing.state);
            self.last_firings.insert(firing.automation, key);
            row.waiting = firing.waits_for().map(str::to_owned);
        }
    }

    /// Whether the automation is known to be paused.
    fn is_paused(&self, automation: Uuid) -> bool {
        self.selected
            .as_ref()
            .filter(|selected| selected.id == automation)
            .map(|selected| selected.enabled)
            .or_else(|| {
                self.rows
                    .iter()
                    .find(|row| row.id == automation)
                    .map(|row| row.enabled)
            })
            == Some(false)
    }

    /// What the runs shown call the account `id`.
    pub fn account_name(&self, id: &AccountId) -> String {
        crate::command_ui::account_label(self.accounts.iter().chain(&self.archived_accounts), id)
    }

    /// Whether the run or automation shown names an account this window
    /// doesn't list, such as one added from the command line, so that the accounts are worth
    /// reading again. Asked once for each account.
    pub fn take_unlisted_account(&mut self) -> bool {
        let ran = self
            .run
            .as_ref()
            .and_then(|run| run.firing.account.as_ref());
        let chosen = self
            .selected
            .as_ref()
            .and_then(|automation| automation.definition.agent.account.as_ref());
        let unlisted = ran
            .into_iter()
            .flat_map(|on| {
                std::iter::once(&on.account).chain(on.instead_of.as_ref().map(|left| &left.account))
            })
            .chain(chosen)
            .filter(|id| !self.unlisted_accounts.contains(*id))
            .find(|id| {
                !self
                    .accounts
                    .iter()
                    .chain(&self.archived_accounts)
                    .any(|account| account.id == **id)
            })
            .cloned();
        unlisted.is_some_and(|id| self.unlisted_accounts.insert(id))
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
            self.list_failed("The list of bots came back inconsistent".into());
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
        self.list_known = true;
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
            *self.history = page.firings;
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
        if (self.automation_section() != Section::RunHistory && scope.is_none()) || !more {
            self.history_refresh = None;
            return None;
        }
        if self.shows_commands() {
            self.history_refresh = None;
            self.changed = true;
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
        if current_scope != refresh.scope
            || (self.automation_section() != Section::RunHistory && current_scope.is_none())
        {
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

    /// Whether the selected automation's decisions are shown, so the
    /// application keeps the titles of the sessions they name current.
    pub fn shows_decisions(&self) -> bool {
        !self.shows_commands() && self.decisions.is_some()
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
            || self.section != Section::Automations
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
        if self.shows_commands() {
            self.changed = true;
            return None;
        }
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
        // A run opened from it stays as it is; it is read, and found to be
        // gone, once the run is closed.
        if self.run.is_some() {
            return;
        }
        let id = selected.id;
        if self.rows.iter().any(|row| row.id == id)
            || !(complete || listed_through.is_some_and(|through| id <= through))
        {
            return;
        }
        let notice = removed(selected);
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
        self.notice = Some(notice);
    }

    /// Reads the newest lifecycle receipts again while they show, after the
    /// poll's other reads of the open automation.
    fn read_lifecycle(&mut self) -> Option<Effect> {
        let id = self.selected.as_ref()?.id;
        if self.lifecycle_open != Some(id) || self.draft.is_some() || self.confirmation.is_some() {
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
            .filter(|selected| selected.definition.has_permission_prompt())?
            .id;
        if self
            .decisions
            .as_ref()
            .is_none_or(|decisions| decisions.automation != id)
        {
            self.decisions = Some(Decisions {
                automation: id,
                all: false,
                list: None,
                error: None,
            });
        }
        let request = self.decisions_request(id);
        self.request(Pending::Decisions { id }, request)
    }

    fn decisions_request(&self, id: Uuid) -> Request {
        let all = self
            .decisions
            .as_ref()
            .is_some_and(|decisions| decisions.automation == id && decisions.all);
        Request::PromptDecisions {
            automation: Some(id),
            session: None,
            // One more than is shown says whether there are more.
            limit: if all {
                crate::automations::prompts::MAX_HISTORY
            } else {
                RECENT_DECISIONS + 1
            },
        }
    }

    /// Shows what agents asked for, for [`Action::SelectProposal`].
    pub fn set_proposals(&mut self, proposals: &[crate::automations::ProposalSummary]) {
        self.proposals = proposals.to_vec();
    }

    /// The automation the user opened since the last call, if any: one they
    /// selected, not one a poll read again or that shows again after the
    /// window's process was replaced, and not a selection held back while they
    /// decide about an unsaved draft.
    pub fn take_opened(&mut self) -> Option<Uuid> {
        // One read behind the commands is seen once they are left.
        if self.shows_commands() {
            return None;
        }
        self.opened
            .take()
            .filter(|id| self.selected.as_ref().is_some_and(|open| open.id == *id))
    }

    /// The runs that failed or were cut off among those a page the user
    /// opened, or came back to, has just listed. Those that only join it while
    /// it is open are left out, as are those of a page that shows again after
    /// the window's process was replaced: nobody need be looking then.
    pub fn take_listed_runs(&mut self) -> Vec<crate::model::RunId> {
        std::mem::take(&mut self.listed_runs)
    }

    /// The reads expected to follow the one in flight, which the application
    /// makes at the same time, to have their replies on the way by when they
    /// are asked for. On a link with a long round trip an automation and its
    /// runs then arrive after one rather than after one each. A wrong guess
    /// costs only its read.
    pub fn read_with(&self) -> Vec<Request> {
        let (id, listed) = match self.pending {
            Some((_, Pending::Show { id })) => (id, false),
            Some((_, Pending::RefreshAutomation)) => match &self.selected {
                Some(selected) => (selected.id, self.list_owed && self.rows.len() <= PAGE),
                None => return Vec::new(),
            },
            Some((_, Pending::List { append: false })) => match &self.selected {
                Some(selected) => (selected.id, false),
                None => return Vec::new(),
            },
            _ => return Vec::new(),
        };
        let mut requests = Vec::new();
        if matches!(self.pending, Some((_, Pending::List { .. }))) {
            requests.push(Request::Show { id });
        }
        requests.push(Request::History {
            id: Some(id),
            before: None,
            limit: PAGE,
        });
        let selected = self.selected.as_ref().filter(|selected| selected.id == id);
        let row = self.rows.iter().find(|row| row.id == id);
        let answers = selected.map_or_else(
            || row.is_some_and(Summary::has_permission_prompt),
            |selected| selected.definition.has_permission_prompt(),
        );
        if answers {
            requests.push(self.decisions_request(id));
        }
        if self.lifecycle_open == Some(id)
            && matches!(self.pending, Some((_, Pending::RefreshAutomation)))
        {
            requests.push(Request::Audit {
                id,
                before: None,
                limit: PAGE,
            });
        } else if selected.is_none() && row.is_some_and(|row| !row.enabled) {
            requests.push(Request::Audit {
                id,
                before: None,
                limit: PAUSE_CAUSE_EVENTS,
            });
        }
        if listed {
            requests.push(Request::List {
                after: None,
                limit: PAGE,
            });
        }
        requests
    }

    pub fn update(&mut self, action: Action) -> Option<Effect> {
        if !action.background() {
            self.returning = None;
            self.menu_open = None;
        }
        // Whatever else the person turns to takes the place of a file they
        // haven't imported, once they agree to lose what they chose there.
        // Reading again, or picking another file, leaves it for now.
        if self.reviews_import()
            && self.discard_draft.is_none()
            && !action.background()
            && !matches!(action, Action::Refresh)
        {
            let touched = self.import.as_ref().is_some_and(|import| import.touched());
            if touched && !self.importing() {
                self.hold_back(action, Loses::Import);
                return None;
            }
            if !matches!(action, Action::PickImport) {
                self.close_import();
            }
        }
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
        // anything the person does in between leaves it to be read by itself.
        // Ignore Refresh while Commands is showing so it doesn't mutate
        // pending state, errors, or confirmations behind Commands. A Tick
        // reads only the list then.
        if self.shows_commands() && matches!(action, Action::Refresh) {
            return None;
        }
        if !matches!(action, Action::Tick | Action::Received { .. }) {
            self.list_changed |= std::mem::take(&mut self.list_owed);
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
        // A failed read frees the controls too: the daemon refuses a command
        // that names a revision out of date.
        if read_answered.is_some()
            && let Some((_, pending)) = self.pending
        {
            if pending.reads_automation() {
                self.unconfirmed = None;
            }
            if pending.reads_list() {
                self.list_changed |= read_answered == Some(false);
            }
        }
        if read_answered == Some(false) {
            self.pass_failed = true;
            self.changed = true;
        }
        let succeeded = matches!(
            (&action, self.pending),
            (Action::Received { sequence, result }, Some((expected, _)))
                if *sequence == expected && result.is_ok()
        ) || matches!(
            (&action, self.pending),
            (Action::DevicesChosen { sequence, result }, Some((expected, _)))
                if *sequence == expected && result.is_ok()
        );
        let settles = !action.background()
            || matches!(
                action,
                Action::Received { .. } | Action::DevicesChosen { .. }
            );
        let mut effect = self.apply(action);
        if !self.pending.is_some_and(|(_, pending)| pending.command())
            && let Some(next) = self.open_after_command.take()
            && succeeded
            && self.draft.is_none()
            && !self.shows_commands()
        {
            // The page the command was given on is left, so what it goes on
            // to read for that page is not needed.
            self.clear_error();
            effect = self.apply(Action::Select(next)).or(effect);
        }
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
        if settles {
            self.rest();
        }
        effect
    }

    /// Asks whether to lose what isn't saved, and does `action` once told to.
    fn hold_back(&mut self, action: Action, loses: Loses) {
        self.discard_generation = self.discard_generation.wrapping_add(1);
        self.discard_draft = Some(HeldBack {
            generation: self.discard_generation,
            loses,
            action,
            asks: None,
        });
    }

    /// Reads, once the open automation's own reads are done, why the system
    /// paused it when the receipts at hand don't say, for what its buttons
    /// offer and why they can't be pressed.
    fn read_pause_cause(&mut self) -> Option<Effect> {
        if self.shows_commands()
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
    fn system_pause(&self) -> Option<SystemPause> {
        let selected = self
            .selected
            .as_ref()
            .filter(|selected| !selected.enabled)?;
        match self.current_lifecycle() {
            Some(events) => last_system_pause(events),
            None => {
                self.pause_cause
                    .filter(|read| {
                        read.id == selected.id && read.updated_ms == selected.updated_ms
                    })?
                    .pause
            }
        }
    }

    /// The doubt on record about the folder of `automation`: the one that
    /// paused it, or of one that only answers prompts, which stays on and fails
    /// each time, the one its last run failed over.
    fn recorded_folder_doubt(&self, automation: &Automation) -> Option<StartProblem> {
        if !automation.enabled {
            return StartProblem::folder_doubt(automation.paused_because.as_deref()?);
        }
        if !automation.definition.only_answers_prompts() {
            return None;
        }
        self.history
            .iter()
            .filter(|firing| {
                firing.automation == automation.id
                    && firing.revision == automation.execution_revision
                    && firing.state != crate::automations::FiringState::Skipped
            })
            .max_by_key(|firing| (firing.created_ms, firing.id))?
            .folder_doubt()
    }

    /// The doubt about a folder that the last command was refused for. An
    /// earlier daemon's refusal names its own remedy, and such a daemon can't
    /// be asked to only look at the folder.
    fn refused_folder(&self) -> Option<StartProblem> {
        self.error
            .as_deref()
            .filter(|error| self.error_is_command && !StartProblem::was_folder_doubt(error))
            .and_then(StartProblem::folder_doubt)
    }

    /// The confirmation to offer for the open automation's folder. What the
    /// daemon just refused a command for is newer than what is on record.
    fn folder_press(&self) -> Option<FolderPress> {
        let selected = self.selected.as_ref()?;
        // The button stays, with nothing to press, while it is being answered.
        if let Some(press) = self.pending.and_then(|(_, pending)| pending.folder_press()) {
            return (press.automation == selected.id).then_some(press);
        }
        if selected.blocked.is_some() {
            return None;
        }
        let recorded = self.recorded_folder_doubt(selected);
        Some(FolderPress {
            automation: selected.id,
            revision: selected.revision,
            doubt: self.refused_folder().or(recorded)?,
            shown_command: shown_command(selected),
            // A saved command may say something else by now, which its
            // page shows before it is agreed to.
            resumes: selected.enabled
                || selected.definition.command.is_none()
                    && (recorded.is_some()
                        || self.unresumed == Some((selected.id, selected.revision))),
        })
    }

    /// Asks the daemon to turn the automation on, or, for one that stays off,
    /// only what it would say to that: without the person's confirmation it
    /// refuses once it has looked at the folder.
    fn check_folder(&mut self, press: FolderPress) -> Option<Effect> {
        self.request(
            Pending::CheckFolder(press),
            Request::SetEnabled {
                id: press.automation,
                revision: press.revision,
                enabled: true,
                confirmed: press.resumes,
                shown_command: press.shown_command,
            },
        )
    }

    /// Saves the open automation unchanged, which gives it the folder now at
    /// its path.
    fn save_folder(&mut self, press: FolderPress) -> Option<Effect> {
        let selected = self
            .selected
            .as_ref()
            .filter(|selected| selected.id == press.automation)?;
        let request = Request::Edit {
            id: selected.id,
            revision: press.revision,
            definition: selected.definition.clone(),
        };
        self.request(Pending::SaveFolder(press), request)
    }

    /// Says that the open automation has its folder but is still off, and
    /// why. Pressing the button again, should the folder be in doubt again,
    /// still turns it on.
    fn stays_paused(&mut self, refusal: &str) -> String {
        self.unresumed = self
            .selected
            .as_ref()
            .map(|saved| (saved.id, saved.revision));
        let why = crate::design::failure_cause(refusal);
        if StartProblem::folder_doubt(why).is_some() {
            format!("{FOLDER_STILL_PAUSED}\n{why}")
        } else {
            format!("{FOLDER_STILL_PAUSED} Turn it on at the top.\n{why}")
        }
    }

    /// Drops the open automation's lifecycle receipts, and with them what
    /// was read of its pause, so both are read again when it is shown.
    fn forget_lifecycle(&mut self) {
        self.lifecycle = None;
        self.pause_cause = None;
    }

    fn apply(&mut self, action: Action) -> Option<Effect> {
        if matches!(action, Action::ShowCommands) {
            self.show_commands();
            return None;
        }
        // It changes nothing else, whatever is under way.
        if let Action::CommandRead { id, result } = action {
            if let Some(read) = self
                .draft
                .as_mut()
                .and_then(|draft| draft.command_read.as_mut())
                .filter(|read| read.id == id)
            {
                read.text = Some(std::sync::Arc::unwrap_or_clone(result).map(Box::new));
            }
            return None;
        }
        if let Action::DevicesRead { form, result } = action {
            self.devices_read(form, std::sync::Arc::unwrap_or_clone(result));
            return None;
        }
        if let Action::AnswersRead { automation, result } = action {
            self.answers_read(automation, std::sync::Arc::unwrap_or_clone(result));
            return None;
        }
        if let Action::DevicesChosen { sequence, result } = action {
            return self.devices_chosen(sequence, std::sync::Arc::unwrap_or_clone(result));
        }
        // Whatever else the person does closes it; see `update`.
        if let Action::Menu(open) = action {
            self.menu_open = self
                .selected
                .as_ref()
                .filter(|_| open)
                .map(|selected| selected.id);
            return self
                .menu_open
                .map(|_| Effect::EnterMenu(more_menu::content_id()));
        }
        if let Action::DismissMenu(opener) = action {
            return Some(Effect::ReturnFocus(opener));
        }
        // Reads go on beneath the form. Once submitted, the command stays
        // as it was sent until the daemon answers.
        match action {
            Action::OpenTriggerForm | Action::TriggerForm(_) | Action::CloseTriggerForm
                if self
                    .pending
                    .is_some_and(|(_, pending)| pending.adds_trigger()) =>
            {
                return None;
            }
            Action::OpenTriggerForm => {
                let selected = self.selected.as_ref()?;
                self.trigger_form = Some(TriggerForm::new(selected.id));
                self.focus = Some(trigger_form::command_id());
                return None;
            }
            Action::TriggerForm(edit) => {
                self.trigger_form.as_mut()?.edit(edit);
                return None;
            }
            Action::CloseTriggerForm => {
                self.trigger_form = None;
                self.focus = Some(trigger_form::opener_id());
                return None;
            }
            Action::TimeLimitInput(_) | Action::CloseTimeLimit
                if self
                    .pending
                    .is_some_and(|(_, pending)| pending.mutates_time_limit()) =>
            {
                return None;
            }
            Action::OpenTimeLimit {
                bot,
                target,
                seconds: _,
            } => {
                self.notice = None;
                if let Some(selected) = self.time_limit_target_bot(bot) {
                    let Some(current) = time_limit_of(&selected.definition, target) else {
                        self.set_error("This bot no longer has that command.".into(), true);
                        return None;
                    };
                    self.time_limit_form = Some(TimeLimitForm {
                        bot,
                        target,
                        value: current.to_string(),
                        error: None,
                    });
                    self.focus = Some(time_limit_input_id());
                    return None;
                }
                return self.request(
                    Pending::LoadForTimeLimit { target },
                    Request::Show { id: bot },
                );
            }
            Action::TimeLimitInput(value) => {
                if let Some(form) = &mut self.time_limit_form {
                    form.value = value;
                    form.error = None;
                }
                return None;
            }
            Action::CloseTimeLimit => {
                let target = self.time_limit_form.take().map(|form| form.target);
                if let Some(target) = target {
                    self.focus = Some(time_limit_opener_id(target));
                }
                return None;
            }
            Action::SaveTimeLimit => {
                let (bot, target, value) = {
                    let form = self.time_limit_form.as_mut()?;
                    let parsed = form
                        .value
                        .trim()
                        .parse::<u32>()
                        .ok()
                        .filter(|s| (1..=crate::automations::MAX_PRECHECK_SECONDS).contains(s));
                    let Some(seconds) = parsed else {
                        form.error = Some(match form.target {
                            TimeLimitTarget::Trigger(_) => format!(
                                "Enter how long the command may take, from 1 to {} seconds",
                                crate::automations::MAX_PRECHECK_SECONDS
                            ),
                            TimeLimitTarget::Precheck => format!(
                                "Enter how many seconds the first command may run, from 1 to {}",
                                crate::automations::MAX_PRECHECK_SECONDS
                            ),
                        });
                        return None;
                    };
                    (form.bot, form.target, seconds)
                };
                let Some(selected) = self.time_limit_target_bot(bot) else {
                    return None;
                };
                let mut definition = selected.definition.clone();
                let invalid = match target {
                    TimeLimitTarget::Precheck => match definition.precheck.as_mut() {
                        Some(precheck) => {
                            precheck.timeout_seconds = value;
                            None
                        }
                        None => Some("This bot no longer runs a command first.".into()),
                    },
                    TimeLimitTarget::Trigger(index) => {
                        let when = if index == 0 {
                            Some(&mut definition.when)
                        } else {
                            definition.bot.extra_triggers.get_mut(index - 1)
                        };
                        match when {
                            Some(When::ShellCommand {
                                timeout_seconds, ..
                            }) => {
                                *timeout_seconds = value;
                                None
                            }
                            _ => Some("That trigger is no longer a command trigger.".into()),
                        }
                    }
                };
                let error = invalid.or_else(|| definition.validate().err());
                if let Some(error) = error {
                    if let Some(form) = &mut self.time_limit_form {
                        form.error = Some(error);
                    }
                    return None;
                }
                self.notice = None;
                return self.edit_time_limit(bot, definition);
            }
            _ => {}
        }
        if let Action::SelectProposal(id) = action {
            if self
                .pending
                .is_some_and(|(_, pending)| !pending.background_read())
            {
                return None;
            }
            let proposal = self.proposals.iter().find(|proposal| proposal.id == id)?;
            return Some(Effect::ReviewProposal {
                id: proposal.id,
                revision: proposal.revision,
            });
        }
        if self.shows_commands() && matches!(action, Action::Refresh) {
            return None;
        }
        // Switching back to an Automations view from Commands always reveals
        // the Automations surface first so any retained draft, notice, or
        // in-flight mutation is visible rather than hidden behind Commands.
        // Supersede any stale non-mutating read started before entering
        // Commands so the clicked tab takes effect cleanly.
        if self.shows_commands() && matches!(action, Action::AllHistory | Action::Select(_)) {
            self.leave_commands();
            if self.pending.is_some_and(|(_, pending)| !pending.command()) {
                self.set_aside_read();
                self.pending = None;
            }
        }
        if self.discard_draft.is_some() && !action.background() && !action.answers_draft_dialog() {
            return None;
        }
        // The list opens and closes whatever is being read.
        if let Action::Devices(action) = action {
            return self.act_on_devices(action);
        }
        if matches!(action, Action::ReadDevices) {
            self.read_devices_again();
            return None;
        }
        if matches!(action, Action::PickImport) {
            if self.draft_dirty() {
                self.hold_back(action, Loses::Form);
                return None;
            }
            return Some(Effect::PickImport);
        }
        // The sidebar shows the list, whatever the pane is on.
        if matches!(action, Action::More | Action::ReadList) {
            if self
                .pending
                .is_some_and(|(_, pending)| !pending.background_read())
                || (matches!(action, Action::More)
                    && (!self.more
                        || matches!(self.pending, Some((_, Pending::List { append: true })))))
            {
                return None;
            }
            self.set_aside_read();
            self.pending = None;
            // What the pane says went wrong isn't about the list.
            let error = self.error.clone();
            let read = if matches!(action, Action::More) {
                self.read_next_page()
            } else {
                self.list_changed = false;
                self.read_list()
            };
            self.error = error;
            return read;
        }
        if let Action::KeepDraft(generation) | Action::DiscardDraft(generation) = &action {
            if self
                .discard_draft
                .as_ref()
                .is_none_or(|held| held.generation != *generation)
            {
                return None;
            }
            let held = self.discard_draft.take().expect("checked draft intent");
            if matches!(action, Action::DiscardDraft(_)) {
                match held.loses {
                    // A form beneath it is asked about in its turn.
                    Loses::Import => self.close_import(),
                    Loses::Form => self.draft = None,
                }
                let effect = self.apply(held.action);
                if let Some((id, asks)) = held.asks {
                    self.do_once_read(id, asks.action, asks.seen);
                }
                return effect;
            }
            return None;
        }
        if let Action::Bot {
            id,
            revision,
            action,
        } = action
        {
            return self.act_on(id, revision, action);
        }
        if let Action::Received { sequence, result } = action {
            let (expected, pending) = self.pending?;
            if expected != sequence {
                return None;
            }
            let asks = self
                .asks
                .take()
                .filter(|(read, _)| *read == sequence)
                .map(|(_, asks)| asks);
            self.pending = None;
            let result =
                std::sync::Arc::try_unwrap(result).unwrap_or_else(|result| (*result).clone());
            if let Pending::RefreshHistory { scope } = pending {
                let current_scope = self.selected.as_ref().map(|automation| automation.id);
                if scope != current_scope
                    || (scope.is_none() && self.automation_section() != Section::RunHistory)
                {
                    return None;
                }
                match &result {
                    Ok(Response::History(page)) if self.valid_history_page(scope, None, page) => {}
                    Err(_) => {}
                    _ => {
                        // Its error is left to be read, not read over.
                        self.returned = false;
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
                            if self.notice.as_deref() == Some(ANSWERING)
                                && decisions.list.as_ref() != Some(&list)
                            {
                                self.notice = None;
                            }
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
                let pause = match result {
                    Ok(Response::Audit(page))
                        if page.events.iter().all(|event| event.automation == id) =>
                    {
                        last_system_pause(&page.events)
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
                        pause,
                    });
                }
                return self.read_list_beside();
            }
            if let Pending::Agreed { id, action } = pending {
                let read = self.selected.as_ref().filter(|read| read.id == id)?;
                self.changed = true;
                // The record doesn't say who turned it on, which what is
                // remembered here does.
                let agreed = self.agreed_to(id).is_none()
                    && matches!(&result, Ok(Response::Audit(page))
                        if bot_action::agreed_before(read, &page.events));
                if agreed {
                    let asked = action.on_page(read)?;
                    return self.apply(asked);
                }
                let changed = matches!(&result, Ok(Response::Audit(page))
                    if bot_action::changed_since_on(read, self.agreed_to(id), &page.events));
                self.say_read_first(id, action, changed);
                self.focus = action.button_id();
                return self.request(
                    Pending::History { append: false },
                    Request::History {
                        id: Some(id),
                        before: None,
                        limit: PAGE,
                    },
                );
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
                            .unwrap_or_else(|| "The list of bots came back inconsistent".into());
                        self.list_failed(error);
                    }
                }
                return None;
            }
            if let (Pending::CheckFolder(press), Err(refusal)) = (pending, &result)
                && (StartProblem::folder_doubt(refusal) == Some(press.doubt)
                    || (!press.resumes && refusal.contains(crate::automations::CONFIRM_ENABLING)))
            {
                // It is still what the person was shown, or the very folder
                // the automation was saved with.
                return self.save_folder(press);
            }
            if matches!(pending, Pending::CheckSave) {
                return self.save_checked(&result);
            }
            let result = match pending {
                Pending::CheckTriggers { adds } => match self.triggers_checked(adds, result) {
                    Ok(saves) => return saves,
                    Err(refusal) => Err(refusal),
                },
                Pending::CheckTimeLimit => {
                    match self.checked_edit(Pending::SaveTimeLimit, result) {
                        Ok(saves) => return saves,
                        Err(refusal) => Err(refusal),
                    }
                }
                _ => result,
            };
            let pending = match pending {
                Pending::Resave if self.save_landed(&result) => Pending::Save,
                Pending::Resave => return self.read_after_refusal(result),
                pending => pending,
            };
            match result {
                Err(error) => {
                    let error = match pending {
                        Pending::ResumeFolder(_) => self.stays_paused(&error),
                        Pending::EnableSaved {
                            dropped_devices, ..
                        } => {
                            // Its runs are still to be read.
                            self.changed = true;
                            let why = crate::design::failure_cause(&error);
                            let paused = saved_notice(SAVED_STILL_PAUSED, dropped_devices);
                            format!("{paused}\n{why}")
                        }
                        _ => error,
                    };
                    if let (Pending::Save, Some(draft)) = (pending, &mut self.draft) {
                        let id = draft.base.map_or(draft.new_id, |(id, _)| id);
                        draft.refusal = Some(error);
                        return self.request(Pending::Resave, Request::Show { id });
                    }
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
                        self.list_failed(error);
                        return None;
                    }
                    if matches!(pending, Pending::List { append: true }) {
                        self.more_failure = Some(error);
                        return None;
                    }
                    let nothing = crate::automations::prompts::NOTHING_WAITS;
                    if matches!(pending, Pending::AnswerWaiting)
                        && error.lines().any(|line| line == nothing)
                    {
                        self.notice = Some(format!("{nothing}."));
                        return None;
                    }
                    let gone = error.contains(crate::automations::RUN_DETAILS_EXPIRED);
                    // No poll retries a run or an automation the person asked
                    // for and could not open, so a poll's success must not
                    // erase why it did not.
                    let opening = match pending {
                        Pending::ViewRun(_) => self.run.is_none(),
                        Pending::Show { .. } => true,
                        _ => false,
                    };
                    match (&mut self.trigger_form, &mut self.time_limit_form) {
                        // Beside what was written, which stays.
                        (Some(form), _)
                            if pending.adds_trigger()
                                && StartProblem::folder_doubt(&error).is_none() =>
                        {
                            form.error = Some(error);
                        }
                        (_, Some(form))
                            if pending.mutates_time_limit()
                                && StartProblem::folder_doubt(&error).is_none()
                                && self.selected.as_ref().is_some_and(|s| {
                                    s.id == form.bot && !self.is_all_history()
                                }) =>
                        {
                            form.error = Some(error);
                        }
                        _ => {
                            if pending.mutates_time_limit() {
                                self.time_limit_bot = None;
                                self.time_limit_form = None;
                            }
                            self.set_error(error, pending.command() || opening);
                        }
                    }
                    if let Pending::ViewRun(run) = pending
                        && opening
                        && !gone
                    {
                        self.unopened = Some(run);
                        if std::mem::take(&mut self.reads_again) {
                            self.focus = Some(retry_run_button_id());
                        }
                    }
                    // It may be refused because it changed since it was read
                    // here, which is read again before anything else is done.
                    if matches!(
                        pending,
                        Pending::Mutate
                            | Pending::AnswerWaiting
                            | Pending::Turn { .. }
                            | Pending::CheckTriggers { .. }
                            | Pending::EditTriggers { .. }
                            | Pending::CheckTimeLimit
                            | Pending::SaveTimeLimit
                    ) {
                        self.unconfirmed = self.selected.as_ref().map(|open| open.id);
                        self.changed = true;
                    }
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
                    self.list_known = true;
                    self.more_failure = None;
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
                    let listed: BTreeSet<Uuid> = self.rows.iter().map(|row| row.id).collect();
                    let (more, through) = (self.more, self.after);
                    self.forget_unsent(|id| {
                        !listed.contains(&id)
                            && (!more || through.is_some_and(|through| id <= through))
                    });
                    if matches!(pending, Pending::RefreshList) {
                        let complete = !self.more;
                        let through = self.after;
                        self.notice_selected_removed(through, complete);
                        // An open automation past the page read keeps its row.
                        if let Some(row) = open_row.filter(|row| {
                            self.selected
                                .as_ref()
                                .is_some_and(|selected| selected.id == row.id)
                                && !(complete || through.is_some_and(|through| row.id <= through))
                                && !self.rows.iter().any(|listed| listed.id == row.id)
                        }) {
                            self.rows.push(row);
                        }
                    }
                    if self.every_page
                        && matches!(pending, Pending::List { append: true })
                        && self.next_page_owed()
                    {
                        let error = self.error.clone();
                        let read = self.read_next_page();
                        self.error = error;
                        return read;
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
                    if self.agrees_by(&pending, &automation) {
                        self.agree_to(&automation);
                    }
                    if let Some(row) = self.rows.iter_mut().find(|row| row.id == id) {
                        *row = Summary {
                            waiting: row.waiting.take(),
                            ..automation.summary(row.last_state)
                        };
                    } else {
                        self.rows.push(automation.summary(None));
                        self.rows.sort_by_key(|row| row.id);
                    }
                    let for_time_limit_bot = (matches!(
                        pending,
                        Pending::LoadForTimeLimit { .. }
                            | Pending::CheckTimeLimit
                            | Pending::SaveTimeLimit
                    ) && (self.is_all_history()
                        || self.selected.as_ref().is_none_or(|s| s.id != id)))
                        || (matches!(pending, Pending::EnableSaved { .. })
                            && self.time_limit_bot.as_ref().is_some_and(|b| b.id == id));
                    let before = if for_time_limit_bot {
                        self.time_limit_bot
                            .replace(automation)
                            .filter(|before| before.id == id && before.enabled)
                            .map(|before| *before)
                    } else {
                        if self.selected.as_ref().map(|selected| selected.id) != Some(id) {
                            self.forget_lifecycle();
                        }
                        self.time_limit_bot = None;
                        let before = self
                            .selected
                            .replace(*automation)
                            .filter(|before| before.id == id && before.enabled);
                        self.show_read_first();
                        if matches!(pending, Pending::Show { .. }) && !self.is_returning() {
                            self.opened = Some(id);
                        }
                        before
                    };
                    if matches!(pending, Pending::Save) {
                        if let Some(choose) = self.choose_devices() {
                            return Some(choose);
                        }
                        if self.keeps_unread_devices() {
                            return None;
                        }
                        let draft = self.draft.take();
                        if let Some(turns_on) = self.saved(draft) {
                            return Some(turns_on);
                        }
                    } else if let Pending::EnableSaved {
                        was_on,
                        dropped_devices,
                    } = pending
                    {
                        let saved = if was_on {
                            "Saved."
                        } else {
                            "Saved and turned on."
                        };
                        self.notice = Some(saved_notice(saved, dropped_devices));
                    } else if let Pending::LoadForTimeLimit { target } = pending {
                        let current = self
                            .time_limit_target_bot(id)
                            .and_then(|saved| time_limit_of(&saved.definition, target));
                        if let Some(current) = current {
                            self.time_limit_form = Some(TimeLimitForm {
                                bot: id,
                                target,
                                value: current.to_string(),
                                error: None,
                            });
                            self.focus = Some(time_limit_input_id());
                        } else {
                            self.set_error("This bot no longer has that command.".into(), true);
                        }
                        return None;
                    } else if let Pending::SaveTimeLimit = pending {
                        let target = self.time_limit_form.take().map(|form| form.target);
                        if let Some(target) = target {
                            self.focus = Some(time_limit_opener_id(target));
                        }
                        if let Some((before, saved)) =
                            before.as_ref().zip(self.time_limit_target_bot(id))
                            && !saved.enabled
                        {
                            if !bot_action::in_same_folder(before, saved) {
                                self.set_error(
                                    format!("{SAVED_STILL_PAUSED} Its folder changed. Check it before turning it on."),
                                    true,
                                );
                                return None;
                            }
                            let request = Request::SetEnabled {
                                id,
                                revision: saved.revision,
                                enabled: true,
                                confirmed: true,
                                shown_command: shown_command(before),
                            };
                            let pending = Pending::EnableSaved {
                                was_on: true,
                                dropped_devices: false,
                            };
                            return self.request(pending, request);
                        }
                        self.notice = Some("Saved.".into());
                        return None;
                    } else if let Pending::EditTriggers { adds } = pending {
                        // The row or the form the keyboard was in is gone.
                        if adds {
                            self.trigger_form = None;
                        }
                        self.focus = Some(trigger_form::opener_id());
                        // The person's own change needs no other press.
                        if let Some((before, saved)) = before.zip(self.selected.as_ref())
                            && !saved.enabled
                        {
                            // The folder can change between the check and the
                            // edit. The trigger was saved, not that consent.
                            if !bot_action::in_same_folder(&before, saved) {
                                self.set_error(
                                    format!("{SAVED_STILL_PAUSED} Its folder changed. Check it before turning it on."),
                                    true,
                                );
                                return None;
                            }
                            let request = Request::SetEnabled {
                                id,
                                revision: saved.revision,
                                enabled: true,
                                confirmed: true,
                                shown_command: shown_command(&before),
                            };
                            let pending = Pending::EnableSaved {
                                was_on: true,
                                dropped_devices: false,
                            };
                            return self.request(pending, request);
                        }
                        self.notice = Some("Saved.".into());
                    } else if let (Pending::SaveFolder(press), Some(saved)) =
                        (pending, &self.selected)
                    {
                        if press.resumes && !saved.enabled {
                            let request = Request::SetEnabled {
                                id: saved.id,
                                revision: saved.revision,
                                enabled: true,
                                confirmed: true,
                                shown_command: press.shown_command,
                            };
                            return self.request(Pending::ResumeFolder(press), request);
                        }
                        self.notice = Some(
                            if saved.enabled {
                                "Saved."
                            } else {
                                SAVED_PAUSED
                            }
                            .into(),
                        );
                    } else if self
                        .notice
                        .as_deref()
                        .is_some_and(|notice| notice.starts_with(SAVED_PAUSED))
                        && self.selected.as_ref().is_some_and(|read| read.enabled)
                    {
                        // Enabled from another window or the command line.
                        self.notice = None;
                    }
                    if self.selected.as_ref().is_some_and(|read| read.enabled)
                        && self.error.as_deref().is_some_and(|error| {
                            error.starts_with(FOLDER_STILL_PAUSED)
                                || error.starts_with(SAVED_STILL_PAUSED)
                        })
                    {
                        self.clear_error();
                    }
                    if self.shows_commands() {
                        self.changed = true;
                        return None;
                    }
                    if let Some(asks) = asks
                        && let Some(read) = &self.selected
                        && let Some(asked) = asks.action.on_page(read)
                    {
                        match asks.agreement(read, self.agreed_to(id)) {
                            Agreement::Given => {
                                // Its runs are read after that.
                                self.changed = true;
                                return self.apply(asked);
                            }
                            Agreement::OnRecord => {
                                return self.request(
                                    Pending::Agreed {
                                        id,
                                        action: asks.action,
                                    },
                                    Request::Audit {
                                        id,
                                        before: None,
                                        limit: PAUSE_CAUSE_EVENTS,
                                    },
                                );
                            }
                            // Its page shows what it would run, and the
                            // button beside that is one press away.
                            Agreement::Wanted => {
                                self.focus = asks.action.button_id();
                                // Whoever opened it may have said more.
                                if self.read_first.is_none() {
                                    self.say_read_first(id, asks.action, false);
                                }
                            }
                        }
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
                    // The run's own row goes on to say how it is doing.
                    if self.requested_run.is_some_and(|asked| {
                        page.firings.iter().any(|firing| {
                            firing.id == asked
                                && firing.state != crate::automations::FiringState::Accepted
                        })
                    }) {
                        self.requested_run = None;
                        self.notice = None;
                    }
                    self.history_status = HistoryStatus::Loaded;
                    let refreshes = matches!(pending, Pending::RefreshHistory { .. });
                    if (std::mem::take(&mut self.returned) || !refreshes) && !self.is_returning() {
                        use crate::automations::FiringState::{Failed, Interrupted};
                        self.listed_runs.extend(
                            page.firings
                                .iter()
                                .filter(|firing| matches!(firing.state, Failed | Interrupted))
                                .filter_map(|firing| firing.run),
                        );
                    }
                    if refreshes {
                        // New runs join the loaded pages at the top; older
                        // pages are read again below for runs still settling.
                        let newest = page.firings.iter().map(history_key).min();
                        let more = page.next.is_some();
                        self.drop_missing_settled_history(None, &page);
                        if self.history.is_empty() {
                            *self.history = page.firings;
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
                    self.run_result.show(&run_page::said(&detail));
                    self.refresh_last_outcome(&detail.firing, false);
                    // The run it was asked of has ended, and says how itself.
                    if !detail.firing.state.is_active()
                        && self
                            .run
                            .as_ref()
                            .is_some_and(|shown| shown.firing.id == detail.firing.id)
                        && self.notice.as_deref() == Some(CANCELLATION_REQUESTED)
                    {
                        self.notice = None;
                    }
                    if matches!(pending, Pending::OpenRun) {
                        self.run = Some(detail.clone());
                        return Some(Effect::OpenRun(detail));
                    }
                    let read = if matches!(pending, Pending::ViewRun(_)) {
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
                    // A run that waits says what holds it, in full where its note
                    // opens with that.
                    self.requested_run = Some(firing.id);
                    self.notice = Some(match firing.note() {
                        Some(why)
                            if firing
                                .waits_for()
                                .is_some_and(|waits| why.starts_with(waits)) =>
                        {
                            format!("Run requested. {why}")
                        }
                        _ => format!("Run requested: {}", cagents_ui_kit::bot::run_label(&firing)),
                    });
                    if let Some(current) = self
                        .history
                        .iter_mut()
                        .find(|current| current.id == firing.id)
                    {
                        *current = *firing;
                    } else {
                        self.history.insert(0, *firing);
                    }
                }
                Ok(Response::Removed) => {
                    self.forget_lifecycle();
                    if let Some(selected) = self.selected.take() {
                        self.rows.retain(|row| row.id != selected.id);
                        self.last_firings.remove(&selected.id);
                        self.forget_unsent(|id| id == selected.id);
                        self.notice = Some(removed(&selected));
                    }
                }
                Ok(Response::CancellationRequested) => {
                    self.notice = Some(CANCELLATION_REQUESTED.into());
                }
                Ok(Response::Proposal(_) | Response::Proposals(_)) => {
                    self.set_error(
                        "Unexpected automation approval response".into(),
                        pending.command(),
                    );
                }
                Ok(Response::PromptAnswering(_)) if matches!(pending, Pending::AnswerWaiting) => {
                    self.notice = Some(ANSWERING.into());
                    self.changed = true;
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
            let asked = AskedRun::Noticed(run);
            self.reads_again = self.unopened == Some(asked);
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
            self.time_limit_form = None;
            self.time_limit_bot = None;
            self.forget_lifecycle();
            self.set_section(Section::Automations);
            self.run = None;
            self.history.clear();
            self.history_next = None;
            return self.request(Pending::ViewRun(asked), Request::ShowRun { run });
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
        // What is written in the form goes with none of the list's reads, and
        // opening or leaving one with none of what is read beneath it.
        if let Some((_, pending)) = self.pending
            && !(pending.reads_list() && action.edits_form())
            && !(matches!(action, Action::AddBuiltin(_) | Action::CancelEdit) && !pending.command())
        {
            // Opening a run's chat changes nothing, so it gives way as well.
            let chooses_another = match &action {
                Action::Select(id) => {
                    matches!(pending, Pending::OpenRun)
                        || (self.fills_page() && self.current_row() != Some(*id))
                }
                Action::AllHistory => self.fills_page(),
                // What the page offers doesn't wait for its runs.
                Action::Edit
                | Action::Duplicate
                | Action::Enable(_)
                | Action::RunNow(_)
                | Action::Pause(_)
                | Action::AddTrigger { .. }
                | Action::RemoveTrigger { .. }
                | Action::Remove
                    if self.selected.is_some() && self.fills_page() =>
                {
                    self.history_status = HistoryStatus::Unrequested;
                    self.changed = true;
                    true
                }
                // Nor is a press that starts or stops it lost to another read.
                Action::Enable(_) | Action::RunNow(_) | Action::Pause(_)
                    if self.selected.is_some() && !pending.command() =>
                {
                    self.set_aside_read();
                    true
                }
                _ => false,
            };
            if !(pending.background_read() || chooses_another) || matches!(action, Action::Tick) {
                if let Action::Select(id) = action
                    && pending.command()
                {
                    // A new draft covers the automation it was started from.
                    let shown = self.run.is_none()
                        && self.draft.as_ref().is_none_or(|draft| draft.base.is_some())
                        && self.current_row() == Some(id);
                    self.open_after_command = (!shown).then_some(id);
                }
                return None;
            }
            // User input owns the next request. Its sequence (or no pending
            // request) fences off the superseded read's eventual response;
            // what a refresh was for is read once the input's own is done.
            if pending.background_read() {
                self.set_aside_read();
            }
            self.pending = None;
        }
        if matches!(action, Action::Tick) {
            if self.draft.is_some() || self.confirmation.is_some() {
                return None;
            }
            self.pass_failed = false;
            if std::mem::take(&mut self.list_pages_owed) && self.loaded_list_refresh.is_some() {
                return self.read_list();
            }
            if self.next_page_owed() && self.list_known {
                let error = self.error.clone();
                let read = self.read_next_page();
                self.error = error;
                return read;
            }
            // What covers the list is read first, then the list, in turns.
            let covered = self.covers_list();
            if self.list_changed && (!self.page_owed() || (covered && self.list_next)) {
                self.list_next = false;
                self.list_changed = false;
                let error = self.error.clone();
                let read = self.read_list();
                self.error = error;
                return read;
            }
            if self.shows_commands() {
                return None;
            }
            self.changed = false;
            self.list_changed &= covered;
            self.list_next = covered;
            // An automation opened from elsewhere in the window is read
            // before the list, which the next poll reads once, so the list
            // beside it holds every automation rather than that one.
            if std::mem::take(&mut self.list_wanted)
                && matches!(self.list_status, ListStatus::Unread)
                && !self.is_all_history()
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
                // The automation beneath is read once the run is closed.
                self.unconfirmed = self.selected.as_ref().map(|selected| selected.id);
                // As is a run history of every automation.
                self.returned |= self.is_all_history();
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
            if self.is_all_history() {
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
            let automation = confirmation.automation;
            return self.request(
                Pending::Mutate,
                Request::Remove {
                    id: automation.id,
                    revision: automation.revision,
                },
            );
        }
        if matches!(
            action,
            Action::AllHistory
                | Action::New
                | Action::Select(_)
                | Action::Edit
                | Action::Duplicate
                | Action::CancelEdit
                | Action::AddBuiltin(_)
                | Action::RestoreDefault
        ) && self.draft_dirty()
        {
            self.hold_back(action, Loses::Form);
            return None;
        }
        // Reading more context or moving an editor cursor is not an
        // acknowledgment. Navigation, a new command, or a form edit is.
        if let Action::Run(id) = action {
            self.reads_again = self.unopened == Some(AskedRun::Listed(id));
        }
        if self.acknowledges_error(&action) {
            self.clear_error();
        }
        self.confirmation = None;
        match action {
            Action::Refresh => {
                if let Some(run) = &self.run {
                    return self.request(
                        Pending::RefreshRun { background: false },
                        Request::ShowFiring { id: run.firing.id },
                    );
                }
                if self.is_all_history() {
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
            Action::New => {
                self.notice = None;
                self.time_limit_form = None;
                self.time_limit_bot = None;
                let mut draft = Draft::new(&self.targets, &self.accounts, None);
                // A new automation starts on the first provider still in use.
                if let Some(index) = AUTOMATION_PROVIDERS
                    .iter()
                    .position(|provider| !self.turned_off.contains(provider))
                    && index != draft.provider
                {
                    draft.start_on(index);
                }
                self.open_draft(draft);
                self.run = None;
            }
            Action::AddBuiltin(key) => {
                self.notice = None;
                let provider = self.builtin_provider.unwrap_or(Provider::Codex);
                match Draft::from_builtin(&self.targets, &self.accounts, key, provider) {
                    Some(draft) => {
                        self.open_draft(draft);
                        self.run = None;
                    }
                    None => self.set_error("Open a project to add this bot to".into(), true),
                }
            }
            // Changes left when the window went are shown before they go.
            Action::RestoreDefault
                if self
                    .selected
                    .as_ref()
                    .is_some_and(|selected| self.left_unsent(selected.id)) =>
            {
                let effect = self.update(Action::Edit);
                self.notice = Some("Discard these unsaved changes to restore the default.".into());
                return effect;
            }
            Action::RestoreDefault => {
                if let Some(selected) = &self.selected {
                    let mut draft = self.draft_of(selected);
                    if draft.restore_default(self.builtin_provider.unwrap_or(Provider::Codex)) {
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
            Action::RetryDecisions => {
                if let Some(decisions) = &mut self.decisions {
                    decisions.error = None;
                }
                return self.read_decisions();
            }
            Action::Trigger(index) if index < KINDS.len() => {
                if let Some(draft) = &mut self.draft {
                    draft.choose_trigger(index);
                }
            }
            Action::Place(place) => {
                if let Some(draft) = &mut self.draft
                    && draft.places().iter().any(|(_, offered)| *offered == place)
                {
                    draft.choose_place(place);
                }
            }
            Action::AtOnce(index) if index < MAX_AT_ONCE as usize => {
                if let Some(draft) = &mut self.draft {
                    draft.at_once = index as u32 + 1;
                }
            }
            Action::Select(id) => {
                if self.selected.as_ref().map(|automation| automation.id) != Some(id)
                    || self.run.is_some()
                    || self.is_all_history()
                {
                    self.notice = None;
                }
                self.draft = None;
                self.time_limit_form = None;
                self.time_limit_bot = None;
                self.read_first = None;
                self.set_section(Section::Automations);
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
                return self.request(Pending::Show { id }, Request::Show { id });
            }
            Action::Edit => {
                self.time_limit_form = None;
                self.time_limit_bot = None;
                let draft = self.selected.as_ref().map(|value| self.draft_of(value));
                if let Some(draft) = draft {
                    self.open_draft(draft);
                    self.notice = None;
                }
            }
            Action::Duplicate => {
                self.time_limit_form = None;
                self.time_limit_bot = None;
                if let Some(original) = &self.selected {
                    // What was left in a form of a new one isn't this one's.
                    self.draft = Some(self.duplicate_of(&original.definition));
                    self.run = None;
                    self.notice = None;
                }
            }
            Action::CancelEdit => {
                self.draft = None;
                self.notice = None;
            }
            Action::KeepDraft(_) | Action::DiscardDraft(_) => {}
            Action::Save | Action::SaveAndEnable => {
                let draft = self.draft.as_mut()?;
                draft.enables = matches!(action, Action::SaveAndEnable);
                draft.agreed_command = draft.shown_command(&self.commands);
                // Pressed again, it agrees to the folder it was told of.
                draft.folder_look = draft
                    .folder_doubt
                    .take()
                    .and(draft.base)
                    .map(|(_, revision)| (revision, Ok(())));
                draft.settle_devices();
                return self.save();
            }
            Action::ReadCommand => {
                if let Some(draft) = &mut self.draft {
                    draft.command_read = None;
                }
            }
            Action::ResetTimeout(field) => {
                if let Some(draft) = &mut self.draft {
                    let value = match field {
                        Field::Timeout => &mut draft.timeout,
                        Field::TriggerTimeout => &mut draft.trigger_timeout,
                        _ => return None,
                    };
                    *value = DEFAULT_TIMEOUT_TEXT.into();
                    self.focus = Some(timeout_input_id(field));
                }
            }
            Action::Field(field, value) => {
                if let Some(draft) = &mut self.draft {
                    *match field {
                        Field::Name => &mut draft.name,
                        Field::Model => &mut draft.launch.model,
                        Field::Timezone => &mut draft.timezone,
                        Field::Time => &mut draft.time,
                        Field::Minute => &mut draft.minute,
                        Field::Cron => &mut draft.cron,
                        Field::Timeout => &mut draft.timeout,
                        Field::TriggerLabel => &mut draft.trigger_label,
                        Field::TriggerCommand => &mut draft.trigger_command,
                        Field::TriggerInterval => &mut draft.trigger_interval,
                        Field::TriggerTimeout => &mut draft.trigger_timeout,
                    } = value;
                    if matches!(field, Field::Model) {
                        // It stays typed while it is cleared for another.
                        draft.launch.custom = true;
                    }
                }
            }
            Action::Agent(index) if index < AUTOMATION_PROVIDERS.len() => {
                if let Some(draft) = &mut self.draft {
                    draft.choose_agent(index, &self.models);
                }
            }
            Action::Account(account) => {
                if let Some(draft) = &mut self.draft
                    && draft.offers_account(account)
                {
                    draft.choose_account(account);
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
            Action::Target(index) => {
                if let Some(draft) = &mut self.draft
                    && index < draft.targets.len()
                {
                    draft.target = Some(index);
                }
            }
            Action::Permission(index) => {
                if let Some(draft) = &mut self.draft
                    && let Some(mode) = draft.permission_choices().into_iter().nth(index)
                {
                    draft.permission = mode;
                }
            }
            Action::Placeholder(index) => {
                if let Some(draft) = &mut self.draft
                    && let Some((name, _)) = crate::candidates::steward::PLACEHOLDERS.get(index)
                {
                    let text = draft.prompt.text();
                    // A saved prompt opens with the cursor before its first
                    // word, where nobody has put it.
                    if !draft.cursor_placed {
                        draft
                            .prompt
                            .perform(text_editor::Action::Move(text_editor::Motion::DocumentEnd));
                        if text
                            .trim_end_matches('\n')
                            .ends_with(|last: char| !last.is_whitespace())
                        {
                            draft
                                .prompt
                                .perform(text_editor::Action::Edit(text_editor::Edit::Insert(' ')));
                        }
                    }
                    // What is selected stays, and the placeholder follows it.
                    if draft.prompt.selection().is_some() {
                        draft
                            .prompt
                            .perform(text_editor::Action::Move(text_editor::Motion::Right));
                    }
                    // Pressed at the end of a word or a sentence, it is a word
                    // of its own; after "#" or a slash it belongs to that.
                    if draft.cursor_placed && ends_a_word(&draft.prompt) {
                        draft
                            .prompt
                            .perform(text_editor::Action::Edit(text_editor::Edit::Insert(' ')));
                    }
                    draft.cursor_placed = true;
                    draft
                        .prompt
                        .perform(text_editor::Action::Edit(text_editor::Edit::Paste(
                            Arc::new((*name).to_owned()),
                        )));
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
            Action::Keep(index) => {
                if let Some(draft) = &mut self.draft {
                    match index.checked_sub(1) {
                        None => draft.reuse = false,
                        Some(index) => {
                            if let Some(time) = draft.reuse_times().get(index).copied() {
                                draft.reuse = true;
                                draft.reuse_minutes = time;
                            }
                        }
                    }
                }
            }
            Action::Precheck(value) => {
                if let Some(draft) = &mut self.draft {
                    draft.precheck = value;
                }
            }
            Action::ToggleInstructions => {
                let selected = self.selected.as_ref().map(|automation| automation.id);
                self.instructions_open = if self.instructions_open == selected {
                    None
                } else {
                    selected
                };
            }
            Action::ToggleRunPrompt => {
                let run = self.run.as_ref().map(|run| run.firing.id);
                self.run_prompt_open = if self.run_prompt_open == run {
                    None
                } else {
                    run
                };
            }
            Action::PromptCursor(cursor) => {
                if let Some(draft) = &mut self.draft {
                    draft.cursor_placed = true;
                    draft.prompt.move_to(cursor);
                }
            }
            Action::ShellCursor(cursor) => {
                if let Some(draft) = &mut self.draft {
                    draft.shell.move_to(cursor);
                }
            }
            Action::Command(command) => {
                if let Some(draft) = &mut self.draft
                    && draft.command != command
                {
                    draft.command = command;
                    draft.command_name = command
                        .and_then(|id| self.commands.iter().find(|listed| listed.id == id))
                        .map(|listed| listed.name.clone())
                        .unwrap_or_default();
                    // What one command asks for says nothing to another.
                    let saved = command.and_then(|id| draft.saved_command(id)).cloned();
                    (draft.command_input, draft.command_question) = saved
                        .map(|saved| (saved.input.unwrap_or_default(), saved.question))
                        .unwrap_or_default();
                }
            }
            Action::CommandInput(input) => {
                if let Some(draft) = &mut self.draft {
                    draft.command_input = input;
                    draft.command_question = draft
                        .command
                        .and_then(|id| self.commands.iter().find(|listed| listed.id == id))
                        .and_then(|listed| listed.input_label.clone());
                }
            }
            Action::Prompt(action) => {
                if let Some(draft) = &mut self.draft {
                    // Scrolling a prompt places no cursor in it.
                    draft.cursor_placed |= !matches!(action, text_editor::Action::Scroll { .. });
                    draft.prompt.perform(action);
                }
            }
            Action::Shell(action) => {
                if let Some(draft) = &mut self.draft {
                    draft.shell.perform(action);
                }
            }
            Action::Enable(shown) | Action::RunNow(shown) => {
                return self.start(shown, matches!(action, Action::Enable(_)));
            }
            Action::Remove => {
                if let Some(automation) = &self.selected {
                    // It is about what the person has gone on from.
                    self.notice = None;
                    self.sequence = self.sequence.wrapping_add(1);
                    self.confirmation = Some(Confirmation {
                        generation: self.sequence,
                        automation: automation.clone(),
                    });
                }
            }
            Action::Pause(id) => {
                if let Some(automation) = self.selected.as_ref().filter(|it| it.id == id) {
                    // It is about what the person has gone on from.
                    self.notice = None;
                    return self.request(
                        Pending::Turn { on: false },
                        Request::SetEnabled {
                            id: automation.id,
                            revision: automation.revision,
                            enabled: false,
                            confirmed: false,
                            shown_command: None,
                        },
                    );
                }
            }
            Action::AddTrigger { revision } => {
                let selected = self.selected.as_ref()?;
                if selected.revision != revision {
                    self.notice = None;
                    self.set_error(CHANGED_MEANWHILE.into(), true);
                    return None;
                }
                let form = self
                    .trigger_form
                    .as_mut()
                    .filter(|form| form.bot == selected.id)?;
                let mut definition = selected.definition.clone();
                let added = form
                    .when()
                    .and_then(|when| definition.add_trigger(when))
                    .and_then(|_| definition.validate());
                if let Err(error) = added {
                    form.error = Some(error);
                    return None;
                }
                self.notice = None;
                return self.edit_triggers(definition, true);
            }
            Action::RemoveTrigger {
                id,
                revision,
                trigger,
            } => {
                let selected = self.selected.as_ref().filter(|it| it.id == id)?;
                self.notice = None;
                if selected.revision != revision {
                    self.set_error(CHANGED_MEANWHILE.into(), true);
                    return None;
                }
                let mut definition = selected.definition.clone();
                if let Err(error) = definition.remove_trigger(trigger) {
                    self.set_error(error, true);
                    return None;
                }
                return self.edit_triggers(definition, false);
            }
            Action::UseFolder(press) => {
                if self.draft.is_some()
                    || self.confirmation.is_some()
                    || self.folder_press() != Some(press)
                {
                    return None;
                }
                self.clear_error();
                self.notice = None;
                return self.check_folder(press);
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
                    if !self.is_all_history() || self.selected.is_some() || self.run.is_some() {
                        self.notice = None;
                    }
                    self.draft = None;
                    self.time_limit_form = None;
                    self.time_limit_bot = None;
                    self.set_section(Section::RunHistory);
                    self.history.clear();
                    self.history_next = None;
                    self.history_status = HistoryStatus::Unrequested;
                    self.selected = None;
                    self.forget_lifecycle();
                    self.run = None;
                }
                if self.is_all_history() || self.selected.is_some() {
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
                self.time_limit_form = None;
                self.time_limit_bot = None;
                return self.request(
                    Pending::ViewRun(AskedRun::Listed(id)),
                    Request::ShowFiring { id },
                );
            }
            Action::CloseRun => {
                if self.run.is_some() {
                    self.notice = None;
                }
                self.time_limit_bot = None;
                if self
                    .time_limit_form
                    .as_ref()
                    .is_some_and(|form| form.target == TimeLimitTarget::Precheck)
                {
                    self.time_limit_form = None;
                }
                self.run = None;
            }
            Action::CancelRun { automation, firing } => {
                if let Some(run) = self.cancellable_run(automation, firing) {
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

    /// The automation being read to be shown, chosen in the list or opened
    /// from elsewhere.
    fn opening(&self) -> Option<Uuid> {
        match self.pending {
            Some((_, Pending::Show { id })) => Some(id),
            _ => None,
        }
    }

    /// Whether what is being read only fills the page of the automation just
    /// chosen, first itself and then its runs. Another can be chosen
    /// meanwhile, which leaves that page.
    fn fills_page(&self) -> bool {
        match self.pending {
            Some((_, Pending::Show { .. })) => true,
            Some((_, Pending::History { append: false })) => self.selected.is_some(),
            _ => false,
        }
    }

    /// The automation whose row the list marks: the one shown, or being read
    /// to be shown.
    fn current_row(&self) -> Option<Uuid> {
        self.selected
            .as_ref()
            .map(|selected| selected.id)
            .or_else(|| self.opening())
    }

    /// The level above the open run: the automation it was opened from, or the
    /// runs of them all. A level still loaded behind the run is returned to as
    /// it was rather than read again.
    ///
    /// Inside Run history its automation goes unlinked: the run may outlive it,
    /// and leaving would discard the loaded page. Opened from an alert, only a
    /// listed automation is led to.
    fn run_trail<'a>(&self, run: &'a RunDetail) -> (Cow<'a, str>, Action) {
        let automation = run.firing.automation;
        let name = || crate::hidden_text::shown_line(&run.definition.name);
        if self.is_all_history() {
            ("Run history".into(), Action::CloseRun)
        } else if self
            .selected
            .as_ref()
            .is_some_and(|selected| selected.id == automation)
        {
            (name(), Action::CloseRun)
        } else if self.rows.iter().any(|row| row.id == automation) {
            (name(), Action::Select(automation))
        } else {
            ("Run history".into(), Action::AllHistory)
        }
    }

    /// The form's header: the bot's name, and leaving or saving. It stays put
    /// over the form, so that saving is in reach however long that is.
    fn draft_header<'a>(&'a self, draft: &'a Draft, busy: bool) -> Element<'a, Action> {
        let mut controls = Vec::with_capacity(4);
        controls.extend(self.header_progress(busy).map(progress_indicator));
        controls.push(button("Cancel", Action::CancelEdit, !busy));
        if draft.offers_enable() {
            let unread = draft
                .shown_command(&self.commands)
                .is_err()
                .then_some("What its command says has to show first");
            controls.push(button("Save", Action::Save, !busy));
            controls.push(explained(
                crate::ui_controls::button::primary("Save and turn on")
                    .on_press_maybe((!busy && unread.is_none()).then_some(Action::SaveAndEnable)),
                unread,
            ));
        } else {
            // It is read in a moment, and staying on goes by it.
            let reading = draft.enabled && draft.reads_command();
            controls.push(
                crate::ui_controls::button::primary("Save")
                    .on_press_maybe((!busy && !reading).then_some(Action::Save))
                    .into(),
            );
        }
        page::title_row(draft.title(), controls)
    }

    /// What the header says it waits for: the request that keeps the pane
    /// `busy`, or the read an open automation's controls are held for.
    fn header_progress(&self, busy: bool) -> Option<&'static str> {
        match self.pending {
            Some((_, pending)) if busy => Some(progress_label(pending)),
            _ if self.run.is_none()
                && self.draft.is_none()
                && self.confirmation.is_none()
                && self.selected_unconfirmed() =>
            {
                Some(progress_label(Pending::RefreshAutomation))
            }
            _ => None,
        }
    }

    fn view_layout(&self, size: cosmic::iced::Size) -> Element<'_, Action> {
        // One reading of the clock and zones per frame, shared by every row.
        #[cfg(test)]
        let calendar = &self.calendar.clone().unwrap_or_else(Calendar::now);
        #[cfg(not(test))]
        let calendar = &Calendar::now();
        let width = size.width;
        let busy = self
            .pending
            .is_some_and(|(_, pending)| !pending.background_read());
        if let Some(import) = &self.import {
            return import.view().map(Action::Import);
        }
        if let Some(confirmation) = &self.confirmation {
            let name = crate::hidden_text::shown_line(&confirmation.automation.definition.name);
            let progress = self.header_progress(busy).map(progress_indicator);
            return self.page(
                page::title_row(name, progress.into_iter().collect()),
                Ok(vec![removal_question(confirmation, busy)]),
                "automations.page",
                size,
            );
        }
        if let Some(draft) = &self.draft {
            let content = [
                self.edit_limit()
                    .map(|limit| crate::design::caption(limit).into()),
                draft.pauses_unread(&self.models, &self.commands).then(|| {
                    crate::design::caption(
                        "Saving turns it off, because what its command says couldn’t be shown.",
                    )
                    .into()
                }),
                Some(draft.view(
                    &self.models,
                    &self.commands,
                    &self.accounts,
                    &self.turned_off,
                    self.steward_queue,
                    calendar,
                )),
            ];
            return self.page(
                self.draft_header(draft, busy),
                Ok(content.into_iter().flatten().collect()),
                "automations.form",
                size,
            );
        }
        let progress = || {
            let progress = self.header_progress(busy).map(progress_indicator);
            progress.into_iter().collect::<Vec<_>>()
        };
        let (heading, content) = if let Some(run) = &self.run {
            let (parent, back) = self.run_trail(run);
            let trail = breadcrumb([(parent, Some(back))], "Run", Some(0), busy);
            (
                crate::ui_controls::labeled_controls(trail, progress()).into(),
                Ok(self.run_page(run, calendar, busy)),
            )
        } else if let Some(selected) = &self.selected {
            (
                self.bot_heading(selected, busy),
                Ok(self.bot_page(selected, calendar, busy)),
            )
        } else if let Some(opening) = self.opening() {
            // One chosen in the sidebar is named at once; what it is and can do
            // now waits for the daemon to say.
            let row = self.rows.iter().find(|row| row.id == opening);
            let name = row.map_or("".into(), |row| crate::hidden_text::shown_line(&row.name));
            let heading = if name.is_empty() {
                page::heading("", progress())
            } else {
                page::title_row(name, progress())
            };
            (heading, Ok(Vec::new()))
        } else {
            (
                page::heading("Run history", progress()),
                self.history_page(calendar, busy),
            )
        };
        // A failed read that left nothing to show is stated in place, beside
        // its retry, rather than above it as well.
        let history_failure = match &self.history_status {
            HistoryStatus::Failed(error) if self.run.is_none() && self.history.is_empty() => {
                Some(error)
            }
            _ => None,
        };
        let said = [
            match (&self.error, self.unopened) {
                (Some(error), Some(run)) => Some(
                    widget::column::with_capacity(2)
                        .spacing(space::S)
                        .push(crate::design::failure(error))
                        .push(
                            crate::ui_controls::button::secondary(CommonAction::TryAgain.label())
                                .id(retry_run_button_id())
                                .on_press_maybe((!busy).then_some(run.action())),
                        )
                        .into(),
                ),
                (Some(error), None) if history_failure != Some(error) => {
                    Some(crate::design::failure(error))
                }
                _ => None,
            },
            self.notice
                .as_ref()
                .map(|notice| crate::design::body(notice).into()),
        ]
        .into_iter()
        .flatten()
        .collect::<Vec<_>>();
        let content = match content {
            Ok(content) => Ok(said.into_iter().chain(content).collect()),
            Err(placeholder) if said.is_empty() => Err(placeholder),
            Err(placeholder) => Err(widget::column::with_children(vec![
                page::column(
                    widget::column::with_children(said).spacing(space::S),
                    width,
                    space::L,
                    0.0,
                )
                .into(),
                placeholder,
            ])
            .height(Length::Fill)
            .into()),
        };
        self.page(heading, content, "automations.page", size)
    }

    /// A page of the pane: its `heading`, which stays put, over its `content`,
    /// which scrolls away under it as a page of Settings does, or what stands
    /// in for that and fills the pane.
    fn page<'a>(
        &'a self,
        heading: Element<'a, Action>,
        content: Result<Vec<Element<'a, Action>>, Element<'a, Action>>,
        id: &'static str,
        size: cosmic::iced::Size,
    ) -> Element<'a, Action> {
        let width = size.width;
        let vertical =
            || cosmic::iced::widget::scrollable::Direction::Vertical(crate::design::scrollbar());
        let content: Element<'_, Action> = match content {
            // A control Tab reaches below the fold scrolls into view.
            Ok(content) => crate::interaction::overflow_fade_y(
                crate::interaction::reveal_focus(
                    widget::scrollable(page::column(
                        widget::column::with_children(content)
                            .spacing(crate::design::rhythm::SECTION_TO_SECTION)
                            .width(Length::Fill),
                        width,
                        space::L,
                        space::XL,
                    ))
                    .id(widget::Id::new(id))
                    .direction(vertical())
                    .height(Length::Fill)
                    .width(Length::Fill),
                ),
                crate::design::base,
            ),
            Err(placeholder) => placeholder,
        };
        // Its place is kept while there is none: a field typed into beneath it
        // stays the same field as the reason comes and goes.
        let refusal = widget::container(
            self.draft
                .as_ref()
                .filter(|_| self.confirmation.is_none())
                .and_then(|draft| draft.refusal(self.error.as_deref()))
                .map_or_else(
                    || widget::Space::new().into(),
                    |refusal| {
                        crate::interaction::overflow_fade_y(
                            widget::scrollable(page::column(refusal, width, space::S, 0.0))
                                .direction(vertical())
                                .width(Length::Fill),
                            crate::design::base,
                        )
                    },
                ),
        )
        .max_height(size.height * REFUSAL_SHARE)
        .width(Length::Fill);
        let top = crate::ui_controls::page_top(width);
        widget::column::with_children(vec![
            page::column(heading, width, top, 0.0).into(),
            refusal.into(),
            content,
        ])
        .width(Length::Fill)
        .height(Length::Fill)
        .into()
    }
}

/// Asks whether to remove the automation `confirmation` is about.
fn removal_question(confirmation: &Confirmation, busy: bool) -> Element<'_, Action> {
    let definition = &confirmation.automation.definition;
    let when = &definition.when;
    let stops = if definition.all_triggers().nth(1).is_some() {
        "None of its triggers start it any more."
    } else if when.answers_prompts() {
        "It stops answering permission prompts."
    } else if matches!(when, When::PullRequestMerged { .. }) {
        "It stops running when pull requests merge."
    } else if when.stewards() {
        "It stops working through the steward queue, whose items stay."
    } else if when.schedule().is_some() {
        "It stops running on its schedule."
    } else {
        "Nothing starts it any more."
    };
    let folder = if definition.is_project_agnostic() {
        " The files in its folder stay there."
    } else {
        ""
    };
    crate::question::inline_question(
        Question::RemoveAutomation,
        widget::column::with_children(vec![
            crate::design::title("Remove this bot?").into(),
            crate::design::body(format!(
                "{stops}{folder} Its finished runs stay in history for {} days.",
                crate::automations::REMOVED_HISTORY_RETENTION_DAYS
            ))
            .into(),
            widget::row::with_children(vec![
                crate::ui_controls::button::secondary("Cancel")
                    .id(confirmation_cancel_id())
                    .on_press_maybe((!busy).then_some(Action::CancelConfirmation))
                    .into(),
                crate::ui_controls::button::destructive("Remove bot")
                    .id(confirmation_confirm_id())
                    .on_press_maybe((!busy).then_some(Action::Confirm(confirmation.generation)))
                    .into(),
            ])
            .spacing(space::S)
            .wrap()
            .into(),
        ])
        .spacing(space::M)
        .width(Length::Fill),
    )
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
        use crate::settings_widgets::{card, field, list_card, titled};
        let mut section = widget::column::with_capacity(3)
            .spacing(space::S)
            .width(Length::Fill);
        let Some(list) = &decisions.list else {
            section = match &decisions.error {
                Some(error) => section.push(card(vec![
                    field(
                        "Couldn't load decisions",
                        crate::design::failure_cause(error),
                        button(
                            CommonAction::TryAgain.label(),
                            Action::RetryDecisions,
                            !busy,
                        ),
                    )
                    .shown(),
                ])),
                None => section.push(crate::design::caption("Loading decisions…")),
            };
            return titled("Decisions", section);
        };
        if let Some(error) = &decisions.error {
            section = section.push(
                widget::row::with_children(vec![
                    widget::container(crate::design::failure_caption(error))
                        .width(Length::Fill)
                        .into(),
                    button(
                        CommonAction::TryAgain.label(),
                        Action::RetryDecisions,
                        !busy,
                    ),
                ])
                .spacing(space::S)
                .align_y(Alignment::Center),
            );
        }
        if list.is_empty() {
            return titled(
                "Decisions",
                section.push(card(vec![
                    crate::design::heading("No decisions yet")
                        .width(Length::Fill)
                        .into(),
                ])),
            );
        }
        let shown = if decisions.all {
            list.len()
        } else {
            list.len().min(RECENT_DECISIONS)
        };
        section = section.push(list_card(
            widget::column::with_children(list[..shown].iter().map(|decision| {
                decision_row(
                    decision,
                    self.session_titles.get(&decision.session).cloned(),
                    calendar,
                )
            }))
            .width(Length::Fill),
        ));
        if decisions.all || list.len() > RECENT_DECISIONS {
            section = section.push(
                crate::ui_controls::button::disclosure(
                    "Show all decisions",
                    "Show only the latest",
                    decisions.all,
                )
                .outdent()
                .on_press_maybe((!busy).then_some(Action::AllDecisions(!decisions.all))),
            );
        }
        titled("Decisions", section)
    }
}

#[cfg(any(test, feature = "test-support"))]
impl State {
    /// Shows an automation, as selecting one in the list does once it has
    /// loaded.
    pub fn show_automation_for_test(&mut self) {
        self.pending = None;
        self.selected = Some(test_support::automation());
    }

    /// What a draft opened now could run in.
    pub fn targets_for_test(&self) -> &[TargetChoice] {
        &self.targets
    }

    /// The project an open draft is to run in, by its repository.
    pub fn draft_project_for_test(&self) -> Option<&std::path::Path> {
        let draft = self.draft.as_ref()?;
        match draft.place()? {
            Place::Project(index) => Some(&draft.targets[index].target.repository),
            Place::OwnFolder | Place::KeptCheckout => None,
        }
    }

    /// What an open draft can choose its model from.
    pub fn models_for_test(&self) -> &Models {
        &self.models
    }

    /// The sequence of the request the daemon has yet to answer.
    pub fn in_flight_for_test(&self) -> Option<u64> {
        self.pending.map(|(sequence, _)| sequence)
    }

    /// Whether that request changes or runs an automation.
    pub fn starting_for_test(&self) -> bool {
        matches!(
            self.pending,
            Some((_, Pending::Mutate | Pending::Turn { .. }))
        )
    }

    /// Whether the request in flight reads one automation, as selecting it
    /// does, rather than the list.
    pub fn showing_for_test(&self) -> bool {
        matches!(self.pending, Some((_, Pending::Show { .. })))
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

    /// The reply that shows the automation being opened, under `id`.
    pub fn shown(state: &State, id: Uuid) -> Action {
        shown_as(state, Automation { id, ..automation() })
    }

    /// The reply that shows the automation being opened as `automation`.
    pub fn shown_as(state: &State, automation: Automation) -> Action {
        let Some((sequence, Pending::Show { id: asked })) = state.pending else {
            panic!("an automation is being opened");
        };
        assert_eq!(asked, automation.id);
        Action::Received {
            sequence,
            result: std::sync::Arc::new(Ok(Response::Automation(Box::new(automation)))),
        }
    }

    /// The run being read for a notification that named it, and the sequence
    /// its reply bears.
    pub fn noticed_run(state: &State) -> Option<(u64, crate::model::RunId)> {
        match state.pending? {
            (sequence, Pending::ViewRun(AskedRun::Noticed(run))) => Some((sequence, run)),
            _ => None,
        }
    }

    /// The reply that nothing is there to the read of the bots or their runs
    /// in flight, if there is one.
    pub fn nothing(state: &State) -> Option<(u64, Response)> {
        let (sequence, pending) = state.pending?;
        let response = match pending {
            Pending::List { .. } | Pending::RefreshList | Pending::RefreshLoadedList(_) => {
                Response::Listed(Vec::new())
            }
            Pending::History { .. } | Pending::RefreshHistory { .. } => {
                Response::History(crate::automations::HistoryPage {
                    firings: Vec::new(),
                    next: None,
                })
            }
            _ => panic!("the bots or their runs are being read"),
        };
        Some((sequence, response))
    }

    /// A finished run of `automation`.
    pub fn firing(automation: &Automation) -> Firing {
        Firing {
            id: Uuid::new_v4(),
            automation: automation.id,
            name: automation.definition.name.clone(),
            revision: automation.execution_revision,
            trigger: crate::automations::Trigger::Manual {
                request: Uuid::new_v4(),
            },
            state: crate::automations::FiringState::Succeeded,
            release_pending: false,
            cancel_requested: false,
            created_ms: 1,
            started_ms: Some(1),
            finished_ms: Some(2),
            agent: None,
            run: None,
            skip: None,
            diagnostic: None,
            skipped_occurrences: None,
            account: None,
            said: None,
            stopped_by: None,
            command: None,
            agreed_command: None,
            trigger_source: None,
            trigger_id: None,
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
                bot: Default::default(),
                visibility: Some(crate::automations::Visibility::Headfull),
                session_mode: SessionMode::Fresh,
                reuse_minutes: None,
                account_chosen: false,
                command: None,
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
            also_active: Vec::new(),
            paused_because: None,
            trigger_notes: Vec::new(),
            reuse_agent: None,
            channel: None,
            blocked: None,
            requested_by: None,
        }
    }
}

fn time_limit_of(definition: &Definition, target: TimeLimitTarget) -> Option<u32> {
    match target {
        TimeLimitTarget::Precheck => definition
            .precheck
            .as_ref()
            .map(|precheck| precheck.timeout_seconds),
        TimeLimitTarget::Trigger(index) => match definition.all_triggers().nth(index)? {
            When::ShellCommand {
                timeout_seconds, ..
            } => Some(*timeout_seconds),
            _ => None,
        },
    }
}

#[cfg(test)]
mod tests;
