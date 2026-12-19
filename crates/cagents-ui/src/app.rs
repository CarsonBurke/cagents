mod account_ui;
mod agent_ui;
mod agents_pane;
mod automation_approval;
mod automation_pane;
mod automation_ui;
mod branch_ui;
#[cfg(target_os = "linux")]
mod browser_clipboard;
#[cfg(target_os = "linux")]
mod browser_import_ui;
#[cfg(target_os = "linux")]
mod browser_menu;
mod candidates_pane;
mod card_index;
#[cfg(test)]
mod channel_open_workload;
mod channel_ui;
mod chat_close;
mod chat_ui;
#[cfg(target_os = "linux")]
mod chrome_popup;
#[cfg(target_os = "linux")]
mod chrome_tip;
mod chrome_ui;
mod close_queue;
mod command_ui;
mod prompt_answering_ui;
#[cfg(test)]
use crate::model::TerminalExit;
#[cfg(test)]
use cagents_terminal_client::HostedTerminalHandle;
use cagents_terminal_client::TerminalSurface;
use cagents_ui_terminal::TerminalWidget;
use cagents_ui_transcript::command_text;
mod computer_wake;
mod context_sections;
mod daemon_health_ui;
mod daemon_recovery;
mod daemon_stop;
mod device_copy;
mod device_github;
mod device_health;
mod device_keys;
mod device_load_ui;
mod device_mirrors;
mod device_reconnect;
mod device_refusals;
mod device_ui;
mod device_update_ui;
pub(crate) mod dialog_ui;
mod dispatch;
#[cfg(test)]
mod dispatch_tests;
mod github_avatar;
mod ingress;
mod inspector_place;
mod inspector_toolbar;
mod phone_ui;
use crate::editor_assistance::{
    self, OpenDocument, RoutedEvent, RuntimeEventOutcome, RuntimeEventPolicy,
};
use crate::file_manager;
#[cfg(test)]
use crate::file_manager::open_system_url_with_opener;
mod browser_agents;
#[cfg(target_os = "linux")]
mod browser_backend;
#[cfg(target_os = "linux")]
mod browser_document;
#[cfg(target_os = "linux")]
mod browser_downloads;
mod browser_host;
mod card_chrome;
mod card_helpers;
mod card_runtime;
mod card_views;
mod chat_activity;
mod file_ui;
#[cfg(any(debug_assertions, feature = "development"))]
mod fixture_seed;
mod git_ui;
mod held_key;
mod history_ui;
mod key_filter;
mod keyboard_focus;
#[cfg(feature = "latency-harness")]
mod latency_ui;
mod lifecycle_reconcile;
mod lsp_ui;
mod message;
mod notices;
mod projection_state;
mod pull_request_cards;
mod repository_load;
mod routing;
mod settings_persistence;
mod source_control_binding;
mod streams;
mod terminal_launch;
mod window_lifecycle;
mod window_state;
mod workspace_persistence;
mod worktree_pr_refresh;
use card_helpers::*;
use card_runtime::*;
use lsp_ui::{LspInspectorState, PendingLspJump, lsp_event_stream};
pub use message::{Message, SourceControlRead};
use notices::*;
use projection_state::*;
use repository_load::*;
use routing::*;
use streams::*;
use terminal_launch::*;
pub(super) use terminal_launch::{Relaunch, fresh_terminal_session, terminal_relaunch_plan};
pub use terminal_launch::{RestoredAgentAttachment, StartedTerminal, TerminalStartIntent};
pub(crate) use window_state::Bootstrap;
use window_state::*;
pub use window_state::{PullRequestDialog, SettingsSaved, Startup};
pub(crate) use worktree_pr_refresh::worktree_pr_pushed;
use worktree_pr_refresh::*;
pub use worktree_pr_refresh::{ArchivedPrRefresh, ArchivedWorktreePr, LoadedRepository};
#[cfg(target_os = "macos")]
mod macos_window;
mod notification_ui;
mod operation_recovery_ui;
mod overlay_stack;
mod palette_ui;
mod pane_follow;
mod pane_inspector;
mod pane_retention;
mod pane_startup;
mod pr_checkout_ui;
mod project_ui;
#[cfg(any(test, feature = "development"))]
mod projection_oracle;
mod pull_request_ui;
#[cfg(test)]
mod question_tests;
#[cfg(test)]
mod reconcile_oracle;
mod reconciliation_timing;
mod refresh_ui;
mod repository_loaded;
mod repository_ui;
mod request_failure;
mod resume_ui;
mod review_request_ui;
#[cfg(test)]
mod safety_tests;
mod saved_terminal;
mod session_recovery;
mod settings_ui;
mod shared_project_recovery;
pub use cagents_ui_settings::{SettingsCategory, SettingsField};
use cagents_ui_settings::{
    SettingsDecision, SettingsDraft, SettingsFeedback, refusal, settings_update,
};
mod candidates_selection_ui;
mod shared_views;
mod sidebar_selection_ui;
mod sidebar_ui;
mod source_control_ui;
mod startup_gate;
mod startup_restore;
mod terminal_adoption;
mod terminal_close;
mod terminal_end_ui;
mod terminal_failure;
mod terminal_ids;
#[cfg(test)]
mod terminal_output_tests;
mod terminal_rejoin;
mod terminal_release;
mod terminal_save;
mod terminal_transfer;
mod terminal_ui;
mod update_resume;
mod update_ui;
mod work_ui;
mod workspace_model_sync;
mod worktrees_pane;
#[cfg(test)]
use workspace_model_sync::{TestModelRequests, test_model_channel};
mod slots;
mod workspace_switcher;
mod worktree_dialog;
mod worktree_operations;
mod worktree_ui;
pub use daemon_stop::run_daemon_stop_confirmation;
pub use device_reconnect::{Request as DeviceReconnectRequest, run_device_reconnect};

/// Fills the `slot` window's empty session store from a fixture plan and
/// returns what it wrote as one JSON line. Refused by production builds and
/// while that window is open. See docs/fixture-workspace.md.
pub fn seed_fixture_window(
    plan: &Path,
    slot: &str,
    workspace_model_identity: Option<uuid::Uuid>,
) -> Result<String, String> {
    #[cfg(any(debug_assertions, feature = "development"))]
    {
        let seeded = fixture_seed::seed(plan, slot, workspace_model_identity)?;
        serde_json::to_string(&seeded).map_err(|error| error.to_string())
    }
    #[cfg(not(any(debug_assertions, feature = "development")))]
    {
        let _ = (plan, slot, workspace_model_identity);
        Err(crate::fixture_workspace::refusal())
    }
}
use worktree_dialog::{
    WorktreeDialog, WorktreeDraft, WorktreeField, WorktreeInputError, worktree_dialog_focus_id,
};

use std::{
    borrow::Cow,
    collections::{BTreeMap, BTreeSet, HashMap, HashSet, VecDeque},
    ops::ControlFlow,
    path::{Path, PathBuf},
    pin::Pin,
    process::Stdio,
    sync::{Arc, LazyLock, Mutex},
    thread::JoinHandle,
    time::{Duration, Instant},
};

#[cfg(target_os = "linux")]
use std::{
    any::Any,
    sync::atomic::{AtomicBool, Ordering},
};

use cosmic::{
    Application, Element,
    app::{ApplicationExt, Core, Task},
    dialog::file_chooser,
    iced::{
        self, Alignment, Length, Padding, Subscription, advanced::text::EllipsizeHeightLimit,
        event, keyboard, window,
    },
    widget,
};
use url::Url;

use crate::{
    account::{self, Account},
    design::{self, InspectorLayout, space},
    github::{
        CreatePullRequestRequest, GitHubAvailability, GitHubRepoKey, GitHubService,
        PullRequestCreationOutcome,
    },
    inspector::{self, InspectorAction},
    instance,
    lifecycle::{LifecycleAction, LifecycleBudget, LifecycleManager},
    location::SanitizedLocation,
    lsp::{LspCoordinates, LspDocumentId, LspEvent, LspManager, LspPosition, LspStatus},
    model::{
        CardId, CardKind, CardState, Existence, Exposure, HostSessionProof, LaunchRecipe,
        ProjectId, ProjectKind, ProjectState, RepositoryView, Residency, RuntimeError,
        TerminalContinuity, TerminalId, TerminalSession, WorkspaceDestination, WorkspaceState,
        WorktreeState,
    },
    pull_request_review,
    repository::{
        CancellationToken, ChangeArea, CommitRequest, CommitSummary, CreateWorktreeRequest,
        DiffBasis, HistoryRequest, HistoryRevision, MutationOutcome, PathSelection, PushRequest,
        RepoPath, RepositoryId, RepositoryInfo, RepositoryReply, RepositoryRequest,
        RepositoryService, RepositorySnapshot, SnapshotRead, StageRequest, StatusSnapshot,
        UnstageRequest, WorktreeRecord,
    },
    repository_widget::{self, HunkStaging, LspIntent, RepositoryAction, RepositoryRuntime},
    session::{
        QUARANTINE_GUIDANCE, QuarantinedWrite, ReplacedIdentity, SessionRuntime, SessionSaveHealth,
        SessionSaveHealthEvent, WriteSubject,
    },
    settings::{
        self, AppSettings, AppTheme, KeyboardShortcuts, LinkOpenDestination, LinkOpenGesture,
        PullRequestOpenTarget,
    },
    sidebar::{
        self, ActiveWorktreeKey, FileTree, FolderListing, MutationKind, PanelSection,
        SidebarAction, SidebarDataState, SidebarFocus, SidebarMode, SidebarModel, SidebarProject,
        SidebarPullRequest, SidebarState, SidebarWorktree, SourceControlModel,
    },
    splitter::{Edge as SplitterEdge, Splitter},
    terminal::{TerminalConfig, TerminalEvent},
    ui_controls::Icon,
    workspace::{
        CardWidth, ViewportUpdate, VisibilityClass, VisibilityTransition, Workspace, WorkspaceCard,
        WorkspaceConfig, normalize_card_name,
    },
    workspace_widget::{self, FrameClock, WorkspaceViewportEvent},
};

#[cfg(not(target_os = "linux"))]
use crate::capability::{BrowserRestoreAction, browser_restore_action};

#[cfg(target_os = "linux")]
use crate::{
    browser::{
        BrowserEvent, BrowserHandle, BrowserLifecycle, BrowserRestoreState, BrowserWidget,
        DelegateRequest, DelegateRequestId, PhysicalViewport, RawWaylandSubsurfaceFactory,
        WaylandSubsurfaceFactory,
    },
    model::{BrowserId, BrowserRestoreFidelity, BrowserSession},
};

#[cfg(test)]
use crate::ui_controls::APPLICATION_ICON_SIZE;
pub use crate::ui_controls::application_window_icon;

/// The name shown to a person, as opposed to `APP_ID`, which only matches the
/// window to its desktop entry.
const APPLICATION_NAME: &str = instance::APPLICATION_NAME;

/// Separates what the window is showing from the application name, following
/// the desktop convention of "<document> — <application>".
const WINDOW_TITLE_SEPARATOR: &str = " — ";

#[cfg(target_os = "linux")]
const INITIAL_HYDRATION_EPOCH: u64 = 1;

#[cfg(target_os = "linux")]
#[derive(Debug)]
struct ParentWindowLifetime {
    window_id: window::Id,
    active: AtomicBool,
}

#[cfg(target_os = "linux")]
impl ParentWindowLifetime {
    fn new(window_id: window::Id) -> Self {
        Self {
            window_id,
            active: AtomicBool::new(true),
        }
    }

    fn deactivate(&self) {
        self.active.store(false, Ordering::Release);
    }
}

#[cfg(target_os = "linux")]
#[derive(Debug, Clone)]
pub struct BrowserFactoryBinding {
    factory: Arc<RawWaylandSubsurfaceFactory>,
    parent_lifetime: Arc<ParentWindowLifetime>,
}

const TOOLBAR_FOCUS_ID: &str = "cagents-workspace-toolbar";
const NOTICE_ROW_HEIGHT: f32 = design::ROW_HEIGHT;
const BROWSER_TOOLBAR_HEIGHT: f32 = design::ROW_HEIGHT;
#[cfg(target_os = "linux")]
const BROWSER_PROGRESS_HEIGHT: f32 = 2.0;
const ICON_CONTROL_SIZE: f32 = design::PRIMARY_CONTROL_SIZE;
const DIALOG_TRANSITION_DURATION: Duration = Duration::from_millis(160);
/// How long an exit waits once its window is gone: a frame, which lets winit
/// finish its pass and flush the window's destruction before iced tears down.
const EXIT_FLUSH_GRACE: Duration = Duration::from_millis(16);
/// How long an exit waits for iced to report its window gone. iced reports it
/// within a frame; the bound only keeps a lost report from leaving an
/// invisible process holding the session lease, so no new window could open.
const EXIT_WINDOW_CLOSE_TIMEOUT: Duration = Duration::from_secs(2);

/// Evaluates a stage of an update's projection, timed in the UI thread trace.
macro_rules! projection_stage {
    ($stage:literal, $work:expr) => {{
        let _stage = crate::ui_trace::projection_stage($stage);
        $work
    }};
}
pub(in crate::app) use projection_stage;

pub(crate) use crate::ui_controls::display_path;

/// The process's starting directory, resolved once.
///
/// Nothing in this application calls `set_current_dir`, so this value cannot
/// change while the process runs. Views that re-run on every redraw read it,
/// so resolving it there would cost a blocking `getcwd` per frame.
static STARTING_DIRECTORY: LazyLock<PathBuf> = LazyLock::new(|| {
    crate::device::home()
        .cloned()
        .unwrap_or_else(|| std::env::current_dir().unwrap_or_else(|_| PathBuf::from("/")))
});

pub struct Cagents {
    startup_gate: startup_gate::State,
    device_ui: device_ui::State,
    device_update_ui: device_update_ui::State,
    device_github: device_github::State,
    phone_ui: phone_ui::State,
    workspace: Workspace,
    durable: Arc<WorkspaceState>,
    cards: HashMap<CardId, CardRuntime>,
    terminal_working_directories: HashMap<CardId, PathBuf>,
    terminal_find: HashMap<CardId, terminal_ui::Find>,
    terminal_review_card: Option<CardId>,
    terminal_review_revision: u64,
    terminal_review_identity: Option<crate::model::TerminalId>,
    terminal_review_input: cagents_ui_terminal::ReviewInputBarrier,
    terminal_context: Option<terminal_ui::Context>,
    terminal_paste: Option<(CardId, String)>,
    terminal_paste_input: Option<cagents_terminal_client::PendingInput>,
    terminal_transfers: HashMap<uuid::Uuid, terminal_transfer::Transfer>,
    card_chrome: HashMap<CardId, CardChrome>,
    card_indices: card_index::CardIndex,
    /// Where each folder Projects lists sits, for the inspectors' activity
    /// blocks to name a pane's place without scanning every project.
    place_index: inspector_place::PlaceIndex,
    palette: palette_ui::State,
    recently_closed: Vec<(CardState, Option<WorkspaceDestination>)>,
    /// Where each open pane is on screen and what its runtime holds. Both
    /// describe this window's run only, so they live here rather than in the
    /// durable workspace: changing them neither copies the workspace nor
    /// saves it. A card with no entry is offscreen and cold.
    presence: HashMap<CardId, PanePresence>,
    lifecycle: LifecycleManager,
    /// The shared language-server client. One manager serves every card; a
    /// session is per project root, not per card, so two cards in one worktree
    /// share the server rather than starting a second copy of it.
    lsp: LspManager,
    /// Which card owns each open LSP document, so an event that names only a
    /// document reaches the surface that asked for it.
    lsp_documents: HashMap<LspDocumentId, CardId>,
    /// Results the inspector renders. Owned here rather than by the widget
    /// because they arrive on the manager's channel, not from widget state.
    lsp_contexts: HashMap<CardId, LspInspectorState>,
    /// A jump whose target file is not the card's open buffer, held until that
    /// file is open. A location's column is only placeable against the text it
    /// indexes, and for a `Utf16` location the text is not even loaded yet, so
    /// the jump waits for the open rather than landing on the wrong column.
    lsp_pending_jumps: HashMap<CardId, PendingLspJump>,
    next_lsp_document: u64,
    // A sweep is a full lifecycle reconcile plus a view rebuild, and scrolling
    // requests one per visibility transition, so requests are debounced onto a
    // single in-flight timer. `lifecycle_sweep_deadline` is `Some` exactly when
    // a timer of the current generation is pending; timer futures cannot be
    // cancelled, so superseding one means bumping the generation and letting
    // the stale delivery be dropped.
    lifecycle_sweep_deadline: Option<Instant>,
    lifecycle_sweep_generation: u64,
    /// A save of navigation alone is scheduled; see [`NAVIGATION_SAVE_DELAY`].
    navigation_save: Option<DeferredSave>,
    replica_capture: ReplicaCapture,
    /// Which timer is the scheduled save's: one armed for a burst that a save
    /// already wrote must not cut the next burst short.
    navigation_save_generation: u64,
    /// Repositories whose background load finished and whose shared model
    /// reconciliation waits for [`Message::RepositoryReconciliationDue`], in
    /// load order. Any message other than another background load reconciles
    /// them first.
    pending_repository_reconciliation: Vec<PathBuf>,
    /// While a run of shared model updates is applied, what its edges have
    /// left owed so far. `None` outside a run, where every update
    /// reconciles as it is applied.
    observed_run: Option<workspace_model_sync::ObservedRun>,
    /// Where editors were when a save last dropped them from durable: a
    /// closed editor, or one still loading. A shared view reopening the same
    /// pane, or a retried attach, puts the editor back there.
    released_repository_navigation: HashMap<CardId, crate::model::RepositoryNavigation>,
    /// A focused chat pane whose message input was not drawn when the pane
    /// was focused, which takes the keyboard once it is; see
    /// [`Cagents::focus_pane_keyboard`].
    keyboard_owed: Option<CardId>,
    /// Whether a surface, such as an account popover or the image dialog,
    /// has just answered an Escape on its own, so the key reaching the
    /// window after is spent rather than answered a second time.
    escape_answered: bool,
    /// The key last pressed and the surface that acted on it, so the
    /// window's own handlers refuse the repeats of a press that reached
    /// another surface; see [`held_key`].
    held_key: held_key::HeldKey,
    /// The pane focus-follows-mouse gave focus to, and the pane the person
    /// last clicked or typed in before it; see [`Cagents::placement_anchor`].
    hover_focus: Option<HoverFocus>,
    /// See [`REPORTED_TITLE_SAVE_DELAY`].
    reported_title_save: ReportedTitleSave,
    /// Where the camera was heading when the last sweep found cards on screen
    /// that it was only passing, which that sweep left cold. The camera
    /// coming to rest or heading elsewhere is then a reason to sweep again.
    lifecycle_sweep_destination: Option<f32>,
    /// The main window's latest input, whichever widget or overlay took it;
    /// hover activation reads it. See [`crate::input_trace`].
    input_trace: crate::input_trace::InputTrace,
    terminal_wake_tx: async_channel::Sender<TerminalWakeup>,
    terminal_wake_rx: async_channel::Receiver<TerminalWakeup>,
    hosted_terminals_rx: async_channel::Receiver<terminal_adoption::InventoryObservation>,
    pending_terminal_lineage: HashMap<TerminalId, uuid::Uuid>,
    /// Terminal starts this window has dispatched and not yet accounted for.
    ///
    /// Adoption must not claim a terminal a start is about to claim, and a
    /// start can change the identity it ends up with, so the only safe answer
    /// is to know whether any start is outstanding. The counter is atomic for
    /// interior mutability - the start path holds `&self` - and never for
    /// concurrency: every mutation happens on the update thread.
    terminal_starts: std::sync::Mutex<HashMap<CardId, usize>>,
    terminal_failure: terminal_failure::State,
    terminal_save: terminal_save::State,
    /// Terminal IDs each device's daemon reserved for new panes.
    terminal_ids: terminal_ids::TerminalIdPools,
    workspace_resize: Option<(CardId, uuid::Uuid, CardKind, f32)>,
    held_workspace_resizes: HashMap<CardId, (uuid::Uuid, CardKind, f32)>,
    saved_terminals: saved_terminal::State,
    /// Observations held back while a start was outstanding.
    pending_adoptions: Vec<TerminalSession>,
    /// Restored agent terminals that are not on screen, attached one at a
    /// time after startup so their rows show what the agent is doing.
    restored_agent_attaches: VecDeque<CardId>,
    relaunched_terminals: HashSet<TerminalId>,
    terminal_crash_notices: HashMap<CardId, crate::model::HostSessionProof>,
    /// The shared sidebar model as this window last saw it.
    shared_views: shared_views::State,
    workspace_model: workspace_model_sync::WindowModel,
    /// The browser panes agent sessions opened, as this window knows them.
    browser_agents: browser_agents::State,
    shared_project_recovery: shared_project_recovery::State,
    /// The device of each project not on the primary device.
    project_devices: device_keys::ProjectDevices,
    workspace_model_rx: async_channel::Receiver<workspace_model_sync::ModelUpdate>,
    workspace_model_tx: workspace_model_sync::ModelPublisher,
    activation_rx: async_channel::Receiver<instance::UiActivation>,
    notification_ui: notification_ui::State,
    attention_focus_epoch: u64,
    daemon_health_ui: daemon_health_ui::State,
    /// Other devices' registries, in a window that shows several.
    device_mirrors: device_mirrors::State,
    session: Option<SessionRuntime>,
    save_health: Option<SaveHealthState>,
    session_recovery: session_recovery::State,
    settings: AppSettings,
    /// The settings last saved or adopted, shared with the save lane rather
    /// than copied into every save.
    settings_base: Arc<AppSettings>,
    settings_save_generation: u64,
    pending_chat_preferences: HashMap<settings::ChatPreference, u64>,
    settings_ack_generation: u64,
    settings_reset_generation: Option<u64>,
    settings_save_lane: Arc<std::sync::Mutex<Option<SettingsSaved>>>,
    window_view_save_lane: Arc<std::sync::Mutex<u64>>,
    window_view_save_pending: bool,
    update_prepared: bool,
    update_flush_pending: bool,
    update_generation: u64,
    update_committed: bool,
    window_close_save: Option<WindowCloseSave>,
    window_close_attempt: u64,
    verified_exit_snapshot: Option<(u64, Arc<WorkspaceState>)>,
    /// Set once the application has committed to exiting. No later close
    /// request may start the exit again.
    exit: Option<ApplicationExit>,
    /// A shell theme change has landed that the open document pages were not
    /// rendered for. It is recorded rather than acted on, because the notice
    /// arrives on a path whose returned task libcosmic discards, and it is
    /// cleared only where the render is actually dispatched.
    document_tone_stale: bool,
    // These owners are declared before `core`: application Drop empties and
    // joins them explicitly, and field drop order is the final backstop.
    #[cfg(target_os = "linux")]
    browser_teardowns: Vec<JoinHandle<()>>,
    #[cfg(target_os = "linux")]
    browser_import: browser_import_ui::State,
    /// The context menu open over a browser page, if any.
    #[cfg(target_os = "linux")]
    browser_menu: browser_menu::State,
    /// Pages' questions whether they may read the clipboard.
    #[cfg(target_os = "linux")]
    browser_clipboard: browser_clipboard::State,
    /// The chrome popup shown as a surface of its own, if one is.
    #[cfg(target_os = "linux")]
    chrome_popup: chrome_popup::State,
    /// The chrome's tooltip shown as a surface of its own, if one is.
    #[cfg(target_os = "linux")]
    chrome_tip: chrome_tip::State,
    terminal_teardowns: Vec<JoinHandle<()>>,
    #[cfg(target_os = "linux")]
    browser_factory: Option<Arc<RawWaylandSubsurfaceFactory>>,
    #[cfg(target_os = "linux")]
    browser_backend: browser_backend::State,
    #[cfg(target_os = "linux")]
    browser_parent_lifetime: Option<Arc<ParentWindowLifetime>>,
    /// Hands URLs to the system browser; tests record them instead.
    system_url_opener: file_manager::SystemUrlOpener,
    /// Device files being copied here to open in this computer's apps.
    device_file_opens: HashMap<uuid::Uuid, file_ui::DeviceFileOpen>,
    /// Device files open in this computer's app whose saves go back to the
    /// device.
    device_copies: HashMap<uuid::Uuid, device_copy::EditedCopy>,
    /// Images the app stores itself being copied for another app, by
    /// digest, with the progress notice of one read from the device.
    stored_image_opens: HashMap<String, Option<TransientNotice>>,
    /// Display (OS/compositor) scale factor, before the user's interface scale
    /// multiplier. Starts at `1.0` until `query_window_scale_factor` or a
    /// native `Rescaled` event reports the window's actual display density.
    window_scale_factor: f32,
    /// Whether the main window's display scale factor has been reported by the
    /// windowing backend. Platforms such as macOS and X11 do not emit
    /// `Rescaled` when a window opens on a HiDPI display, so startup and
    /// initial open query `iced::window::scale_factor` until observed (#7945).
    window_scale_factor_observed: bool,
    /// Starts at an estimate, because the pane density and the strip's viewport
    /// are both derived from it and the surface does not report a width until
    /// it has been mapped. The native Opened and Resized events replace it.
    window_width: f32,
    window_height: f32,
    /// Whether the main window is maximized or fullscreen, so the shell offers
    /// no resize border. Tracked here rather than read from `core`, which only
    /// learns it from Wayland window states.
    window_filled: bool,
    /// Whether a Wayland window state has arrived for the main window. Those
    /// events then report maximized and fullscreen, so only a backend without
    /// them, such as X11, needs `query_window_filled` on every resize.
    window_state_observed: bool,
    /// Whether the compositor reports the main window's right edge as tiled,
    /// so the shell offers no resize border there.
    right_edge_tiled: bool,
    /// Where macOS draws the traffic lights over the window's top-left
    /// corner, in points, once measured. Other systems draw no controls
    /// there.
    window_controls_points: Option<sidebar::WindowControls>,
    core: Core,
    settings_path: Option<PathBuf>,
    settings_write_blocked: bool,
    /// Bounded notice history, fed from `status` at the end of every `update`.
    notices: NoticeLog,
    sidebar_model: SidebarModel,
    project_ui: project_ui::State,
    worktree_protections: crate::worktree_cleanup::WindowProtections,
    channel_ui: channel_ui::State,
    sidebar_selection_ui: sidebar_selection_ui::State,
    candidates_selection_ui: candidates_selection_ui::State,
    chat_ui: chat_ui::State,
    resume_ui: resume_ui::State,
    update_ui: update_ui::State,
    update_resume: update_resume::State,
    /// Where a pane another client moved out of this window's channel went.
    pane_follow: Option<pane_follow::Notice>,
    branch_ui: branch_ui::State,
    history_ui: history_ui::State,
    refresh_ui: refresh_ui::State,
    source_control_mutations: HashMap<PathBuf, SourceControlMutation>,
    inspector_sources: source_control_ui::InspectorSources,
    inspector_action_card: Option<CardId>,
    operation_recovery: crate::operation_recovery::Shared,
    account_ui: account_ui::Accounts,
    /// The sign-ins running in open terminals, which the account views ask
    /// after every frame.
    sign_ins: account_ui::SignIns,
    automation_ui: crate::automation_ui::State,
    commands: command_ui::Commands,
    prompt_answering: crate::prompt_answering_ui::State,
    work_ui: crate::work_ui::State,
    worktrees_ui: crate::worktrees_ui::State,
    candidates_ui: crate::candidates_ui::State,
    agents_ui: crate::agents_ui::State,
    automation_approval: automation_approval::State,
    chrome_ui: chrome_ui::State,
    pull_request_inspector: pull_request_ui::State,
    /// What each conversation's pull requests were last listed as, which
    /// labels its chats until an inspector lists it again.
    pull_request_memory: pull_request_ui::PullRequestMemory,
    sidebar_state: SidebarState,
    active_workspace: Option<PathBuf>,
    read_only_history_workspace: Option<PathBuf>,
    worktree_focus: HashMap<PathBuf, CardId>,
    worktree_offsets: HashMap<PathBuf, f32>,
    channel_offsets: HashMap<crate::model::ChannelId, f32>,
    worktree_owners: crate::revision::Revisioned<HashMap<CardId, PathBuf>>,
    /// The worktrees the last protection sync asked to protect, which the
    /// projection check compares.
    #[cfg(any(test, feature = "development"))]
    projected_protections: std::collections::BTreeSet<PathBuf>,
    known_worktree_roots: worktree_ui::KnownWorktreeRoots,
    worktree_paths: worktree_ui::WorktreePathIndex,
    /// What the projects list of pull requests, by repository and number,
    /// which every chat labels its pull request links from.
    pull_request_board: chat_ui::PullRequestBoard,
    /// The newest the window has seen of each pull request, which every
    /// surface shows.
    pull_request_observations: Arc<crate::pull_request_observations::Observations>,
    workspace_view_generation: u64,
    workspace_scroll_id: widget::Id,
    github_availability: window_state::GitHubAvailabilityMap,
    /// Locally derived read identity; never grants GitHub mutation authority.
    review_repositories: HashMap<ProjectId, GitHubRepoKey>,
    review_watches: HashMap<ProjectId, review_request_ui::Watch>,
    /// The generation of the latest load of each project. Every generation is
    /// drawn from `repository_load_sequence`, so generations of different
    /// projects are ordered too: a load that reaches another project's
    /// repository can tell whether that project has been loaded since it began.
    repository_generations: HashMap<ProjectId, u64>,
    repository_pr_cancellations: HashMap<ProjectId, CancellationToken>,
    repository_load_sequence: u64,
    worktree_dialog: Option<WorktreeDialog>,
    /// Resetting settings destroys every customization with no undo, so it
    /// confirms first like every other destructive action in the shell.
    settings_reset_confirm: bool,
    /// Routine questions whose open dialog has "Don't ask again" ticked. The
    /// tick is kept in settings only once the action goes ahead.
    dont_ask_again: BTreeSet<settings::Confirmation>,
    settings_reset_keyboard_nav: Option<bool>,
    pull_request_dialog: Option<PullRequestDialog>,
    /// Opening or dismissing a newer draft supersedes in-flight draft recovery.
    pull_request_dialog_generation: u64,
    dirty_repository_close: Option<DirtyRepositoryClose>,
    chat_close_confirm: Option<chat_close::ChatCloseConfirm>,
    transient_work_close: Option<window::Id>,
    automation_close_generation: u64,
    terminal_close: Option<terminal_close::CloseIntent>,
    queued_card_closes: close_queue::State,
    /// The ended pane whose terminal the daemon is being asked to release.
    completed_release: Option<CardId>,
    /// Terminal panes hidden from the strip while the daemon is asked to
    /// close their terminals. Each comes back if its close doesn't complete.
    /// The strip's own record is lost when it is rebuilt; this one is not.
    hidden_closes: HashSet<CardId>,
    /// The daemon's answer for a hidden pane's close that has something to
    /// ask or report, held while another dialog is open so the two never
    /// open together.
    held_close_answer: Option<terminal_close::HeldCloseAnswer>,
    /// The strip's change in bringing hidden panes back, applied at the end
    /// of the update.
    kept_panes: Vec<crate::workspace::ViewportUpdate>,
    /// The window's workspace: its slots and whether it shows them.
    slots: slots::Slots,
    /// Whether the strip on screen is built from the workspace's slots.
    slots_installed: bool,
    /// What the next scope shown while the workspace is on puts in its
    /// focused slot.
    slots_arrival: Option<slots::Arrival>,
    /// Which slot the pane being opened in the workspace goes into.
    slots_placement: slots::Placement,
    /// Whether the scope just installed in the workspace had no open pane
    /// to put in a slot; see [`Self::report_empty_arrival`].
    slots_arrived_empty: bool,
    /// The panes focused in this window, most recent first, which the slot
    /// picker lists the most recent of first.
    recent_panes: Vec<CardId>,
    /// Whether the window's saved view, which holds the workspace, has been
    /// restored, so the strip may follow it.
    slots_ready: bool,
    terminal_close_attempts: HashSet<TerminalId>,
    terminal_close_generation: u64,
    closed_terminal_cards: HashSet<CardId>,
    /// Closing panes whose terminal the daemon proved gone, which reopening
    /// must not start again.
    proven_gone_cards: HashSet<CardId>,
    uncertain_terminal_proofs: HashMap<CardId, HostSessionProof>,
    /// Terminals waiting to rejoin what the daemon still hosts, and those
    /// rejoining now (see `terminal_rejoin`).
    rejoining_terminals: terminal_rejoin::Rejoins,
    /// Closed panes' terminals the window is releasing in the background
    /// (see `terminal_release`).
    terminal_releases: terminal_release::Releases,
    terminal_recovery_attempts: HashSet<TerminalId>,
    /// Restored ended terminals whose final screen the daemon was asked for.
    retained_outputs: HashMap<TerminalId, terminal_end_ui::RetainedOutput>,
    pending_terminal_handoffs: HashMap<TerminalId, TerminalSession>,
    /// The handoffs above that a user's return to terminal started, with their
    /// cards, until a flush has saved them. Others are ordinary terminal starts.
    unsaved_chat_returns: HashMap<TerminalId, CardId>,
    terminal_handoff_commit_inflight: bool,
    worktree_operations:
        HashMap<crate::model::OperationId, worktree_operations::ActiveWorktreeOperation>,
    preparing_pr_checkouts: HashMap<CardId, crate::model::OperationId>,
    /// A source-control navigation waiting for its repository card to finish
    /// listing files.
    ///
    /// The card opens a path by looking it up in the list it already holds, so
    /// a sidebar row pressed before that list has landed - or against a card
    /// whose list predates the change - would open nothing at all. The
    /// navigation is therefore always paired with a refresh of that card's
    /// list and performed when the list arrives. One slot: the last press is
    /// the one the user is waiting on.
    pending_panel_open: Option<PendingPanelOpen>,
    deferred_navigation: VecDeque<Message>,
    /// What the messages dispatched since the last projection owe it; see
    /// [`Cagents::dispatch`].
    owed_projection: Option<OwedProjection>,
    /// A message dispatched in this update, its own or one a handler
    /// dispatched within it, may have changed which projects and worktrees
    /// attention covers. An update run within another keeps the other's.
    attention_scope_changed: bool,
    /// How many updates are running their message's handler: a dispatch
    /// made while none is has no update to project what it owes.
    dispatching: u32,
    frame_clock: FrameClock,
    latency: crate::performance::InteractionLatency,
    latency_focus: Option<CardId>,
    #[cfg(feature = "latency-harness")]
    latency_fixture: Option<crate::latency_fixture::Fixture>,
    #[cfg(feature = "latency-harness")]
    latency_fixture_started: bool,
    pane_inspectors: pane_inspector::PaneInspectors,
    context_sections: context_sections::Sections,
    settings_category: SettingsCategory,
    settings_search: String,
    shortcut_conflict_layout: cagents_ui_settings::ConflictLayout,
    keyboard_layout: Option<iced::core::keyboard::Layout>,
    tab_history: crate::tab_history::TabHistory<CardId>,
    workspace_history: crate::tab_history::TabHistory<WorkspaceDestination>,
    workspace_cycle_modifiers: keyboard::Modifiers,
    keyboard_modifiers: keyboard::Modifiers,
    settings_draft: SettingsDraft,
    settings_feedback: Option<SettingsFeedback>,
    /// Whether the settings pane held focus after the last update, so the
    /// update that moves focus away can flush the drafts typed into it.
    settings_pane_focused: bool,
    /// A utility pane the user asked for while its only pane was mid-close;
    /// it opens afresh once that close commits.
    reopen_utility: Option<CardKind>,
    settings_pending: HashMap<SettingsField, (u64, String)>,
    settings_generation: u64,
    settings_invalid: HashMap<SettingsField, String>,
    settings_save_error: Option<String>,
    status: Option<TransientNotice>,
}

impl Cagents {
    fn set_terminal_review_owner(&mut self, owner: Option<CardId>) {
        self.terminal_review_card = owner;
        self.terminal_review_identity = owner.and_then(|card| match self.cards.get(&card) {
            Some(CardRuntime::Terminal(handle)) => Some(handle.terminal_id()),
            _ => None,
        });
        self.terminal_review_revision = self.terminal_review_revision.wrapping_add(1);
    }

    fn reconcile_terminal_review_owner(&mut self) {
        if let Some(owner) = self.terminal_review_card {
            let current_identity = match self.cards.get(&owner) {
                Some(CardRuntime::Terminal(handle)) => Some(handle.terminal_id()),
                _ => None,
            };
            if self.workspace.focused() != Some(owner)
                || current_identity.is_none()
                || current_identity != self.terminal_review_identity
            {
                self.set_terminal_review_owner(None);
            }
        }
    }

    /// Closes the terminal's context menu once another pane has taken the
    /// workspace's focus since it opened, by keyboard or otherwise: it
    /// belongs to what the reader was doing when they opened it. Every focus
    /// move reaches [`Self::apply_viewport`], which calls this.
    fn reconcile_terminal_context(&mut self) {
        if self
            .terminal_context
            .as_ref()
            .is_some_and(|context| context.focus != self.workspace.focused())
        {
            self.terminal_context = None;
        }
    }

    fn focus_workspace_card(&mut self, id: CardId) -> Task<Message> {
        // A pane hidden while it closes is gone as far as the reader knows;
        // asking for it does nothing, as asking for any closed pane does.
        if self.closes_out_of_sight(id) {
            return Task::none();
        }
        let opened = self.open_in_slot(id).unwrap_or_else(Task::none);
        let focus = self.focus_strip_card(id);
        Task::batch([opened, focus])
    }

    fn focus_strip_card(&mut self, id: CardId) -> Task<Message> {
        match self.workspace.focus(id) {
            Ok(update) => {
                let claim =
                    self.open_automation_pane_for_input(id, || automation_pane::Interaction::Read);
                // The toolbar holds the keyboard while an offscreen pane
                // travels into view. Its eventual handoff can only take the
                // keyboard from there, even if a model reply mounts the pane.
                let offscreen = claim.is_some()
                    && !self
                        .workspace
                        .visibility(id)
                        .is_some_and(VisibilityClass::is_mounted);
                self.shared_views.automation_interaction.offscreen_keyboard =
                    offscreen.then_some(id);
                let placeholder = if offscreen {
                    iced::widget::operation::focus(widget::Id::new(TOOLBAR_FOCUS_ID))
                        .map(cosmic::Action::App)
                } else {
                    Task::none()
                };
                Task::batch([
                    claim.unwrap_or_else(Task::none),
                    placeholder,
                    self.apply_viewport(update, true, DurableChange::None),
                ])
            }
            Err(error) => {
                self.status = Some(TransientNotice::error(error.to_string()));
                Task::none()
            }
        }
    }

    /// Focuses `id` as the reader's choice. Choosing the pane the pointer
    /// had already focused makes it chosen and reads it too.
    fn choose_workspace_card(&mut self, id: CardId) -> Task<Message> {
        let focus = self.focus_workspace_card(id);
        let read = self.note_chosen(id);
        Task::batch([focus, read])
    }

    /// Whether the wheel over `id` reads or chooses anything, so only those
    /// panes report it.
    fn reads_on_scroll(&self, id: CardId) -> bool {
        (self.sidebar_state.has_card_update(id) && self.shows_own_transcript(id))
            || self.hover_focused(id)
    }

    /// Scrolling a pane's content is reading it: its news is read, and the
    /// pane the pointer had only rested on becomes the one chosen. A pane
    /// scrolled without holding the focus is read where it stands, even in
    /// a window without keyboard focus, since the wheel goes to the window
    /// under the pointer. As for a press, scrolling a subagent's transcript
    /// leaves the parent's news unread.
    fn read_scrolled_pane(&mut self, id: CardId) -> Task<Message> {
        if self.workspace.focused() == Some(id) {
            self.hover_focus = None;
        }
        if self.sidebar_state.has_card_update(id) && self.shows_own_transcript(id) {
            self.mark_cards_read(vec![id])
        } else {
            Task::none()
        }
    }

    /// Records that the reader chose `id`, if it holds the focus, and reads
    /// it. Only a pane that took the focus was chosen.
    fn note_chosen(&mut self, id: CardId) -> Task<Message> {
        if self.workspace.focused() != Some(id) {
            return Task::none();
        }
        self.hover_focus = None;
        self.acknowledge_active_pane()
    }

    fn bootstrap(strict: bool) -> Result<Bootstrap, String> {
        // Publish the stopped-pane display index before shared views arrive.
        if let Err(error) = crate::upgrade::floor::load() {
            tracing::warn!(%error, "Stopped update panes could not be indexed at startup");
        }
        let mut settings_warnings = Vec::new();
        let (settings, settings_path, settings_write_blocked, status) =
            match settings::default_path() {
                Ok(path) => match settings::load_detailed(&path) {
                    Ok(loaded) => {
                        settings_warnings.extend(loaded.set_aside());
                        (loaded.settings, Some(path), false, None)
                    }
                    Err(error) => (
                        AppSettings::default(),
                        Some(path),
                        true,
                        Some(error.to_string()),
                    ),
                },
                Err(error) => (AppSettings::default(), None, true, Some(error.to_string())),
            };
        if strict && let Some(error) = &status {
            return Err(error.clone());
        }
        if settings.experiment(settings::Experiment::MultiDeviceWindow) {
            crate::device::offer_local_identity();
        }
        let default_database_path = SessionRuntime::default_database_path().ok();
        let (
            session,
            restored,
            projects,
            worktrees,
            save_health,
            restore_warnings,
            unread_device_layouts,
        ) = match SessionRuntime::open_default() {
            Ok((mut session, restored)) => {
                let (projects, worktrees) = session.take_catalog();
                let save_health = SaveHealthState::new(session.database_path().to_owned());
                // It asks the daemon, so it runs beside startup. A
                // terminal this window starts meanwhile is the daemon's
                // before its transcript exists. Failure is diagnostic
                // only: transcripts are a convenience, and refusing to
                // start because stale ones could not be reclaimed would be
                // absurd.
                let pruner = session.transcript_pruner();
                let pruning = std::thread::Builder::new()
                    .name("cagents-transcript-prune".into())
                    .spawn(move || {
                        if let Err(error) = pruner.run() {
                            tracing::warn!(
                                %error,
                                "could not reclaim unowned terminal transcripts"
                            );
                        }
                    });
                if let Err(error) = pruning {
                    tracing::warn!(
                        %error,
                        "could not start reclaiming unowned terminal transcripts"
                    );
                }
                let warnings = session.restore_warnings().to_vec();
                let unread_device_layouts = session.unread_device_layouts();
                (
                    Some(session),
                    restored,
                    projects,
                    worktrees,
                    Some(save_health),
                    warnings,
                    unread_device_layouts,
                )
            }
            Err(error) => {
                if strict {
                    return Err(format!("could not restore workspace: {error}"));
                }
                let save_health = SaveHealthState::writer_unavailable(default_database_path);
                (
                    None,
                    None,
                    Vec::new(),
                    Vec::new(),
                    Some(save_health),
                    Vec::new(),
                    0,
                )
            }
        };
        let mut restored = restored.unwrap_or_default();
        normalize_restored_titles(&mut restored);
        retire_duplicate_utility_cards(&mut restored);
        Ok(Bootstrap {
            workspace: restored,
            session,
            projects,
            worktrees,
            settings,
            settings_path,
            settings_write_blocked,
            status,
            save_health,
            restore_warnings,
            unread_device_layouts,
            settings_warnings,
        })
    }

    pub fn load_startup(first_frame_probe: bool) -> Result<Startup, String> {
        #[cfg(feature = "latency-harness")]
        if crate::latency_fixture::Fixture::from_env().is_some() {
            return Ok(Startup {
                first_frame_probe,
                bootstrap: Self::fixture_bootstrap(),
                window_view: None,
                pull_request_memory: Default::default(),
            });
        }
        let strict = first_frame_probe || instance::ui_launch_handshake_requested();
        let mut bootstrap = Self::bootstrap(strict)?;
        let view = bootstrap
            .session
            .as_ref()
            .map(|session| {
                session
                    .operation_store()
                    .load_window_view()
                    .map_err(|error| error.to_string())?
                    .map(|value| {
                        serde_json::from_str::<WindowView>(&value)
                            .map_err(|error| format!("could not restore window view: {error}"))
                    })
                    .transpose()
            })
            .transpose();
        let window_view = match view {
            Ok(view) => view.flatten(),
            Err(error) if strict => return Err(error),
            Err(error) => {
                bootstrap.status = Some(error);
                None
            }
        };
        // A window that keeps no state records nothing for the others.
        let pull_request_memory = if bootstrap.session.is_some() {
            pull_request_ui::PullRequestMemory::opening()
        } else {
            Default::default()
        };
        Ok(Startup {
            first_frame_probe,
            bootstrap,
            window_view,
            pull_request_memory,
        })
    }

    /// Restore this window's saved presentation around its saved scope.
    /// Strip offsets must be known before the scope binds its camera, and
    /// binding the scope's source control clears the panel's disclosures, so
    /// the sidebar view is applied after that first binding.
    /// `scope_project` is the project whose worktree record holds the saved
    /// scope. The record outlives the worktree's sidebar row, so a removed
    /// worktree can still fall back to its own project.
    fn restore_window_view(
        &mut self,
        view: Option<WindowView>,
        scope_project: Option<ProjectId>,
    ) -> Task<Message> {
        let restored = self.restore_window_view_and_scope(view, scope_project);
        // The scope was shown first, so a removed one falls back as it
        // would anywhere; then the workspace, if the window showed it.
        self.slots_ready = true;
        let workspace = self.reconcile_slots().unwrap_or_else(Task::none);
        Task::batch([restored, workspace])
    }

    fn restore_window_view_and_scope(
        &mut self,
        view: Option<WindowView>,
        scope_project: Option<ProjectId>,
    ) -> Task<Message> {
        if let Some(view) = &view {
            self.worktree_offsets.clone_from(&view.worktree_offsets);
            self.channel_offsets.clone_from(&view.channel_offsets);
            self.slots.clone_from(&view.slots);
            self.project_ui
                .acknowledged_merged_worktree_notices
                .clone_from(&view.acknowledged_merged_worktree_notices);
        }
        let saved_scope = (
            self.durable.active_worktree.clone(),
            self.durable.active_channel,
        );
        let scope = self.restore_workspace_scope(view.is_some(), scope_project);
        let Some(view) = view else {
            return scope;
        };
        // Binding the restored scope cleared the panel's worktree-local
        // state, which the view now puts back, but only when the window
        // came back to the worktree that state was saved for.
        let kept_scope = match saved_scope {
            (_, Some(channel)) => self.durable.active_channel == Some(channel),
            (worktree, None) => {
                self.durable.active_channel.is_none() && self.durable.active_worktree == worktree
            }
        };
        // The view and workspace have separate checkpoints. The inspector
        // can also bind the panel to a checkout outside the active scope.
        let kept_binding = view.sidebar_binding.as_ref().is_none_or(|binding| {
            binding.worktree.as_ref() == self.sidebar_state.active_worktree()
        });
        self.sidebar_state
            .restore_view(if kept_scope && kept_binding {
                view.sidebar
            } else {
                view.sidebar.without_worktree_panel()
            });
        // A page this build no longer has, such as Experimental once its
        // last experiment retires, leaves the current one.
        if let Some(category) = view.settings_category.filter(|category| category.shown()) {
            self.settings_category = category;
        }
        self.settings_search = view.settings_search;
        // The first read was built before the view restored its file filter
        // and open folders, so it would list neither.
        let reload = match self.sidebar_state.active_worktree().cloned() {
            Some(key)
                if !self.sidebar_state.files_query().is_empty()
                    || self
                        .sidebar_state
                        .expanded_directory_paths()
                        .next()
                        .is_some() =>
            {
                self.reload_source_control(&key)
            }
            _ => Task::none(),
        };
        Task::batch([scope, reload])
    }

    fn rebuild_workspace(state: &WorkspaceState) -> Workspace {
        // Durable state names each card once; a repeat keeps its first place,
        // as the strip always has.
        let mut seen = HashSet::new();
        let cards = state
            .cards
            .iter()
            .filter(|card| card.existence.is_open() && seen.insert(card.id))
            .map(Self::workspace_card);
        let mut workspace =
            Workspace::with_cards(WorkspaceConfig::default(), cards).unwrap_or_default();
        if let Some(focused) = state.focused {
            let _ = workspace.focus(focused);
        }
        workspace
    }

    /// The strip's entry for `card`, at its saved width.
    fn workspace_card(card: &CardState) -> WorkspaceCard {
        let width = if card.width_fraction.is_finite() && card.width_fraction > 0.0 {
            CardWidth::Fraction(card.width_fraction.min(1.0))
        } else {
            CardWidth::Fraction(0.5)
        };
        WorkspaceCard::new(
            card.id,
            if matches!(card.kind, CardKind::Browser(_)) {
                browser_host::TITLE.to_owned()
            } else {
                card.title.clone()
            },
            width,
        )
        .unwrap_or_else(|_| WorkspaceCard {
            id: card.id,
            accessible_name: "Workspace card".into(),
            width: CardWidth::Fraction(0.5),
        })
    }

    fn repository_load_task(
        &mut self,
        path: PathBuf,
        project_id: Option<ProjectId>,
        open_cards: bool,
    ) -> Task<Message> {
        self.project_load_task(path, project_id, open_cards, None)
    }

    fn project_load_task(
        &mut self,
        path: PathBuf,
        project_id: Option<ProjectId>,
        open_cards: bool,
        kind: Option<ProjectKind>,
    ) -> Task<Message> {
        if crate::device::is_remote() {
            return self.device_project_load_task(path, project_id.unwrap_or_default(), kind);
        }
        let project_id = project_id.unwrap_or_default();
        if open_cards {
            return self.resolve_picked_repository(path, project_id, kind);
        }
        self.begin_repository_load(path, project_id, false, kind)
    }

    fn begin_repository_load(
        &mut self,
        path: PathBuf,
        project_id: ProjectId,
        open_cards: bool,
        kind: Option<ProjectKind>,
    ) -> Task<Message> {
        self.repository_load_sequence = self.repository_load_sequence.wrapping_add(1);
        let generation = self.repository_load_sequence;
        self.repository_generations.insert(project_id, generation);
        if let Some(previous) = self
            .repository_pr_cancellations
            .insert(project_id, CancellationToken::new())
        {
            previous.cancel();
        }
        // Liveness is not authority. A poll starting says nothing about whether
        // the user is still authorized against the same repository, so the last
        // confirmed identity rides along and the sidebar keeps its pull-request
        // actions until a refresh actually completes and reports otherwise.
        let availability = GitHubAvailability::Loading {
            confirmed: self
                .github_availability
                .get(&project_id)
                .and_then(GitHubAvailability::repository_key)
                .cloned(),
        };
        if let Some(project) = self
            .sidebar_model
            .projects
            .iter_mut()
            .find(|project| project.id == project_id)
        {
            project.github_status = availability.label().into();
            project.reloading = true;
        }
        self.github_availability.insert(project_id, availability);
        self.repository_read_task(path, project_id, generation, open_cards, kind)
    }

    #[cfg(target_os = "linux")]
    fn register_deferred_browsers(&mut self) {
        // A browser created before the factory arrives is already registered
        // as Hydrating, but has no worker. Reset every Loading browser so the
        // lifecycle can actually start it once the parent window is ready.
        let pending = self
            .durable
            .cards
            .iter()
            .filter(|card| {
                can_register_deferred_browser(
                    card,
                    matches!(self.cards.get(&card.id), Some(CardRuntime::Loading)),
                )
            })
            .map(|card| (card.id, self.exposure(card.id)))
            .collect::<Vec<_>>();
        let now = Instant::now();
        for (card, exposure) in pending {
            self.lifecycle
                .register(card, exposure, Residency::Hibernated, now);
            self.set_residency(card, Residency::Hibernated);
        }
    }

    fn initialize_runtimes(&mut self) -> Task<Message> {
        let initial_views = self.local_view_scopes();
        self.startup_gate.initial_panes.capture(
            instance::window_launch_restore_policy(),
            &self.durable.cards,
        );
        self.startup_gate.initial_panes.capture_views(initial_views);
        let mut repository_tasks = Vec::new();
        let open_terminals_exposed = |exposure| {
            self.durable
                .cards
                .iter()
                .filter(|card| {
                    card.existence.is_open()
                        && self.exposure(card.id) == exposure
                        && matches!(&card.kind, CardKind::Terminal(_))
                })
                .map(|card| card.id)
                .collect::<HashSet<_>>()
        };
        let initially_visible = open_terminals_exposed(Exposure::Visible);
        let initially_prefetch = open_terminals_exposed(Exposure::Prefetch);
        // Closed cards keep their history in the workspace but start nothing.
        let open = self
            .durable
            .cards
            .iter()
            .filter(|card| card.existence.is_open())
            .cloned()
            .collect::<Vec<_>>();
        for card in open {
            let exposure = self.exposure(card.id);
            let terminal_residency =
                restored_terminal_residency(&card.kind, exposure, self.residency(card.id));
            #[cfg(target_os = "linux")]
            let runtime_residency =
                restored_runtime_residency(&card.kind, exposure, self.residency(card.id));
            match card.kind {
                CardKind::Terminal(session) => {
                    if self.prepare_saved_terminal(card.id, &session) {
                        repository_tasks.push(self.inspect_saved_terminal(card.id));
                        continue;
                    }
                    let terminal_residency =
                        terminal_residency.expect("terminal restore has lifecycle residency");
                    self.lifecycle.register(
                        card.id,
                        exposure,
                        terminal_residency.clone(),
                        Instant::now(),
                    );
                    self.set_residency(card.id, terminal_residency);
                    if terminal_ended(&session) {
                        // An ended terminal is restored the way it was left,
                        // however it ended. Its card states the outcome and
                        // offers a relaunch; it is not a runtime failure.
                        self.lifecycle.remove(card.id);
                        self.cards.insert(card.id, CardRuntime::Completed);
                    } else {
                        // Restored terminals remain detached until lifecycle
                        // reconciliation admits them under the terminal startup
                        // budget. An agent's row still has to report what the
                        // agent is doing, which takes an attached connection
                        // but no visible surface.
                        if agent_ui::observes_terminal_agent(&session) {
                            self.restored_agent_attaches.push_back(card.id);
                        }
                        self.cards.insert(card.id, CardRuntime::Loading);
                    }
                }
                CardKind::Chat(session) => {
                    if self.is_saved_history_reader(card.id, &session) {
                        // `saved_history_connection` decides whether this
                        // restore may recreate the reader or only attach.
                        repository_tasks.push(self.open_chat(
                            card.id,
                            session,
                            crate::chat::Intent::Restore,
                        ));
                        continue;
                    }
                    if (self.shared_views.attached.contains(&card.id)
                        && !self.durable.local_only_cards.contains(&card.id))
                        || self.durable.pending_chat_admissions.get(&card.id) == Some(&session)
                    {
                        // Show saved text without admitting provider effects
                        // from a cached shared descriptor.
                        self.await_shared_chat_admission(card.id, session);
                        continue;
                    }
                    // A conversation with an outstanding close attaches
                    // once its receipt has been read (see `resume_stopping_chats`).
                    if self.awaits_stop(card.id, &session) {
                        continue;
                    }
                    // Whether this is an attach, a daemon-proven upgrade
                    // handoff or a fresh resume is not knowable here: only the
                    // live daemon proof answers it, and that is read on the
                    // connection. The card states what it wants.
                    repository_tasks.push(self.open_chat(
                        card.id,
                        session,
                        crate::chat::Intent::Restore,
                    ));
                }
                #[cfg(target_os = "linux")]
                CardKind::Browser(_) => {
                    self.set_residency(card.id, runtime_residency);
                    self.cards.insert(card.id, CardRuntime::Loading);
                }
                #[cfg(not(target_os = "linux"))]
                CardKind::Browser(session) => {
                    debug_assert!(matches!(
                        browser_restore_action(&session),
                        BrowserRestoreAction::OfferExternal(_)
                    ));
                    self.cards.insert(
                        card.id,
                        CardRuntime::Failed(
                            "This cagents build does not include the integrated browser. Open the saved URL in your system browser."
                                .into(),
                        ),
                    );
                }
                CardKind::Repository(view) => {
                    // A parked file pane needs its reopened owner before
                    // it can bind to the correct project and editor kind.
                    if !self.project_ui.parked_channels.contains_key(&view.project) {
                        repository_tasks.push(self.attach_repository_pane(card.id, view));
                    }
                }
                CardKind::PullRequests(view) => {
                    repository_tasks.push(self.attach_pull_request_pane(card.id, view));
                }
                kind @ (CardKind::Settings
                | CardKind::Accounts
                | CardKind::Automations
                | CardKind::Work) => {
                    self.set_residency(card.id, Residency::Hot);
                    self.cards.insert(card.id, CardRuntime::utility(&kind));
                    if matches!(kind, CardKind::Automations) {
                        repository_tasks
                            .push(self.update_automation_ui(crate::automation_ui::Action::Refresh));
                    }
                }
            }
        }

        // Restored integrated browsers wait for the rendering factory. A
        // browserless build leaves their durable descriptors untouched and
        // renders an explicit external-open path instead.
        Task::batch([
            self.reconcile_lifecycle(&initially_visible, &HashSet::new(), &initially_prefetch)
                .0,
            self.attach_next_restored_agent(),
            Task::batch(repository_tasks),
            // Saved panes waiting for their workspace say whether an update
            // restore is why.
            self.watch_update_recovery(),
        ])
    }
}

impl Application for Cagents {
    type Executor = cosmic::executor::Default;
    type Flags = (
        Option<async_channel::Receiver<instance::UiActivation>>,
        Startup,
    );
    type Message = Message;

    const APP_ID: &'static str = instance::APPLICATION_ID;

    fn on_app_exit(&mut self) -> Option<Message> {
        self.core
            .main_window_id()
            .map(Message::WindowCloseRequested)
    }

    fn on_close_requested(&self, id: window::Id) -> Option<Message> {
        Some(Message::WindowCloseRequested(id))
    }

    /// The shell's own theme changed under us.
    ///
    /// An open document page has the tone it was rendered with baked into its
    /// pixels, so a shell that went from light to dark leaves the reader with
    /// exactly the glaring page this feature exists to prevent. Only the
    /// staleness is recorded here, and never the render itself: libcosmic
    /// discards whatever this returns when the notice arrives as a theme
    /// change rather than a mode change (`app/cosmic.rs` returns its own
    /// window commands and drops this task), so dispatching from here would
    /// leave a page waiting on a render that was never started.
    ///
    /// The theme applied to the window is only the shell's while the
    /// preference follows the system. An explicit Dark or Light choice keeps
    /// the theme this application already set, and that path re-tones through
    /// `synchronize_appearance`, whose task is honoured.
    fn system_theme_update(
        &mut self,
        _keys: &[&'static str],
        theme: &cosmic::cosmic_theme::Theme,
    ) -> Task<Message> {
        self.document_tone_stale = self.settings.app_theme == AppTheme::System;
        if self.document_tone_stale {
            // Terminals take the desktop's new pane colors now, beside the
            // window that repaints with them, rather than at a refresh that
            // waits while the window is unfocused. `core` only takes `theme`
            // after this hook returns.
            let terminal = self
                .settings
                .effective_terminal_theme(|| terminal_pane_colors(theme));
            self.apply_terminal_theme(terminal);
            // This hook is outside `update()`, so it cannot rely on the
            // normal reconciliation pass to discover the stale document.
            self.refresh_ui.arm_reconciliation();
        }
        Task::none()
    }

    fn init(mut core: Core, (activation_rx, startup): Self::Flags) -> (Self, Task<Message>) {
        cosmic::app::native_clipboard::set_widget_clipboard_write_observer(Some(
            chat_ui::invalidate_copy_intent,
        ));
        if let Err(error) = crate::performance::chat_stage::initialize_from_environment() {
            tracing::warn!(target: "cagents::chat_stage", error_code = ?error.raw_os_error(),
                "Could not enable opt-in chat stage measurements");
        }
        std::thread::spawn(chat_ui::prune_pasted_images);
        // Before any system theme is applied, so none shows the stock warning.
        cosmic::theme::adjust_system_themes(crate::theme::attention_in_yellow);
        // Before anything is shaped: no text may select a face swash cannot shape.
        let unusable_faces = cagents_ui_terminal::drop_faces_without_advances();
        if unusable_faces > 0 {
            tracing::info!(
                unusable_faces,
                "Left out installed fonts that declare no advances"
            );
        }
        core.window.show_headerbar = false;
        core.window.border_padding = Some(0);
        // AppKit draws these as the traffic lights.
        #[cfg(target_os = "macos")]
        {
            core.window.show_close = false;
            core.window.show_maximize = false;
            core.window.show_minimize = false;
        }
        #[cfg(feature = "latency-harness")]
        let latency_fixture = crate::latency_fixture::Fixture::from_env();
        let Bootstrap {
            workspace: durable,
            session,
            mut projects,
            mut worktrees,
            mut settings,
            settings_path,
            settings_write_blocked,
            status,
            save_health,
            restore_warnings,
            unread_device_layouts,
            settings_warnings,
        } = startup.bootstrap;
        reconcile_restored_projects(&mut projects, &mut worktrees, &durable.project_order);
        let browser_agents =
            browser_agents::State::beside(session.as_ref().map(|session| session.database_path()));
        let retired = worktree_ui::retire_missing_worktrees(&mut worktrees);
        let scope_project = durable.active_worktree.as_ref().and_then(|scope| {
            worktrees
                .iter()
                .find(|worktree| worktree.path == *scope)
                .map(|worktree| worktree.project_id)
        });
        if let Some(session) = &session {
            session.save_worktrees(retired);
        }
        let window_view = startup.window_view;
        let inspector_open_by_default = settings.inspector_open_by_default;
        if let Some(view) = &window_view {
            settings.sidebar_width = sidebar::clamp_expanded_width(view.sidebar_width);
            // Whole pixels, as a drag leaves it, so Settings steps from it.
            settings.inspector_width = if view.inspector_width.is_finite() {
                view.inspector_width
                    .round()
                    .clamp(design::INSPECTOR_MIN_WIDTH, design::INSPECTOR_MAX_WIDTH)
            } else {
                AppSettings::default().inspector_width
            };
        }
        let sidebar_projects = projects
            .iter()
            .filter(|project| project.existence.is_open())
            .map(|project| {
                SidebarProject::new(
                    project.id,
                    RepositoryId(project.id.as_uuid()),
                    project.name.clone(),
                    project.repository.clone(),
                    worktrees
                        .iter()
                        .filter(|worktree| {
                            worktree.project_id == project.id && worktree.existence.is_open()
                        })
                        .map(|worktree| {
                            SidebarWorktree::from_durable(
                                worktree.id,
                                worktree.path.clone(),
                                worktree.branch.clone(),
                            )
                        })
                        .collect(),
                    Vec::new(),
                )
                .with_kind(project.kind)
            })
            .collect();
        let workspace = Self::rebuild_workspace(&durable);
        let chat_ui = chat_ui::State::for_workspace(&durable);
        let (terminal_wake_tx, terminal_wake_rx) = async_channel::unbounded();
        // The daemon owns both inventories, so one connection observes them
        // for the window's lifetime, independently of any attached panes.
        let (hosted_terminals_tx, hosted_terminals_rx) = async_channel::unbounded();
        let (workspace_model_updates, workspace_model_rx) = async_channel::unbounded();
        let (workspace_model_tx, workspace_model_requests) = workspace_model_sync::model_channel();
        if !startup.first_frame_probe {
            // The window's own model and inventory are the primary device's.
            let primary = crate::device::registry().primary();
            workspace_model_sync::observe_workspace_model(
                primary,
                workspace_model_updates.clone(),
                Some(hosted_terminals_tx),
            );
            workspace_model_sync::publish_workspace_model(
                primary,
                workspace_model_updates,
                workspace_model_requests,
            );
        }
        let activation_rx = activation_rx.unwrap_or_else(|| async_channel::unbounded().1);
        let settings_draft = SettingsDraft::from_settings(&settings);
        let shared_views = shared_views::State::for_workspace(&durable);
        let project_ui = project_ui::State::for_workspace(&durable, &projects);
        let workspace_history = crate::tab_history::TabHistory::from_recent(
            durable
                .workspace_history
                .iter()
                .copied()
                .take(WORKSPACE_HISTORY_LIMIT),
        );
        // A window that keeps no state records nothing for the others.
        let update_resume = if session.is_some() {
            update_resume::State::shared()
        } else {
            update_resume::State::default()
        };
        let mut app = Self {
            startup_gate: startup_gate::State::default(),
            core,
            workspace,
            durable: Arc::new(durable),
            cards: HashMap::new(),
            terminal_working_directories: HashMap::new(),
            terminal_find: HashMap::new(),
            terminal_review_card: None,
            terminal_review_revision: 0,
            terminal_review_identity: None,
            terminal_review_input: cagents_ui_terminal::ReviewInputBarrier::default(),
            terminal_context: None,
            terminal_paste: None,
            terminal_paste_input: None,
            terminal_transfers: HashMap::new(),
            card_chrome: HashMap::new(),
            card_indices: card_index::CardIndex::default(),
            place_index: inspector_place::PlaceIndex::default(),
            palette: palette_ui::State::default(),
            recently_closed: Vec::new(),
            presence: HashMap::new(),
            lifecycle: LifecycleManager::new(LifecycleBudget {
                max_hot_cards: settings.max_hot_cards,
                offscreen_grace: Duration::from_millis(settings.hibernation_delay_ms),
            }),
            lsp: LspManager::new(settings.language_servers.clone())
                .with_lifecycle(settings.lsp_idle_timeout_seconds, settings.lsp_max_sessions),
            lsp_documents: HashMap::new(),
            lsp_contexts: HashMap::new(),
            lsp_pending_jumps: HashMap::new(),
            next_lsp_document: 0,
            terminal_wake_tx,
            terminal_wake_rx,
            hosted_terminals_rx,
            pending_terminal_lineage: HashMap::new(),
            terminal_starts: std::sync::Mutex::new(HashMap::new()),
            terminal_failure: terminal_failure::State::default(),
            terminal_save: terminal_save::State::default(),
            terminal_ids: Default::default(),
            workspace_resize: None,
            held_workspace_resizes: HashMap::new(),
            saved_terminals: saved_terminal::State::default(),
            pending_adoptions: Vec::new(),
            restored_agent_attaches: VecDeque::new(),
            relaunched_terminals: HashSet::new(),
            terminal_crash_notices: HashMap::new(),
            shared_views,
            workspace_model: Default::default(),
            browser_agents,
            shared_project_recovery: Default::default(),
            project_devices: Default::default(),
            workspace_model_rx,
            workspace_model_tx,
            activation_rx,
            notification_ui: notification_ui::State::default(),
            attention_focus_epoch: 0,
            daemon_health_ui: daemon_health_ui::State::default(),
            device_mirrors: device_mirrors::State::for_window(startup.first_frame_probe),
            session,
            save_health,
            session_recovery: session_recovery::State::default(),
            settings_base: Arc::new(settings.clone()),
            settings_save_generation: 0,
            pending_chat_preferences: HashMap::new(),
            settings_ack_generation: 0,
            settings_reset_generation: None,
            settings_save_lane: Arc::new(std::sync::Mutex::new(None)),
            window_view_save_lane: Default::default(),
            window_view_save_pending: false,
            update_prepared: false,
            update_flush_pending: false,
            update_generation: 0,
            update_committed: false,
            window_close_save: None,
            window_close_attempt: 0,
            verified_exit_snapshot: None,
            exit: None,
            document_tone_stale: false,
            settings,
            #[cfg(target_os = "linux")]
            browser_teardowns: Vec::new(),
            #[cfg(target_os = "linux")]
            browser_import: browser_import_ui::State::default(),
            #[cfg(target_os = "linux")]
            browser_menu: browser_menu::State::default(),
            #[cfg(target_os = "linux")]
            browser_clipboard: browser_clipboard::State::default(),
            #[cfg(target_os = "linux")]
            chrome_popup: chrome_popup::State::default(),
            #[cfg(target_os = "linux")]
            chrome_tip: chrome_tip::State::default(),
            terminal_teardowns: Vec::new(),
            #[cfg(target_os = "linux")]
            browser_factory: None,
            #[cfg(target_os = "linux")]
            browser_backend: browser_backend::State::default(),
            #[cfg(target_os = "linux")]
            browser_parent_lifetime: None,
            system_url_opener: file_manager::SystemUrlOpener::default(),
            device_file_opens: HashMap::new(),
            device_copies: HashMap::new(),
            stored_image_opens: HashMap::new(),
            window_scale_factor: 1.0,
            window_scale_factor_observed: false,
            window_width: 1_600.0,
            window_height: 900.0,
            window_filled: false,
            window_state_observed: false,
            right_edge_tiled: false,
            window_controls_points: None,
            settings_path,
            settings_write_blocked,
            notices: NoticeLog::default(),
            sidebar_model: SidebarModel::ready(SidebarMode::Expanded, sidebar_projects)
                .on_device(crate::device::selected().map(|device| device.name.clone())),
            sidebar_state: SidebarState::default(),
            project_ui,
            worktree_protections: Default::default(),
            channel_ui: channel_ui::State::with_saved_worktrees(&worktrees),
            sidebar_selection_ui: sidebar_selection_ui::State::default(),
            candidates_selection_ui: candidates_selection_ui::State::default(),
            chat_ui,
            resume_ui: resume_ui::State::default(),
            update_ui: update_ui::State::new(),
            update_resume,
            pane_follow: None,
            branch_ui: branch_ui::State::default(),
            history_ui: history_ui::State::default(),
            refresh_ui: refresh_ui::State::default(),
            source_control_mutations: HashMap::new(),
            inspector_sources: source_control_ui::InspectorSources::default(),
            inspector_action_card: None,
            operation_recovery: Default::default(),
            device_ui: device_ui::State::default(),
            device_update_ui: device_update_ui::State::default(),
            device_github: device_github::State::default(),
            phone_ui: phone_ui::State::default(),
            account_ui: account_ui::State::installation().into(),
            sign_ins: account_ui::SignIns::default(),
            automation_ui: crate::automation_ui::State::default(),
            commands: command_ui::Commands::default(),
            prompt_answering: crate::prompt_answering_ui::State::default(),
            work_ui: crate::work_ui::State::default(),
            worktrees_ui: crate::worktrees_ui::State::default(),
            candidates_ui: crate::candidates_ui::State::default(),
            agents_ui: crate::agents_ui::State::default(),
            automation_approval: automation_approval::State::default(),
            chrome_ui: chrome_ui::State::default()
                .with_user_titles(
                    window_view
                        .as_ref()
                        .map(|view| view.user_titles.clone())
                        .unwrap_or_default(),
                    window_view
                        .as_ref()
                        .map(|view| view.published_titles.clone())
                        .unwrap_or_default(),
                )
                .with_projects_collapsed(
                    window_view
                        .as_ref()
                        .is_some_and(|view| view.projects_sidebar_collapsed),
                ),
            pull_request_inspector: pull_request_ui::State::default(),
            pull_request_memory: startup.pull_request_memory,
            active_workspace: None,
            read_only_history_workspace: None,
            worktree_focus: HashMap::new(),
            worktree_offsets: HashMap::new(),
            channel_offsets: HashMap::new(),
            worktree_owners: Default::default(),
            #[cfg(any(test, feature = "development"))]
            projected_protections: Default::default(),
            known_worktree_roots: worktrees
                .iter()
                .map(|worktree| worktree.path.clone())
                .collect(),
            worktree_paths: worktree_ui::WorktreePathIndex::default(),
            pull_request_board: chat_ui::PullRequestBoard::default(),
            pull_request_observations: Default::default(),
            workspace_view_generation: 0,
            workspace_scroll_id: widget::Id::new("workspace-strip-0"),
            github_availability: window_state::GitHubAvailabilityMap::default(),
            review_repositories: HashMap::new(),
            review_watches: HashMap::new(),
            repository_generations: HashMap::new(),
            repository_pr_cancellations: HashMap::new(),
            repository_load_sequence: 0,
            worktree_dialog: None,
            settings_reset_confirm: false,
            dont_ask_again: BTreeSet::new(),
            settings_reset_keyboard_nav: None,
            pull_request_dialog: None,
            pull_request_dialog_generation: 0,
            dirty_repository_close: None,
            chat_close_confirm: None,
            transient_work_close: None,
            automation_close_generation: 0,
            terminal_close: None,
            queued_card_closes: close_queue::State::default(),
            terminal_close_attempts: HashSet::new(),
            completed_release: None,
            hidden_closes: HashSet::new(),
            held_close_answer: None,
            kept_panes: Vec::new(),
            slots: slots::Slots::default(),
            slots_installed: false,
            slots_arrival: None,
            slots_placement: slots::Placement::Marked,
            slots_arrived_empty: false,
            recent_panes: Vec::new(),
            slots_ready: false,
            terminal_close_generation: 0,
            closed_terminal_cards: HashSet::new(),
            proven_gone_cards: HashSet::new(),
            uncertain_terminal_proofs: HashMap::new(),
            rejoining_terminals: terminal_rejoin::Rejoins::default(),
            terminal_releases: terminal_release::Releases::default(),
            terminal_recovery_attempts: HashSet::new(),
            retained_outputs: HashMap::new(),
            pending_terminal_handoffs: HashMap::new(),
            unsaved_chat_returns: HashMap::new(),
            terminal_handoff_commit_inflight: false,
            worktree_operations: HashMap::new(),
            preparing_pr_checkouts: HashMap::new(),
            pending_panel_open: None,
            deferred_navigation: VecDeque::new(),
            owed_projection: None,
            attention_scope_changed: false,
            dispatching: 0,
            frame_clock: FrameClock::default(),
            latency: crate::performance::InteractionLatency::default(),
            latency_focus: None,
            #[cfg(feature = "latency-harness")]
            latency_fixture,
            #[cfg(feature = "latency-harness")]
            latency_fixture_started: false,
            // A window saved before each pane had its own inspector opens the
            // focused pane's as the window's was. Every pane nobody opened or
            // closed one in, as in a window never saved, follows the default.
            pane_inspectors: window_view
                .as_ref()
                .map_or_else(pane_inspector::PaneInspectors::default, |view| match &view
                    .inspector_choices
                {
                    Some(choices) => {
                        pane_inspector::PaneInspectors::restore_choices(choices.clone())
                    }
                    None => pane_inspector::PaneInspectors::restore(
                        view.open_inspectors.clone(),
                        view.context_inspector_open,
                    ),
                })
                .with_default(inspector_open_by_default),
            context_sections: window_view
                .as_ref()
                .map_or_else(context_sections::Sections::default, |view| {
                    view.context_sections
                }),
            settings_category: SettingsCategory::Appearance,
            settings_search: String::new(),
            shortcut_conflict_layout: cagents_ui_settings::ConflictLayout::Active,
            keyboard_layout: None,
            tab_history: crate::tab_history::TabHistory::default(),
            workspace_history,
            workspace_cycle_modifiers: keyboard::Modifiers::empty(),
            keyboard_modifiers: keyboard::Modifiers::empty(),
            settings_draft,
            settings_feedback: None,
            settings_pane_focused: false,
            reopen_utility: None,
            settings_pending: HashMap::new(),
            settings_generation: 0,
            settings_invalid: HashMap::new(),
            settings_save_error: None,
            status: status.map(TransientNotice::error),
            lifecycle_sweep_deadline: None,
            lifecycle_sweep_generation: 0,
            navigation_save: None,
            replica_capture: ReplicaCapture::default(),
            navigation_save_generation: 0,
            pending_repository_reconciliation: Vec::new(),
            observed_run: None,
            released_repository_navigation: HashMap::new(),
            keyboard_owed: None,
            escape_answered: false,
            held_key: held_key::HeldKey::default(),
            hover_focus: None,
            reported_title_save: ReportedTitleSave::default(),
            lifecycle_sweep_destination: None,
            input_trace: crate::input_trace::InputTrace::default(),
        };
        // One notice per lost card, not a single joined line, so distinct
        // failures stay distinct. The alternative this replaces was losing
        // cards with no diagnostic anywhere in the UI.
        for warning in restore_warnings {
            app.notices.record(card_restore_notice(&warning));
        }
        if let Some(notice) = device_layouts_restore_notice(unread_device_layouts) {
            app.notices.record(notice);
        }
        for warning in settings_warnings {
            app.notices.record(TransientNotice::warning(warning));
        }
        app.forget_names_taken_as_titles();
        app.sidebar_state
            .restore_unread_updates(app.durable.agent_updates.clone());
        app.sidebar_model
            .apply_project_order(&app.durable.project_order);
        app.sidebar_state
            .set_worktree_sort(app.settings.worktree_sort);
        app.sync_sidebar_checkouts();
        // Nothing shows candidates yet, so the views only learn whether to
        // offer them.
        app.work_ui.offer_candidates(app.candidates_enabled());
        app.worktrees_ui.offer_candidates(app.candidates_enabled());
        app.sidebar_state
            .set_show_worktree_changes_icons(app.settings.show_worktree_changes_icons);
        app.account_ui.set_turned_off(&app.settings);
        // `view` lays the strip out against the width `Workspace` holds, which
        // starts at zero, and `PanSurface` only publishes its real bounds once
        // it has been mounted and redrawn. A strip projected against zero
        // mounts nothing but its overscan band, so without a seed the frame in
        // which the strip first appears - at startup, and again when the first
        // card arrives - flashes empty and rebuilds every card's widget state.
        // The navigation and the strip split the window, so subtracting it from
        // the starting width is the closest estimate available before the
        // surface reports its own. The strip then replaces the estimate itself,
        // from its own measured bounds, through `WorkspaceViewportEvent`; the
        // window's own resize only re-derives the densities. Card widths are
        // fractions re-derived per frame, so an estimate costs nothing but is
        // enough to mount them.
        let sidebar_width =
            sidebar::effective_width(app.projects_sidebar_mode(), app.settings.sidebar_width);
        let _ = app
            .workspace
            .resize_viewport((app.content_width() - sidebar_width).max(0.0));
        // The disposable window exercises normal construction and rendering.
        // Login-shell discovery, providers and workspace attachments start
        // only in the real workspace.
        if startup.first_frame_probe {
            return (app, Task::none());
        }
        #[cfg(feature = "latency-harness")]
        if app.latency_fixture.is_some() {
            app.cards = app
                .durable
                .cards
                .iter()
                .map(|card| {
                    (
                        card.id,
                        CardRuntime::Failed(
                            "Synthetic latency workload; no terminal process".into(),
                        ),
                    )
                })
                .collect();
            app.lifecycle = LifecycleManager::new(LifecycleBudget::default());
            app.pane_inspectors = pane_inspector::PaneInspectors::default();
            app.sync_refresh_reconciliation_deadline();
            let chrome = app.sync_chrome();
            let protections = app.sync_worktree_protections();
            return (app, Task::batch([chrome, protections]));
        }
        let scope = app.restore_window_view(window_view, scope_project);
        // Closed/exited replacements can still owe a lost durable acknowledgement.
        for card in &app.durable.cards {
            let terminal = match &card.kind {
                CardKind::Terminal(terminal) => Some(terminal),
                CardKind::Chat(chat) => chat.terminal.as_deref(),
                _ => None,
            };
            if let Some(terminal) = terminal {
                app.pending_terminal_handoffs
                    .insert(terminal.id, terminal.clone());
            }
        }
        app.refresh_sidebar_channels();
        let worktree_owners = app.refresh_sidebar_worktree_panes();
        app.start_notifications();
        let mut tasks = vec![
            scope,
            worktree_owners,
            app.sync_worktree_protections(),
            app.commit_terminal_handoffs(),
            Self::editor_discovery_task(),
            app.rehydrate_worktree_operations(),
            app.initialize_runtimes(),
            app.refill_terminal_ids(crate::device::DeviceKey::Primary),
            app.synchronize_appearance(1.0),
            app.query_window_scale_factor(),
            app.update_update_ui(update_ui::Action::Check),
            app.update_update_ui(update_ui::Action::Poll),
            app.update_update_ui(update_ui::Action::InspectInstallation),
            app.load_accounts(),
            app.sync_device_load_watch(),
            app.update_prompt_answering(crate::prompt_answering_ui::Action::Refresh),
            app.pull_request_memory.load(),
        ];
        if let Some(cache) = crate::browser_cache::directory() {
            tasks.push(iced::Task::future(crate::browser_cache::maintain(cache)).discard());
        }
        // Unused default chats are never saved. Recreate the active scope's
        // placeholder only after restored runtimes have been initialized.
        tasks.push(app.ensure_default_pane());
        tasks.extend(
            projects
                .into_iter()
                .filter(|project| project.existence.is_open())
                .map(|project| {
                    app.repository_load_task(project.repository, Some(project.id), false)
                }),
        );
        let task = Task::batch(tasks);
        app.sync_refresh_reconciliation_deadline();
        let chrome = app.sync_chrome();
        (app, Task::batch([task, chrome]))
    }

    fn core(&self) -> &Core {
        &self.core
    }
    fn core_mut(&mut self) -> &mut Core {
        &mut self.core
    }

    fn subscription(&self) -> Subscription<Message> {
        let _trace = crate::ui_trace::scope(crate::ui_trace::Phase::Subscription);
        // Times each part beneath the phase's total, to find the costly ones.
        macro_rules! part {
            ($label:literal, $subscription:expr) => {{
                let _part = crate::ui_trace::part(crate::ui_trace::Phase::Subscription, $label);
                $subscription
            }};
        }
        let operation_subscriptions =
            part!("worktree progress", self.worktree_progress_subscriptions());
        let mut subscriptions = vec![
            part!("chat", self.chat_subscription()),
            part!("notification", self.notification_subscription()),
            part!("notice expiry", self.notice_expiry_subscription()),
            part!("moved pane notice", self.pane_follow_subscription()),
            Subscription::run(device_health::daemon_health_stream).map(Message::DaemonHealth),
            part!("computer wake", self.computer_wake_subscription()),
            Subscription::run(crate::desktop_cursor_blink::stream).map(Message::CursorBlink),
            Subscription::run(crate::code_fence::updates).map(|()| Message::MarkdownFencesReady),
            part!("refresh", self.refresh_subscription()),
            part!("review request", self.review_request_subscription()),
            part!("git", self.git_subscription()),
            part!("account", self.account_subscription()),
            part!("automation", self.automation_subscription()),
            part!("prompt answering", self.prompt_answering_subscription()),
            part!("work", self.work_subscription()),
            part!("candidates", self.candidates_subscription()),
            part!("agents", self.agents_subscription()),
            part!("device copies", self.device_copy_subscription()),
            part!(
                "conversation pull request",
                self.conversation_pull_request_subscription()
            ),
            part!("chat activity", self.chat_activity_subscription()),
            part!(
                "automation approval",
                self.automation_approval_subscription()
            ),
            part!("document tone", self.document_tone_subscription()),
            part!("update", self.update_subscription()),
            #[cfg(target_os = "linux")]
            part!("chrome popup", self.chrome_popup_subscription()),
            Subscription::run_with(
                TerminalWakeSource(self.terminal_wake_rx.clone()),
                terminal_wake_stream,
            )
            .map(|wake| Message::TerminalWake {
                card: wake.card,
                generation: wake.generation,
            }),
            Subscription::run_with(
                HostedTerminalSource(self.hosted_terminals_rx.clone()),
                hosted_terminal_stream,
            )
            .map(|observation| match observation {
                terminal_adoption::InventoryObservation::Snapshot(terminals) => {
                    Message::HostedTerminalSnapshot(terminals)
                }
                terminal_adoption::InventoryObservation::Created(terminals) => {
                    Message::HostedTerminalsObserved(terminals)
                }
            }),
            Subscription::run_with(
                WorkspaceModelSource(self.workspace_model_rx.clone()),
                workspace_model_stream,
            )
            .map(Message::WorkspaceModelArrived),
            Subscription::run_with(
                UiActivationSource(self.activation_rx.clone()),
                ui_activation_stream,
            )
            .map(|activation| match activation.update {
                Some(request) => Message::UiUpdate(request),
                None => match activation.session {
                    Some(session) => Message::ActivateSession {
                        session,
                        token: activation.token,
                    },
                    None => Message::ActivateUi {
                        token: activation.token,
                    },
                },
            }),
            event::listen_with(|event, status, event_window| match event {
                iced::Event::ClipboardReadFailed => Some(Message::ClipboardReadFailed),
                // Only the keys `key_event` may act on: each one that
                // arrives rebuilds every window (`key_filter`).
                iced::Event::Keyboard(event) => {
                    let captured = matches!(status, event::Status::Captured);
                    key_filter::admit(&event, captured)
                        .then_some(Message::KeyEvent { event, captured })
                }
                iced::Event::Window(window::Event::KeyboardLayoutChanged(layout)) => {
                    Some(Message::KeyboardLayoutChanged(event_window, layout))
                }
                iced::Event::Window(window::Event::Rescaled(scale_factor)) => Some(
                    Message::WindowScaleFactorChanged(event_window, scale_factor),
                ),
                iced::Event::Window(window::Event::CloseRequested) => {
                    Some(Message::WindowCloseRequested(event_window))
                }
                iced::Event::Window(window::Event::Closed) => {
                    Some(Message::WindowClosed(event_window))
                }
                iced::Event::Window(window::Event::Focused) => Some(Message::RefreshUi(
                    refresh_ui::Action::Focused(event_window, true),
                )),
                iced::Event::Window(window::Event::Unfocused) => Some(Message::RefreshUi(
                    refresh_ui::Action::Focused(event_window, false),
                )),
                iced::Event::Window(window::Event::Occluded(occluded)) => Some(Message::RefreshUi(
                    refresh_ui::Action::Occluded(event_window, occluded),
                )),
                iced::Event::Window(event) => window_geometry_message(&event, event_window),
                event @ iced::Event::PlatformSpecific(_) => {
                    window_edge_message(&event, event_window)
                }
                _ => None,
            }),
        ];
        subscriptions.extend(self.device_health_subscription());
        subscriptions.extend(part!("device mirrors", self.device_mirror_subscription()));
        if let Some(session) = &self.session {
            subscriptions.push(
                Subscription::run_with(
                    SessionHealthSource(session.health_receiver()),
                    session_health_stream,
                )
                .map(Message::SessionSaveHealthChanged),
            );
        }
        subscriptions.push(
            Subscription::run_with(
                LspEventSource(self.lsp.events(), self.lsp.generation()),
                lsp_event_stream,
            )
            .map(Message::Lsp),
        );
        subscriptions.extend(
            self.cards
                .iter()
                .filter_map(|(&card, runtime)| match runtime {
                    CardRuntime::Repository(runtime) => {
                        Some(runtime.document_subscription(card).map(Message::Repository))
                    }
                    _ => None,
                }),
        );
        subscriptions.push(Subscription::run_with(
            (self.settings_path.clone(), self.settings_ack_generation),
            |(path, generation)| {
                use cosmic::iced::futures::StreamExt;
                let generation = *generation;
                settings_ui::shared_preferences_stream(path.clone()).map(move |settings| {
                    Message::SharedPreferencesObserved {
                        generation,
                        settings: Box::new(settings),
                    }
                })
            },
        ));
        subscriptions.extend(operation_subscriptions);
        subscriptions.push(self.phone_subscription());
        if let Some(window) = self.core.main_window_id()
            && (self.workspace.is_animating() || self.pane_inspectors.is_animating())
        {
            subscriptions.push(workspace_widget::animation_frames(window, Message::Frame));
        }
        #[cfg(target_os = "linux")]
        for (&card, runtime) in &self.cards {
            if let CardRuntime::Browser(browser) = runtime {
                subscriptions.push(
                    browser
                        .handle
                        .subscription()
                        .with((card, browser.profile.clone()))
                        .map(|((card, profile), event)| Message::BrowserEvent {
                            card,
                            profile,
                            event,
                        }),
                );
            }
        }
        Subscription::batch(subscriptions)
    }

    fn dialog(&self) -> Option<Element<'_, Message>> {
        #[cfg(target_os = "linux")]
        return self.window_dialog();
        #[cfg(not(target_os = "linux"))]
        self.modal_view()
    }

    /// The application opens no window but its main one, which stops being
    /// the main window only when the exit closes it. libcosmic's default
    /// panics, and iced may still draw the window before it removes it.
    fn view_window(&self, _id: window::Id) -> Element<'_, Message> {
        widget::Space::new().into()
    }

    fn view(&self) -> Element<'_, Message> {
        let _trace = crate::ui_trace::scope(crate::ui_trace::Phase::View);
        // Formulas are rasterized a texel to a device pixel of this window.
        cagents_ui_transcript::chat_ui::math::set_pixel_scale(effective_surface_scale(
            self.window_scale_factor,
            self.settings.ui_scale,
        ));
        let sidebar_mode = self.projects_sidebar_mode();
        let sidebar_part = crate::ui_trace::part(crate::ui_trace::Phase::View, "sidebar");
        let sidebar = sidebar::view_in_window(
            &self.sidebar_model,
            &self.sidebar_state,
            sidebar_mode,
            self.settings.sidebar_width,
            self.modal_is_open(),
            &self.settings.keyboard_shortcuts,
            sidebar::WindowCorner {
                rounded: !self.window_corners_sharp(),
                controls: self.window_controls(),
            },
        )
        .map(Message::Sidebar);
        drop(sidebar_part);
        let sidebar = crate::ui_trace::region("sidebar", sidebar);
        let workspace_part = crate::ui_trace::part(crate::ui_trace::Phase::View, "workspace");

        // The focused card's own name and path are the card header's job, and
        // the window's header bar already carries the name; see
        // `sync_window_title`.
        // A pane out of sight while its close is decided is not one the
        // reader has: hiding the last one shows the empty workspace.
        let has_multiple_panes = self.workspace.shown().nth(1).is_some();

        let workspace: Element<'_, Message> = if self.slots_shown()
            && self.workspace.shown().next().is_none()
        {
            self.slots_empty_view()
        } else if self.workspace.shown().next().is_none() {
            let directory = self
                .terminal_directory()
                .unwrap_or_else(|| STARTING_DIRECTORY.clone());
            let scoped = self.active_workspace.is_some() || self.durable.active_channel.is_some();
            let scope_name = self
                .durable
                .active_channel
                .and_then(|id| {
                    self.durable
                        .channels
                        .iter()
                        .find(|channel| channel.id == id)
                        .map(|channel| channel.title.clone())
                })
                .or_else(|| {
                    directory
                        .file_name()
                        .map(|name| name.to_string_lossy().into_owned())
                })
                .unwrap_or_else(|| "Workspace".into());
            let quick = |glyph, label: crate::interaction::TipBody<'static>, id, message| {
                Element::from(
                    crate::ui_controls::icon_button(glyph, label)
                        .on_press(message)
                        .id(widget::Id::new(id)),
                )
            };
            let mut actions: Vec<Element<'_, Message>> = vec![
                crate::interaction::tooltip(
                    crate::ui_controls::button::primary("New conversation")
                        .icon(Icon::Chat)
                        .on_press(Message::ChromeUi(chrome_ui::Action::Launch(
                            chrome_ui::NewTab::Thread,
                        ))),
                    workspace_widget::shortcut_tooltip(
                        workspace_widget::GlobalShortcut::NewThread,
                        &self.settings.keyboard_shortcuts,
                    ),
                ),
                quick(
                    Icon::History,
                    "Resume conversation".into(),
                    "empty.resume-conversation",
                    Message::ResumeConversation(resume_ui::Action::Open),
                ),
                quick(
                    Icon::Terminal,
                    workspace_widget::shortcut_tooltip(
                        workspace_widget::GlobalShortcut::NewTerminal,
                        &self.settings.keyboard_shortcuts,
                    )
                    .into(),
                    "empty.new-terminal",
                    Message::NewTerminal,
                ),
            ];
            // An editor needs a worktree to open on; without one the
            // workspace offers only what can start anywhere.
            if self.editor_worktree().is_some() {
                actions.push(quick(
                    Icon::TextFile,
                    workspace_widget::shortcut_tooltip(
                        workspace_widget::GlobalShortcut::NewEditor,
                        &self.settings.keyboard_shortcuts,
                    )
                    .into(),
                    "empty.new-editor",
                    Message::NewEditor,
                ));
            }
            actions.extend([
                quick(
                    Icon::Browser,
                    if cfg!(target_os = "linux") {
                        "New browser"
                    } else {
                        "Open in system browser"
                    }
                    .into(),
                    "empty.new-browser",
                    Message::NewBrowser,
                ),
                quick(
                    Icon::Avatar,
                    "Agent accounts".into(),
                    "empty.accounts",
                    Message::AccountUi(account_ui::Action::OpenPane),
                ),
            ]);
            if !scoped {
                actions.pop();
            }
            let primary = actions.remove(0);
            let actions = widget::column::with_children(vec![
                primary,
                widget::row::with_children(actions)
                    .align_y(Alignment::Center)
                    .spacing(space::S)
                    .into(),
            ])
            .spacing(space::M);
            let mut content: Vec<Element<'_, Message>> = vec![
                crate::ui_controls::passive_icon(Icon::Chat, 32),
                design::display(if scoped {
                    scope_name
                } else {
                    "Workspace".into()
                })
                .into(),
                crate::interaction::tooltip(
                    crate::ui_controls::FadeText::caption(display_path(&directory).into_owned())
                        .edge(crate::ui_controls::FadeEdge::Start)
                        .width(Length::Fill),
                    directory.display().to_string(),
                ),
                actions.into(),
            ];
            if let Some(note) = self.no_chat_provider_note() {
                content.push(design::caption(note).into());
            }
            if !scoped {
                content.push(
                    // The providers whose accounts the Accounts pane shows.
                    widget::row::with_children(
                        crate::agent::Provider::ALL
                            .into_iter()
                            .filter(|provider| {
                                crate::account::Account::REPORTED.contains(provider)
                                    && self.account_ui.uses(*provider)
                            })
                            .map(|provider| {
                                let status = self.account_ui.provider_status(provider);
                                let control = crate::ui_controls::icon_button(
                                    crate::ui_controls::provider_icon(provider),
                                    format!("{} · {status} · Manage accounts", provider.label()),
                                )
                                .on_press(Message::AccountUi(account_ui::Action::OpenPane));
                                Element::from(if status == "Account available" {
                                    control.tone(design::Tone::Themed(design::success_color))
                                } else {
                                    control
                                })
                            })
                            .collect::<Vec<_>>(),
                    )
                    .spacing(space::M)
                    .into(),
                );
            }
            let surface =
                widget::container(widget::column::with_children(content).spacing(space::L))
                    .padding(space::XL)
                    .width(Length::Fill)
                    .max_width(440);
            widget::container(surface)
                .center(Length::Fill)
                .padding(space::XL)
                .into()
        } else {
            let pane_env = self.global_pane_env(has_multiple_panes);
            workspace_widget::view(
                &self.workspace,
                &self.settings.keyboard_shortcuts,
                self.focused_pane(),
                self.settings.focus_follows_mouse,
                &self.input_trace,
                self.workspace.viewport_width(),
                self.workspace_scroll_id.clone(),
                move |context| self.workspace_card_element(context.id, context.focused, &pane_env),
                // `sync_chrome` keeps an entry for every durable card the
                // strip holds, so the fallback is only reachable for a card
                // the workspace holds but the durable model does not.
                |id| {
                    self.card_chrome.get(&id).map_or_else(
                        || workspace_widget::card_widget_id(id),
                        |chrome| chrome.container_id.clone(),
                    )
                },
                workspace_widget::Events {
                    viewport: {
                        let generation = self.workspace_view_generation;
                        move |event| Message::Viewport { generation, event }
                    },
                    reads_on_scroll: |id| self.reads_on_scroll(id),
                    rests_on: self.rest_wanted(),
                    withheld: self.withheld_shortcuts(),
                },
            )
        };

        // The strip keeps its scrollbars and trailing controls out of the
        // window's resize border, as the rightmost surface.
        let workspace: Element<'_, Message> = widget::container(workspace)
            .padding(Padding::ZERO.right(self.trailing_edge_inset()))
            .width(Length::Fill)
            .height(Length::Fill)
            .into();
        // The notice about the shown channel's removed worktree heads the
        // panes it concerns, as does a request for scheduled work in the
        // shown project whose conversation no pane holds. Always present, as
        // the bars below are, so their coming and going does not shift the
        // strip's widget state.
        let workspace: Element<'_, Message> = widget::column::with_children(vec![
            self.missing_checkout_banner(),
            self.automation_request_notice(),
            workspace,
        ])
        .width(Length::Fill)
        .height(Length::Fill)
        .into();
        drop(workspace_part);
        let workspace = crate::ui_trace::region("workspace", workspace);
        let chrome_part = crate::ui_trace::part(crate::ui_trace::Phase::View, "chrome");
        let main_content = self.workspace_chrome(workspace);
        drop(chrome_part);
        let bars_part = crate::ui_trace::part(crate::ui_trace::Phase::View, "bars and overlays");
        let surface: Element<'_, Message> = widget::row::with_children(vec![sidebar, main_content])
            .width(Length::Fill)
            .height(Length::Fill)
            .into();
        // The bar comes and goes, but the tree around the workspace must not:
        // iced matches widget state by position, so wrapping the surface only
        // while the bar shows would reset every scroll offset and focus in it.
        let bar = self
            .status_bar()
            .unwrap_or_else(|| iced::widget::Space::new().height(Length::Shrink).into());
        let surface: Element<'_, Message> = widget::column::with_children(vec![
            surface,
            self.operation_recovery
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .view()
                .map(Message::OperationRecovery),
            self.daemon_health_banner(),
            self.device_switch_banner(),
            self.update_resume_banner(),
            self.pane_follow_banner(),
            self.dictation_banner(),
            self.gesture_notice_banner(),
            bar,
        ])
        .width(Length::Fill)
        .height(Length::Fill)
        .into();
        // Where they are surfaces of their own, the window only lays out the
        // palette's or rename's place.
        #[cfg(target_os = "linux")]
        let overlay_place = self.window_overlay_anchor();
        #[cfg(not(target_os = "linux"))]
        let overlay_place = None;
        // The workspace switcher places itself, over a scrim of its own.
        // A press anywhere beyond the palette only closes it, as in VS Code
        // or Zed; drawn as a surface of its own, every press the window
        // sees is beyond it.
        // While a dialog is up, presses go on to it, and the palette keeps
        // its state for when it goes.
        let click_away = self.palette.is_open().then(|| {
            (!self.modal_is_open()).then_some(Message::Palette(palette_ui::Action::Dismiss))
        });
        let switcher = overlay_place
            .or_else(|| self.palette_surface().map(crate::interaction::opaque))
            .or_else(|| self.pane_rename_surface())
            .map(|surface| {
                let placed = widget::container(surface)
                    .align_x(Alignment::Center)
                    .padding(2.0 * design::HEADER_HEIGHT)
                    .width(Length::Fill);
                match click_away {
                    Some(dismiss) => crate::interaction::click_away(placed, dismiss),
                    None => placed.into(),
                }
            })
            .or_else(|| {
                #[cfg(target_os = "linux")]
                return self.window_switcher();
                #[cfg(not(target_os = "linux"))]
                self.workspace_switcher()
            })
            .unwrap_or_else(|| iced::widget::Space::new().into());
        // The keyboard stays with the palette or a rename, wherever it is
        // drawn: a press beneath it gives no control there the focus.
        let surface =
            crate::interaction::focus_holding_layer(surface, switcher, self.window_overlay_open());
        drop(bars_part);
        let surface = crate::interaction::drive_animation(
            surface,
            self.workspace.is_animating() || self.pane_inspectors.is_animating(),
        );
        let surface = crate::input_trace::observe(surface, &self.input_trace);
        let surface = crate::file_drop::surface(surface, self.core.scale_factor());
        let surface = crate::reorder::channel_scope(
            surface,
            widget::Id::new("workspace.tabs"),
            self.workspace_view_generation,
            !self.workspace_inputs_blocked(),
            |card, channel| {
                self.workspace.order().any(|id| id == card)
                    && self.can_move_pane_to_channel(card, channel)
            },
            |card, channel| Message::PaneDropToChannel {
                generation: self.workspace_view_generation,
                card,
                channel,
            },
        );
        // Every press in the window, so that a popover dismissed by a press
        // its own surface never saw, such as on its toggle, still knows
        // whether the reader is on the keyboard: see `return_focus`.
        let surface = crate::interaction::window_input(
            crate::ui_trace::root(surface),
            self.core.keyboard_nav() && !self.modal_is_open(),
        );
        #[cfg(feature = "latency-harness")]
        return latency_ui::instrument(
            surface,
            (self.latency_focus == self.workspace.focused())
                .then(|| self.latency.pending_generation())
                .flatten(),
            self.latency_fixture.is_some() && !self.latency_fixture_started,
        );
        #[cfg(not(feature = "latency-harness"))]
        surface
    }

    fn update(&mut self, message: Message) -> Task<Message> {
        let _trace = crate::ui_trace::update(&message);
        let key_arrived = matches!(message, Message::KeyEvent { .. });
        // Against the interest the filter read: what the last update
        // published.
        #[cfg(any(test, feature = "development"))]
        if key_arrived {
            key_filter::hold(self.key_filtered(&message));
        }
        // Include dispatch and the shared projection tail. The trace is opt-in;
        // an ordinary update does not read the clock or allocate.
        let _capture_parent = SnapshotCaptureParent::enter(&message);
        let timer_update = matches!(&message, Message::ReplicaCaptureDue(_));
        let _workspace_timing = ((observes_workspace_model(&message) || timer_update)
            && tracing::enabled!(target: "cagents::workspace_pipeline", tracing::Level::DEBUG))
        .then(|| {
            WorkspaceUpdateTiming(
                std::time::Instant::now(),
                if timer_update {
                    "replica_snapshot_timer"
                } else {
                    "ui_update"
                },
            )
        });
        #[cfg(any(test, feature = "development"))]
        let (_running, settled_projection) = self.settle_projection(&message);
        // The oracle checks the combined result once, after every dispatched
        // handler has contributed to the projection this update owes.
        #[cfg(any(test, feature = "development"))]
        let oracle_message = projection_oracle::enabled().then(|| crate::ui_trace::label(&message));
        #[cfg(not(any(test, feature = "development")))]
        let settled_projection = Task::none();
        let notice_control = self.notice_control_severity();
        self.reconcile_terminal_review_owner();
        self.cancel_stale_pr_creations();
        if let Some(notice) = crate::diagnostics::take_notice() {
            self.notices.record(TransientNotice::warning(notice));
        }
        // An update can run inside another's admission, before that one's
        // handler: its postlude answers only for its own messages.
        let enclosing_scope_changed = std::mem::take(&mut self.attention_scope_changed);
        let channel_cleanup_paused =
            self.update_prepared || self.workspace.pending_close().is_some();
        let moves_only_camera = matches!(
            &message,
            Message::Frame(_)
                | Message::Viewport {
                    event: WorkspaceViewportEvent::Scrolled(_) | WorkspaceViewportEvent::Resized(_),
                    ..
                }
        );
        self.dispatching += 1;
        let task = self.dispatch_message(message);
        self.dispatching -= 1;
        // Whatever the update did to the strip, once every handler it ran
        // has finished, the workspace's slots follow it, and the strip
        // follows the mode. Scrolling and frames change neither.
        let task = match (self.dispatching == 0 && !moves_only_camera)
            .then(|| self.reconcile_slots())
            .flatten()
        {
            Some(slots) => {
                self.owe_projection(OwedProjection::full());
                Task::batch([task, slots])
            }
            None => task,
        };
        // Once every handler has placed its panes, as for the slots. A frame
        // or a scroll moves no pane to another device.
        let task = match (self.dispatching == 0 && !moves_only_camera)
            .then(|| self.reconcile_chat_file_devices())
            .flatten()
        {
            Some(refresh) => Task::batch([task, refresh]),
            None => task,
        };
        // Before the chrome popup's surface follows what is open.
        self.reconcile_account_popover();
        #[cfg(target_os = "linux")]
        let task = self.reconcile_browser_menu(task);
        #[cfg(target_os = "linux")]
        let task = self.reconcile_chrome_popup(task);
        #[cfg(target_os = "linux")]
        let task = self.reconcile_chrome_tip(task);
        self.reconcile_phone_popover();
        let task = self.resume_deferred_update_review(task);
        let task = self.finish_update(
            task,
            UpdateEntry {
                channel_cleanup_paused,
                notice_control,
                timed: _workspace_timing.is_some(),
                settled_projection,
                #[cfg(any(test, feature = "development"))]
                oracle_message,
            },
        );
        let task = if self
            .window_close_save
            .as_ref()
            .is_some_and(|save| save.ready)
        {
            let close = self.finish_window_close_save();
            // Finishing the save can close the window or open a newly
            // required confirmation. Publish the resulting attention state.
            let visibility = self.sync_visible_attention();
            self.sync_notification_presence();
            Task::batch([task, close, visibility])
        } else {
            task
        };
        self.cancel_stale_terminal_transfers();
        // After every handler has placed its panes, as for the slots.
        let task = match (self.dispatching == 0)
            .then(|| self.catch_up_panes_shown_again())
            .flatten()
        {
            Some(catch_up) => Task::batch([task, catch_up]),
            None => task,
        };
        self.sync_refresh_reconciliation_deadline();
        self.attention_scope_changed = enclosing_scope_changed;
        key_filter::publish(self.key_interest());
        if key_arrived {
            // After the publish, so the filter reads this key's effect.
            key_filter::received();
        }
        task
    }
}

impl Drop for Cagents {
    fn drop(&mut self) {
        self.latency.abandon_pending();
        // A verified exit already saved the workspace. Keep the last-chance
        // save for forced exits and any work that changed during teardown.
        if self
            .verified_exit_snapshot
            .take()
            .is_none_or(|(revision, verified)| {
                if revision != self.replica_capture.generation {
                    return true;
                }
                self.snapshot_workspace_scope();
                self.persistent_workspace() != verified
            })
        {
            self.persist();
        }
        self.fold_settings_drafts();
        if let Err(error) = self.save_settings_now() {
            crate::diagnostics::record(crate::diagnostics::Event::SettingsFailed {
                category: crate::diagnostics::Failure::Unknown,
            });
            tracing::error!(%error, "failed to persist settings");
        }
        if let Some(session) = &mut self.session {
            session.shutdown();
        }
        self.pull_request_memory.flush();
        // Reached without the exit path having run - a panic, or a close this
        // application did not drive - so nothing has awaited the reap and the
        // runtime is going away regardless. `shutdown` alone would leave every
        // server merely asked to stop, with nobody left to insist.
        self.lsp.shutdown();
        self.lsp.kill_retired_now();

        // The exit path already released the parent before closing the
        // window. Otherwise the window is still open, and this must complete
        // before Rust drops `core` and, with it, the parent window.
        #[cfg(target_os = "linux")]
        self.release_browser_parent();
        for teardown in self.terminal_teardowns.drain(..) {
            let _ = teardown.join();
        }
    }
}

/// The window-close question's dismissal, and its discard when it offers one.
const TRANSIENT_CLOSE_CANCEL: &str = "dialog.transient-close.cancel";
const TRANSIENT_CLOSE_DISCARD: &str = "dialog.transient-close.discard";

fn dirty_close_control_id(card: CardId, control: DirtyCloseControl) -> widget::Id {
    let control = match control {
        DirtyCloseControl::Cancel => "cancel",
        DirtyCloseControl::Discard => "discard",
        DirtyCloseControl::Save => "save",
    };
    widget::Id::new(format!("dialog.dirty-close.{card}.{control}"))
}

/// The pull-request dialog's first field, focused when it opens.
fn pull_request_dialog_focus_id() -> widget::Id {
    widget::Id::new("dialog.pull-request.title")
}

#[cfg(target_os = "linux")]
struct BrowserStart<'a> {
    session: &'a BrowserSession,
    draft: Option<&'a Url>,
}

#[cfg(target_os = "linux")]
fn spawn_browser(
    start: BrowserStart<'_>,
    profile: Option<crate::browser::Profile>,
    driven: bool,
    visible: bool,
    scale_factor: f32,
    fallback: Option<Arc<dyn WaylandSubsurfaceFactory>>,
) -> Result<BrowserRuntime, String> {
    let BrowserStart { session, draft } = start;
    let restore = BrowserRestoreState {
        url: session.current_url.clone(),
        history: session.history.clone(),
        history_index: session.history_index,
        scroll_x: session.scroll_x,
        scroll_y: session.scroll_y,
        scale_factor: scale_factor.max(0.01),
        viewport: PhysicalViewport::new(1280, 800),
    };
    let driven = driven && profile.is_some();
    let agent = profile.clone().map(|profile| crate::browser::AgentPane {
        profile,
        browser: session.id,
        driven,
    });
    BrowserHandle::spawn(restore, agent, visible, fallback)
        .map(|handle| BrowserRuntime {
            profile,
            driven,
            agent_connected: false,
            downloads: browser_downloads::Downloads::default(),
            address_focused: false,
            address_error: false,
            cursor: None,
            handle,
            ime: None,
            lifecycle: if visible {
                BrowserLifecycle::Visible
            } else {
                BrowserLifecycle::Hibernated
            },
            address: draft.map_or_else(
                || BrowserAddress::location(&session.current_url),
                |draft| BrowserAddress::user_input(draft.to_string()),
            ),
            load_state: None,
            document: None,
        })
        .map_err(|error| error.to_string())
}

#[cfg(target_os = "linux")]
fn browser_command(
    cards: &HashMap<CardId, CardRuntime>,
    card: CardId,
    command: impl FnOnce(&BrowserHandle) -> Result<(), crate::browser::BrowserError>,
    status: &mut Option<TransientNotice>,
) -> Task<Message> {
    if let Some(CardRuntime::Browser(browser)) = cards.get(&card)
        && let Err(error) = command(&browser.handle)
    {
        tracing::warn!(?card, %error, "browser command failed");
        *status = Some(TransientNotice::error(
            "A browser operation failed".to_owned(),
        ));
    }
    Task::none()
}

fn close_focused_message(workspace: &Workspace) -> Option<Message> {
    workspace.focused().map(Message::CloseCard)
}

const fn effective_surface_scale(display_scale: f32, ui_scale: f32) -> f32 {
    display_scale * ui_scale
}

/// The opaque surface `workspace_card_view` lays under every pane.
fn pane_surface(theme: &cosmic::cosmic_theme::Theme) -> iced::Color {
    theme.bg_color().into()
}

/// The colors a terminal following the app theme is drawn with: the pane's
/// surface and the text the app draws on it, so the terminal is not a
/// different-colored hole in it.
fn terminal_pane_colors(theme: &cosmic::cosmic_theme::Theme) -> crate::terminal::PaneColors {
    let color = |color: iced::Color| {
        let [r, g, b, _] = color.into_rgba8();
        crate::terminal::ThemeColor::from_rgb(r, g, b)
    };
    crate::terminal::PaneColors {
        background: color(pane_surface(theme)),
        foreground: color(theme.on_bg_color().into()),
    }
}

fn unix_millis() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis()
        .try_into()
        .unwrap_or(i64::MAX)
}

/// [`unix_millis`] as the daemon and GitHub reads date themselves.
fn unix_ms() -> u64 {
    u64::try_from(unix_millis()).unwrap_or(0)
}

/// Whether two absolute paths name the same file. A repository descriptor
/// keeps the path its pane was opened with, and a file link's need not be
/// canonical. Only a candidate already sharing the file name reaches the
/// filesystem, so routing a click stays cheap.
fn same_file(candidate: &Path, target: &Path) -> bool {
    candidate == target
        || (candidate.file_name() == target.file_name()
            && candidate
                .canonicalize()
                .ok()
                .zip(target.canonicalize().ok())
                .is_some_and(|(candidate, target)| candidate == target))
}

#[cfg(test)]
use crate::repository::CommitOutcome;
#[cfg(test)]
mod tests;
