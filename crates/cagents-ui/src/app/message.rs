//! Top-level UI `Message` enum and `SourceControlRead` payload.

use super::*;

#[derive(Debug, Clone)]
pub enum Message {
    MarkdownFencesReady,
    /// Formulas in conversations or previews have been rasterized, which
    /// drawing them again shows.
    FormulasDrawn,
    /// Of this window and the programs before and after this one.
    Succession(succession::Event),
    Device(device_ui::Action),
    DeviceUpdate(device_update_ui::Action),
    Phone(phone_ui::Action),
    Start(start_ui::Action),
    QuickChat(chat_ui::composer_box::BoxAction),
    SelectionChat(chat_ui::selection_box::BoxAction),
    ReviewFilePanelToggle {
        card: CardId,
        collapsed: bool,
    },
    /// A diff pane's header steps to the file after (`forward`) or before
    /// its own among the changes it belongs to.
    ReviewStepFile {
        card: CardId,
        forward: bool,
    },
    /// A diff pane's header stages or unstages its file and goes on to the
    /// next one.
    ReviewFinishFile {
        card: CardId,
    },
    ReviewFilePanelResize {
        card: CardId,
        width: f32,
    },
    ReviewFilePanelResizeFinished,
    Palette(palette_ui::Action),
    ResumeConversation(resume_ui::Action),
    RunCommand(workspace_widget::GlobalShortcut),
    /// A worktree snapshot for the source-control panel.
    ///
    /// `key` is the binding the request was made against. The panel rebinds
    /// whenever the focused card names a different worktree, so a result whose
    /// key is no longer the bound one is a read of a tree nobody is looking at
    /// and is dropped rather than rendered.
    SourceControlLoaded {
        key: ActiveWorktreeKey,
        request: u64,
        result: Result<SourceControlRead, String>,
    },
    DirectoryFilesLoaded {
        key: ActiveWorktreeKey,
        request: u64,
        /// The panel the read built, or `None` when it found the folder as
        /// the panel already shows it.
        result: Result<Option<Box<SourceControlModel>>, String>,
    },
    /// A worktree snapshot for an open secondary inspector whose worktree
    /// differs from the window's primary bound worktree.
    SecondarySourceControlLoaded {
        key: ActiveWorktreeKey,
        request: u64,
        result: Result<SourceControlRead, String>,
    },
    SecondaryDirectoryFilesLoaded {
        key: ActiveWorktreeKey,
        request: u64,
        result: Result<Option<Box<SourceControlModel>>, String>,
    },
    /// One page of the bound worktree's history.
    SourceControlHistory {
        generation: u64,
        key: ActiveWorktreeKey,
        page: u32,
        head: crate::repository::Oid,
        result: Result<Vec<CommitSummary>, String>,
    },
    /// A finished stage, unstage, discard, commit, or push.
    ///
    /// `report` is `None` when the mutation did everything it was asked to do.
    /// Every outcome triggers a re-snapshot rather than an optimistic edit:
    /// the only authority on what the index holds is Git.
    SourceControlMutated {
        key: ActiveWorktreeKey,
        operation: uuid::Uuid,
        report: Option<sidebar::MutationReport>,
        /// A commit that succeeded clears the message input; one that did not
        /// must keep it, because the text is the user's work.
        committed: bool,
    },
    /// A commit, push or sequence step has kept the user waiting.
    SourceControlMutationSlow {
        key: ActiveWorktreeKey,
        operation: uuid::Uuid,
    },
    /// A discard finished, and `undo` names what it kept, or how to find that
    /// when its answer was lost.
    SourceControlDiscarded {
        key: ActiveWorktreeKey,
        operation: uuid::Uuid,
        report: Option<sidebar::MutationReport>,
        undo: Result<
            Option<crate::repository::SavedDiscard>,
            Box<source_control_binding::LostDiscard>,
        >,
    },
    /// What the worktree still keeps, to look for the `lost` discards in.
    LostDiscardsRead {
        key: ActiveWorktreeKey,
        lost: Vec<source_control_binding::LostDiscard>,
        result: Result<Vec<crate::repository::SavedDiscard>, String>,
    },
    /// What discards from before this window kept.
    KeptDiscardsRead {
        key: ActiveWorktreeKey,
        result: Result<crate::repository::KeptDiscards, String>,
    },
    /// Undoing the discard `recovery` names finished.
    SourceControlDiscardUndone {
        key: ActiveWorktreeKey,
        operation: uuid::Uuid,
        recovery: String,
        outcome: Result<Box<crate::repository::Discarded>, String>,
    },
    /// Aborting an in-progress operation finished, with the pre-abort snapshot
    /// when the abort ran.
    SourceControlAborted {
        key: ActiveWorktreeKey,
        operation: uuid::Uuid,
        kind: crate::repository::OperationKind,
        report: Option<sidebar::MutationReport>,
        snapshot: Option<crate::worktree_content::Snapshot>,
        restorable_files: u32,
        conflicted: Vec<crate::repository::RepoPath>,
    },
    /// Restores the uncommitted changes saved in the pre-abort snapshot named
    /// by this notice offer.
    RestoreAbortSnapshot(uuid::Uuid),
    /// Restoring a pre-abort snapshot finished.
    AbortSnapshotRestored {
        offer: uuid::Uuid,
        operation: uuid::Uuid,
        data: Box<source_control_binding::AbortRestoreOffer>,
        result: Result<crate::repository::MutationOutcome, String>,
    },
    /// A stage Git was not asked to run, because conflicted paths in it still
    /// hold conflict markers. The mutation ends as if it reported nothing,
    /// and the user is asked whether to mark them resolved regardless.
    StageNeedsConfirmation {
        key: ActiveWorktreeKey,
        operation: uuid::Uuid,
        selection: Vec<PathSelection>,
        paths: Vec<RepoPath>,
    },
    NewTerminal,
    /// Opens an editor pane on the worktree the sidebar shows.
    NewEditor,
    TerminalFailure(terminal_failure::Action),
    TerminalSave(terminal_save::Action),
    TerminalIdsReserved(crate::device::DeviceKey, Vec<TerminalId>),
    SavedTerminal(saved_terminal::Action),
    TerminalStarted {
        card: CardId,
        intent: TerminalStartIntent,
        terminal: TerminalId,
        result: Result<Box<StartedTerminal>, String>,
    },
    /// Automatic recovery proved this terminal already closed on this boot, so
    /// the pane offers relaunch with its saved transcript instead of spawning.
    TerminalAlreadyClosed {
        card: CardId,
        terminal: TerminalId,
        directory: saved_terminal::Directory,
    },
    /// The final screen of a restored ended terminal, or `None` when the
    /// daemon no longer holds one.
    RetainedTerminalAttached {
        card: CardId,
        terminal: TerminalId,
        result: Result<Option<TerminalSurface>, terminal_end_ui::NoRetainedOutput>,
    },
    /// A card whose final screen could not be had may ask for it again.
    RetainedOutputDue(CardId),
    /// A terminal's program finished a moment ago, and what still used the
    /// terminal then has had time to end too.
    TerminalProgramExited {
        card: CardId,
        worker: Option<uuid::Uuid>,
    },
    /// A background restore either attached a terminal or checked that its
    /// saved recipe is available to relaunch when someone opens the card.
    RestoredAgentAttached {
        card: CardId,
        terminal: TerminalId,
        result: Result<RestoredAgentAttachment, String>,
    },
    /// An attach-only rejoin of a terminal that lost its connection was
    /// answered (see `terminal_rejoin`).
    TerminalRejoined {
        card: CardId,
        terminal: TerminalId,
        result: Result<Box<StartedTerminal>, terminal_rejoin::Refused>,
    },
    /// The timer armed for this instant to look again for terminals that
    /// could not reach their daemon fired (see `terminal_rejoin`).
    TerminalRejoinDue(Instant),
    /// The reader asked a lost terminal's pane to look again now.
    TerminalRejoinNow(CardId),
    TerminalHandoffsCommitted {
        result: Result<Vec<(TerminalId, Result<(), String>)>, String>,
    },
    /// A terminal another client just created.
    HostedTerminalsObserved(Vec<crate::terminal::ipc::TerminalDescriptor>),
    /// The daemon's full inventory after the observer connects.
    HostedTerminalSnapshot(Vec<crate::terminal::ipc::TerminalDescriptor>),
    HostedTerminalLineageObserved {
        query: uuid::Uuid,
        result: Result<Vec<crate::terminal::ipc::TerminalDescriptor>, String>,
    },
    TerminalWake {
        card: CardId,
        generation: u64,
    },
    /// A command for `card`'s terminal that it refused before it took effect.
    TerminalError {
        card: CardId,
        request: terminal_notices::TerminalRequest,
        error: crate::terminal::TerminalSendError,
    },
    /// Files or text dropped on a terminal pane.
    TerminalDropped {
        card: CardId,
        payload: crate::file_drop::Payload,
        input: cagents_terminal_client::PendingInput,
    },
    OpenRepository,
    /// The folder Open project folder chose; `None` when the dialog was dismissed.
    RepositorySelected(Result<Option<PathBuf>, String>),
    RepositoryLocationResolved {
        project_id: ProjectId,
        result: Result<repository_loaded::PickedRepository, repository_load::RepositoryLoadError>,
    },
    DeviceProjectLoaded {
        project_id: ProjectId,
        generation: u64,
        result: Result<crate::device_service::Navigation, crate::device_service::ReadFailure>,
    },
    /// Enters the device project still waiting to be entered, once the
    /// dialog or save that held its entry back is gone.
    EnterDeviceProject,
    /// What a device's gh read of a project's GitHub came to.
    DeviceGitHubRead {
        project_id: ProjectId,
        result: Result<crate::repository::GitHubRead, crate::device_service::ReaderError>,
    },
    /// The changes and commits a device's checkouts of a project hold.
    DeviceStatusesRead {
        project_id: ProjectId,
        result: Result<Vec<(PathBuf, StatusSnapshot)>, String>,
    },
    /// Typing in the sidebar's search paused, so the device's checkouts it
    /// found can be read.
    DeviceStatusesSearchSettled,
    /// The GitHub repository an opening project's remotes name, ahead of
    /// what gh says of it.
    RepositoryIdentified {
        project_id: ProjectId,
        repository: crate::github::GitHubRepoKey,
    },
    RepositoryLoaded {
        open_cards: bool,
        project_id: ProjectId,
        generation: u64,
        result: Result<Box<LoadedRepository>, repository_load::RepositoryLoadError>,
    },
    PassiveWorktreeOwners(Box<worktree_ui::PassiveWorktreeOwners>),
    InitialWorktreeProtection {
        request: u64,
        read: Arc<std::sync::Mutex<Option<crate::worktree_cleanup::InitialWindowProtection>>>,
    },
    AttachedWorktreePrsResolved {
        project_id: ProjectId,
        generation: u64,
        worktrees: Vec<(WorktreeRecord, Option<StatusSnapshot>)>,
        recent: Vec<crate::github::PullRequest>,
        archived: Vec<ArchivedWorktreePr>,
        expected: HashMap<crate::model::WorktreeId, Option<SidebarPullRequest>>,
    },
    /// One shared sidebar model update, from the daemon observer or publisher.
    WorkspaceModelObserved(Box<workspace_model_sync::ModelUpdate>),
    /// The first of the shared model updates waiting for the window. The
    /// update takes the rest from the observer's channel, applies them in
    /// order and reconciles once; see [`Cagents::apply_workspace_model_updates_for_update`].
    WorkspaceModelArrived(ingress::Arrival<workspace_model_sync::ModelUpdate>),
    Repository(RepositoryAction),
    OperationRecovery(crate::operation_recovery::Action),
    ResolvedDiffBasis {
        card: CardId,
        basis: DiffBasis,
    },
    Sidebar(SidebarAction),
    /// A source-control or files action triggered from `CardId`'s inspector,
    /// carrying the originating pane so editor panes open beside it and widget
    /// focus targets its own scoped controls.
    InspectorSidebar(CardId, SidebarAction),
    /// Folds the Attention list's In progress section, once a probe of the
    /// drawn rows has said whether one of them had keyboard focus.
    FoldInProgress {
        refocus: bool,
    },
    /// The person chose this pane: its tab, its row, a command or a link
    /// to it. See [`Cagents::placement_anchor`].
    FocusCard(CardId),
    /// A pane's own widget took the keyboard, which a hover handoff does
    /// too, so this focuses the pane without choosing it.
    PaneWidgetFocused(CardId),
    /// A field outside the strip kept the keyboard when the pointer entered
    /// this pane.
    HoverKeyboardHeldOutside(CardId),
    /// The window answered Tab itself, moving the keyboard on from where a
    /// click left it. The runtime reports every other Tab: see
    /// [`cosmic::Application::on_focus_step`].
    FocusStepped,
    AcknowledgeVisiblePane {
        card: CardId,
        epoch: u64,
    },
    MovePaneToChannel {
        card: CardId,
        channel: crate::model::ChannelId,
    },
    /// Shows a pane moved to another project's channel in a new channel of
    /// the project it works in (#6630).
    MovePaneBack {
        card: CardId,
        project: ProjectId,
    },
    PaneDropToChannel {
        generation: u64,
        card: CardId,
        channel: crate::model::ChannelId,
    },
    TerminalReviewMode {
        card: CardId,
        terminal: crate::model::TerminalId,
        active: bool,
    },
    ResizeCard {
        card: CardId,
        width: f32,
    },
    ResizeCardFinished(CardId),
    CyclePaneWidth,
    /// Gives the panes equal widths, as many side by side as fit.
    FitPanes,
    /// Closes the pane's tab: a chat with something still going carries on
    /// without one, and anything else ends.
    CloseCard(CardId),
    /// Ends the pane, asking first when that stops its work.
    EndCard(CardId),
    CloseCardUnasked(CardId),
    Slots(slots::Action),
    WindowCloseRequested(window::Id),
    WindowCloseSaved {
        attempt: u64,
        result: Result<(), String>,
    },
    /// Closes this window cleanly and opens a fresh one through the launcher,
    /// leaving the background service and its chats and terminals running.
    ReopenWindow,
    TerminationRequested,
    CancelTransientWorkClose,
    /// Closes the window whose panes and drafts couldn't be saved.
    CloseWithoutSaving,
    ReturnToAutomationBeforeClose,
    DiscardAutomationAndClose(u64),
    ReturnToCommandBeforeClose,
    DiscardCommandAndClose(u64),
    ReturnToFeedbackBeforeClose,
    DiscardFeedbackAndClose(u64),
    /// Closes without the comments written on issues and not posted.
    DiscardIssueCommentsAndClose(u64),
    DiscardUnsentChangesAndClose(u64),
    /// iced has removed a window, and winit has queued its destruction.
    WindowClosed(window::Id),
    /// What a read of the settings file found wrong with it, ahead of the
    /// settings it holds.
    SettingsFileChecked {
        generation: u64,
        problem: Option<settings::FileProblem>,
    },
    /// The settings file was copied so that a reset may replace it.
    SettingsCopyKept(Result<Option<PathBuf>, String>),
    /// The settings file exists and can be opened.
    SettingsFileReady(Result<PathBuf, String>),
    SharedPreferencesObserved {
        generation: u64,
        settings: Box<AppSettings>,
    },
    SettingsSaved {
        generation: u64,
        result: Result<SettingsSaved, String>,
    },
    StartupWindowOpened(window::Id),
    /// The traffic lights' extent in points, or `None` if AppKit drew none.
    #[cfg(target_os = "macos")]
    WindowControlsMeasured(Option<sidebar::WindowControls>),
    /// AppKit asked the application to terminate and routed the request here.
    #[cfg(target_os = "macos")]
    MacOsQuitRequested,
    StartupReported(Result<(), String>),
    VerifyStartupPanes,
    StartupStateInspected(startup_gate::Inspection),
    LateStartupStateInspected(Box<startup_gate::LateInspection>),
    StartupPanesSaved(Result<SettingsSaved, String>, Result<(), String>),
    UiUpdate(instance::UiUpdateRequest),
    #[cfg(target_os = "linux")]
    UiUpdateRechecked(
        instance::UiUpdateRequest,
        Result<SettingsSaved, String>,
        Result<(), String>,
    ),
    UiUpdateWatchdog(u64),
    UiUpdateFlushed {
        generation: u64,
        committing: bool,
        response: std::sync::mpsc::SyncSender<String>,
        saved: Result<SettingsSaved, String>,
        result: Result<(), String>,
    },
    CommitClose(CardId),
    ConfirmTerminalClose,
    CancelTerminalClose,
    ConfirmChatClose,
    CancelChatClose,
    /// Ticks or clears "Don't ask again" in the open question of this kind.
    DontAskAgain(settings::Confirmation, bool),
    /// What runs in the terminals a question closes together.
    TerminalsRunning {
        read: u64,
        running: Vec<crate::terminal::running::Running>,
    },
    TerminalCloseFinished {
        card: CardId,
        terminal: TerminalId,
        proof: HostSessionProof,
        generation: u64,
        outcome: Box<terminal_close::CloseOutcome>,
    },
    CompletedTerminalClosed {
        card: CardId,
        session: Box<TerminalSession>,
        /// The close may stop what the terminal still runs.
        allow_active: bool,
        result: Result<Box<terminal_close::CompletedCloseOutcome>, String>,
    },
    /// A closed pane's terminal was released in the background, or not yet
    /// (see `terminal_release`).
    TerminalReleased {
        card: CardId,
        terminal: TerminalId,
        outcome: terminal_release::ReleaseOutcome,
    },
    /// The timer for releasing closed panes' terminals again fired.
    TerminalReleaseDue(Instant),
    /// A chat's close that its shared views held up is due to be made again,
    /// after the count of times it was.
    CloseChatAgain(CardId, usize),
    /// A press that waits is due, or called off.
    HeldPress(held_press::Action),
    SaveAndCloseRepository(CardId),
    OverwriteAndCloseRepository(CardId),
    DiscardAndCloseRepository(CardId),
    CancelRepositoryClose,
    Viewport {
        generation: u64,
        event: WorkspaceViewportEvent,
    },
    #[cfg(feature = "latency-harness")]
    LatencyRedraw {
        generation: crate::performance::Generation,
        at: Instant,
    },
    #[cfg(feature = "latency-harness")]
    LatencyFixtureStep,
    Frame(Instant),
    LifecycleSweep,
    /// A sweep timer fired, carrying the generation it was armed for; a
    /// generation that has since been superseded is discarded.
    LifecycleSweepElapsed(u64),
    /// The delay on saving a change of navigation alone has passed, for the
    /// save armed with this generation; a superseded one is discarded.
    NavigationSaveDue(u64),
    WindowViewSaveDue,
    WindowViewSaved(Result<(), String>),
    ReplicaCaptureDue(u64),
    /// The delay on saving runtime-reported card titles has passed.
    ReportedTitleSaveDue,
    /// Reconcile the repositories whose background loads finished since the
    /// last reconciliation; see [`Cagents::defer_repository_reconciliation`].
    RepositoryReconciliationDue,
    /// Run the full projection the background arrivals before this share;
    /// see [`projection_state::SharedProjection`].
    SharedProjectionDue,
    WorkspaceSwitcherSelected {
        since: Instant,
        index: usize,
    },
    /// The pointer left row `index` of the switcher held open since `since`.
    WorkspaceSwitcherLeft {
        since: Instant,
        index: usize,
    },
    /// The pointer is at `at` over the switcher held open since `since`,
    /// before it has been seen to move.
    WorkspaceSwitcherPointed {
        since: Instant,
        at: iced::Point,
    },
    WorkspaceSwitcherActivate {
        since: Instant,
        index: usize,
    },
    /// The modifier holding the workspace switcher open since this instant
    /// was released.
    WorkspaceSwitcherReleased(Instant),
    /// The hold that began then has gone on long enough for its panel.
    WorkspaceSwitcherDue(Instant),
    /// The scrim around the workspace switcher held open since this instant
    /// was clicked.
    WorkspaceSwitcherDismissed(Instant),
    /// The switcher's selection, held open since this instant, may have
    /// rested long enough to bring its pane up for the preview.
    WorkspaceSwitcherRested(Option<Instant>),
    /// The list of the switcher held open since `since` was scrolled to
    /// `offset`, in a view `viewport` tall, by the wheel or its scrollbar,
    /// far enough to need other rows built.
    WorkspaceSwitcherScrolled {
        since: Instant,
        offset: f32,
        viewport: f32,
    },
    #[cfg(target_os = "linux")]
    InitializeBrowserFactory,
    #[cfg(target_os = "linux")]
    BrowserFactoryReady {
        generation: uuid::Uuid,
        result: Result<BrowserFactoryBinding, crate::capability::BrowserUnavailable>,
    },
    #[cfg(target_os = "linux")]
    BrowserFactoryPoll(uuid::Uuid),
    #[cfg(target_os = "linux")]
    BrowserFactoryProbed {
        generation: uuid::Uuid,
        operation: uuid::Uuid,
        result: crate::browser::CapabilityProbe,
    },
    /// A surface's scale changed. Only the main window's counts.
    WindowScaleFactorChanged(window::Id, f32),
    /// A surface's first native geometry. `position`, when reported (macOS,
    /// X11), is in display logical coordinates (`outer_position / display_scale`,
    /// independent of the in-app `ui_scale`), whereas `size` is in UI logical
    /// coordinates.
    WindowOpened {
        window: window::Id,
        position: Option<iced::Point>,
        size: iced::Size,
    },
    /// A surface's logical size. Only the main window's is the size the
    /// application lays itself out in.
    WindowResized {
        window: window::Id,
        size: iced::Size,
    },
    /// Where a window has settled, where the system says so.
    WindowMoved {
        window: window::Id,
        position: iced::Point,
    },
    /// The window manager changed a window state (such as maximized or full
    /// screen) without necessarily resizing it, as on X11 `_NET_WM_STATE`.
    WindowStateChanged(window::Id),
    WindowEdgeState {
        window: window::Id,
        fill: window_lifecycle::WindowFill,
        tiled: bool,
        right_edge_tiled: bool,
    },
    WindowFilled {
        window: window::Id,
        fill: window_lifecycle::WindowFill,
        /// The size the window had when it was asked.
        asked_at: Option<iced::Size>,
        /// Which `query_window_filled` request this answers.
        generation: u64,
    },
    ActivateUi {
        token: Option<String>,
    },
    ActivateSession {
        session: TerminalId,
        token: Option<String>,
    },
    ActivateNotice {
        notice: uuid::Uuid,
        token: Option<String>,
    },
    OpenBrowserFromPage(Url),
    /// Opens what the page in pane `opener` asked for beside it: the window
    /// it has open at that address, or a pane that opens the address afresh.
    #[cfg(target_os = "linux")]
    OpenPageWindow {
        opener: CardId,
        url: Url,
        background: bool,
        window: Option<crate::browser::PageWindow>,
    },
    /// The page in this pane closed itself, as a sign-in's window does.
    #[cfg(target_os = "linux")]
    PageClosed(CardId),
    OpenBrowserInSystem(CardId),
    BrowserSystemOpened {
        card: CardId,
        browser: crate::model::BrowserId,
        /// What the desktop did, without the opener's error, which could
        /// name the URL.
        opened: Result<file_manager::Opened, ()>,
    },
    OpenLink(CardId, Url, LinkOpenGesture),
    OpenDocumentLink(CardId, String),
    OpenPageInBrowser(CardId),
    OpenTerminalOutput(Box<terminal_end_ui::OutputIntent>),
    ExternalLinkOpened(Result<(), String>),
    /// A file link opened in its system application: the file's name,
    /// whether the device dialog asked for it, and what became of it.
    SystemFileOpened {
        name: String,
        in_dialog: bool,
        result: Result<file_manager::Opened, file_ui::NotOpened>,
    },
    /// Bytes of a device file being opened here that have arrived, of how
    /// many.
    DeviceFileProgress(uuid::Uuid, u64, u64),
    /// A device file being opened here was copied to this computer, or why
    /// it wasn't.
    DeviceFileFetched(uuid::Uuid, Result<Box<file_ui::Fetched>, String>),
    /// A device file's copy, open in this computer's app, changed, or its
    /// save back to the device came to something.
    DeviceCopy(device_copy::Event),
    /// A copy of an image the app stores itself was kept for another app to
    /// open, or why it wasn't: the image's label and receipt.
    StoredImageKept {
        label: String,
        reference: cagents::chat::ImageReference,
        result: Result<PathBuf, chat_ui::images::StoredCopyFailure>,
    },
    /// A page an agent showed was checked against its card before it opens:
    /// its copy's path, or why it can't be opened.
    PageChecked {
        shown: crate::artifact::Shown,
        destination: LinkOpenDestination,
        result: Result<PathBuf, crate::artifact::kept::NotKept>,
    },
    FileRevealed(Result<file_manager::RevealOutcome, String>),
    /// Why Git couldn't read the commit message that was to be copied.
    CommitMessageNotCopied(String),
    NewBrowser,
    ExternalUrlOpened(Result<file_manager::Opened, String>),
    /// A page meant for a browser pane went to the system browser instead,
    /// because the integrated browser wasn't available for `reason`.
    #[cfg(target_os = "linux")]
    BrowserFallbackOpened {
        result: Result<file_manager::Opened, String>,
        reason: crate::capability::BrowserUnavailable,
    },
    #[cfg(target_os = "linux")]
    BrowserBack(CardId),
    #[cfg(target_os = "linux")]
    BrowserForward(CardId),
    #[cfg(target_os = "linux")]
    BrowserReload(CardId),
    /// Reloads from the page's servers rather than the cache.
    #[cfg(target_os = "linux")]
    BrowserReloadPastCache(CardId),
    #[cfg(target_os = "linux")]
    BrowserStop(CardId),
    #[cfg(target_os = "linux")]
    FocusBrowserAddress(CardId),
    /// Finds text in the page, or zooms it.
    #[cfg(target_os = "linux")]
    BrowserView(CardId, browser_view::Action),
    /// Answers the dialog the page waits on.
    #[cfg(target_os = "linux")]
    BrowserDialog(CardId, browser_dialog::Action),
    #[cfg(target_os = "linux")]
    BrowserImport(browser_import_ui::Action),
    #[cfg(target_os = "linux")]
    BrowserMenu {
        popup: window::Id,
        action: browser_menu::Action,
    },
    #[cfg(target_os = "linux")]
    BrowserClipboard(browser_clipboard::Action),
    #[cfg(target_os = "linux")]
    ChromePopup(chrome_popup::Action),
    #[cfg(target_os = "linux")]
    ChromeTip(chrome_tip::Action),
    BrowserAgent(browser_agents::Action),
    RetryCard(CardId),
    /// Enter pressed on an ended terminal's final screen.
    RelaunchFromEndedScreen(CardId),
    #[cfg(target_os = "linux")]
    BrowserAddressChanged {
        card: CardId,
        value: String,
    },
    #[cfg(target_os = "linux")]
    BrowserNavigate(CardId),
    #[cfg(target_os = "linux")]
    BrowserDocument(CardId, browser_document::Action),
    #[cfg(target_os = "linux")]
    BrowserDownload(browser_downloads::Action),
    #[cfg(target_os = "linux")]
    BrowserDownloadEvent {
        id: crate::browser::DownloadId,
        update: crate::browser::DownloadUpdate,
    },
    #[cfg(target_os = "linux")]
    /// A download or a browser pane's PDF opened in its application: the
    /// file's name, and what the opener reported.
    BrowserDocumentOpened {
        name: String,
        result: Result<file_manager::Opened, String>,
    },
    #[cfg(target_os = "linux")]
    /// Which of the pane's own controls has the keyboard now.
    BrowserTyping {
        card: CardId,
        control: Option<ChromeControl>,
    },
    #[cfg(target_os = "linux")]
    BrowserEvent {
        card: CardId,
        /// The profile of the runtime that reported it.
        profile: Option<crate::browser::Profile>,
        event: BrowserEvent,
    },
    #[cfg(target_os = "linux")]
    BrowserError {
        card: CardId,
        message: String,
    },
    ClipboardReadFailed,
    /// The mouse's back or forward button: through the jumps of the editor
    /// in front, or else the places the window has been.
    Travel(repository_widget::Travel),
    #[cfg(target_os = "linux")]
    ClipboardRead {
        card: CardId,
        source: u64,
        request: DelegateRequestId,
        value: iced::runtime::clipboard::ReadResult<String>,
    },
    WorktreeBranchChanged(String),
    WorktreePrefixChanged(String),
    WorktreeBaseChanged(String),
    WorktreeDestinationChanged(String),
    ToggleWorktreeAdvanced,
    /// Start the new worktree from this base instead.
    UseWorktreeBase(String),
    /// One of the branches offered under a field of the New worktree dialog.
    PickWorktreeBranch(WorktreeField, String),
    /// Linear answered about the issue the new worktree's Branch field named
    /// as `typed`, or `None` if it was edited since.
    WorktreeIssueAnswered {
        typed: String,
        answer: Option<Box<worktree_dialog::IssueAnswer>>,
    },
    /// Name the new worktree's branch as typed, not as Linear names it.
    DeclineWorktreeIssue,
    /// Ask Linear again about the issue it had no answer about.
    RetryWorktreeIssue,
    WorktreeRefsLoaded {
        dialog: uuid::Uuid,
        result: Result<Box<crate::repository::WorktreeRefs>, String>,
    },
    WorktreeBaseCompared {
        copy: Box<crate::repository::LocalCopy>,
        counts: Option<(u64, u64)>,
    },
    /// The device running a creation stopped answering.
    DeviceWorktreeLost {
        operation: crate::model::OperationId,
        generation: u64,
        reason: String,
    },
    DeviceWorktreesListed {
        settled: bool,
        result: Result<Vec<crate::worktree_creation::Operation>, crate::device_service::Unanswered>,
    },
    WorktreeProjectLoaded {
        dialog: uuid::Uuid,
        result: Result<Box<crate::worktree_creation::Project>, crate::device_service::Unanswered>,
    },
    ToggleWorktreeSetupSkip,
    TrustWorktreeSetup,
    /// Opens the worktree that has the dialog's branch already.
    OpenExistingWorktree(PathBuf),
    WorktreeSetupTrusted {
        dialog: uuid::Uuid,
        fingerprint: String,
        result: Result<(), String>,
    },
    WorktreeSetupReview(worktree_setup_review::Action),
    WorktreeSetupPrepared {
        worktree: PathBuf,
        result: Result<Box<crate::worktree_setup::SetupPreparation>, String>,
    },
    /// The daemon that will run a worktree's setup commands reserved the ID
    /// of their terminal, or couldn't.
    SetupTerminalReserved {
        recipe: Box<LaunchRecipe>,
        id: Result<TerminalId, String>,
    },
    WorktreeInputResolved {
        project_id: ProjectId,
        operation_id: crate::model::OperationId,
        result: Result<Box<CreateWorktreeRequest>, WorktreeInputError>,
    },
    SubmitWorktree,
    WorktreeProgress(crate::repository::WorktreeProgressEvent),
    WorktreeElapsed,
    WorktreeOperationFinished {
        operation: crate::model::OperationId,
        generation: u64,
        result: Result<Box<crate::repository::WorktreeOperationReport>, String>,
    },
    WorktreeOperationsRehydrated(Result<Vec<crate::repository::WorktreeOperationReport>, String>),
    PrWorktreeCreated {
        origin: Box<pr_checkout_ui::PrCheckoutOrigin>,
        repository: PathBuf,
        worktree: WorktreeRecord,
        warnings: Vec<crate::process::ProcessFailure>,
    },
    WorktreeCreated {
        project_id: ProjectId,
        repository: PathBuf,
        worktree: WorktreeRecord,
        warnings: Vec<crate::process::ProcessFailure>,
    },
    PullRequestBaseChanged(String),
    PullRequestHeadChanged(String),
    PullRequestBranchRefsLoaded {
        generation: u64,
        refs: Option<Box<crate::repository::WorktreeRefs>>,
    },
    PickPullRequestBranch(PullRequestBranchField, String),
    PullRequestTitleChanged(String),
    PullRequestBodyChanged(iced::widget::text_editor::Action),
    PullRequestBodyCursor(iced::widget::text_editor::Cursor),
    PullRequestDraftChanged(bool),
    PullRequestRetryConfirmed(bool),
    /// Puts right what keeps this project from GitHub: signs its CLI in, or
    /// opens the page to get one.
    SetUpGitHub(ProjectId),
    /// Reads GitHub again for the open dialog, which can't create without it.
    PullRequestReadAgain,
    PullRequestDictate,
    PullRequestDictationStop,
    PullRequestDictationDiscard,
    PullRequestDictationDownload,
    PullRequestDictationDismiss,
    SubmitPullRequest,
    /// What the open create pull request dialog's branch would send, or why
    /// it couldn't be read.
    PullRequestBranchRead {
        read_id: u64,
        result: Result<Box<cagents_source_control::PullRequestBranch>, String>,
    },
    PullRequestCreated {
        dialog: Box<PullRequestDialog>,
        /// Whose [`NoticeKey::PullRequestCreation`] this answers.
        submission: uuid::Uuid,
        generation: u64,
        /// Whether its branch was pushed for it first.
        published: bool,
        result: Result<PullRequestCreationOutcome, PullRequestNotSent>,
    },
    /// Opens the page of a pull request that was just created, once no dialog
    /// is in the way.
    OpenCreatedPullRequest(Url),
    RestorePullRequestDialog {
        dialog: Box<PullRequestDialog>,
        generation: u64,
    },
    CancelDialog,
    /// Escape pressed in the dialog on top, which took the key.
    EscapeDialog,
    KeyEvent {
        event: keyboard::Event,
        /// Whether a widget already consumed this keystroke. The shell's
        /// fallback chains must stand down when it did, or Escape typed to
        /// clear a terminal selection also closes the inspector behind it.
        captured: bool,
    },
    FocusAdjacent(crate::workspace::FocusDirection),
    FocusProjectSearch,
    TerminalFind(terminal_ui::Action),
    TerminalTransfer(terminal_transfer::Action),
    ZoomFont {
        card: CardId,
        delta: i8,
        editor: bool,
    },
    /// Opens or closes the focused pane's inspector.
    ToggleContextInspector,
    /// Closes every pane's inspector if any in the strip is open, and opens
    /// them all otherwise.
    ToggleAllInspectors,
    /// Opens or closes this pane's inspector.
    TogglePaneInspector(CardId),
    /// Collapses this pane's inspector from over its content.
    ClosePaneInspector(CardId),
    /// Returns the keyboard from this pane's docked inspector to the pane.
    LeavePaneInspector(CardId),
    ContextSection(context_sections::Action),
    /// The search of files in this pane's inspector.
    FileSearch(CardId, crate::project_search_ui::Action),
    ContextInspector(InspectorAction),
    /// The menu at the top of a pane's inspector.
    InspectorToolbar(inspector_toolbar::Action),
    SelectSettingsCategory(SettingsCategory),
    SettingsSearchChanged(String),
    SelectConflictLayout(cagents_ui_settings::ConflictLayout),
    KeyboardLayoutChanged(window::Id, Option<iced::core::keyboard::Layout>),
    SettingsChanged {
        field: SettingsField,
        value: String,
    },
    /// Changes the person's answer about trusting a project, named as the
    /// settings keep it.
    TrustProject {
        project: String,
        trusted: bool,
    },
    ProjectPage(project_page::Action),
    DeviceProjectTrust(device_project_trust::Action),
    DeviceWorktreeCleanup(device_worktree_cleanup::Action),
    DeviceDaemonSettings(device_daemon_settings::Action),
    /// This computer's Git was asked its version, which comes when it is too
    /// old to credit cagents in commits.
    SettingsGitAsked(Option<String>),
    /// Retains the typed draft until its per-field debounce expires.
    SettingsDraftChanged {
        field: SettingsField,
        value: String,
    },
    SettingsFontPicker(cagents_ui_settings::FontPickerAction),
    SettingsComposerStatusBar(
        crate::ui_controls::MultiSelectAction<settings::ComposerStatusBarItem>,
    ),
    SettingsTrustedProjects(crate::ui_controls::MultiSelectAction<String>),
    SettingsDictationConfirmRemove(Option<&'static str>),
    SettingsAutosave {
        field: SettingsField,
        generation: u64,
    },
    ProjectUi(project_ui::Action),
    PullRequestUi(pull_request_ui::Action),
    /// A mounted inspector's conversation's agents and automations, read
    /// again; see [`chat_activity`].
    ChatActivity(chat_activity::Read),
    PullRequestCheckoutReady {
        card: CardId,
        preparation: crate::model::OperationId,
        project: ProjectId,
        generation: u64,
        target: Box<pull_request_review::CheckoutTarget>,
        result: Result<Box<pull_request_review::checkout::PreparedCheckout>, String>,
    },
    PullRequestReview {
        card: CardId,
        action: pull_request_review::Action,
    },
    /// What came of a comment sent to the agent that made a pull request.
    CommentAnswered {
        comment: uuid::Uuid,
        result: Result<candidate_comments::Arrival, crate::candidates::CommentOutcome>,
    },
    /// Whose work the pull request an agent is asked about on `card` is, the
    /// session that has it now first, and its checked-out worktree when known.
    AgentAsked {
        card: CardId,
        ask: Box<pull_request_review::AgentAsk>,
        workers: Vec<TerminalId>,
        worktree: Option<PathBuf>,
    },
    /// The same for `quote`, lines of that pull request selected on `card`
    /// while the keyboard was in `focused`.
    LinesAsked {
        card: CardId,
        focused: Option<CardId>,
        quote: String,
        target: Box<pull_request_review::ReviewTarget>,
        workers: Vec<TerminalId>,
        worktree: Option<PathBuf>,
    },
    /// The same for `quote`, lines of a comparison in `worktree` shown on
    /// `card`: whose work that worktree's branch is.
    DiffLinesAsked {
        card: CardId,
        focused: Option<CardId>,
        quote: String,
        worktree: PathBuf,
        workers: Vec<TerminalId>,
    },
    NativeWindowAction(cosmic::app::Action),
    ChatUi(chat_ui::Action),
    UpdateUi(update_ui::Action),
    UpdateResume(update_resume::Action),
    MovedPane(pane_follow::Action),
    Landing(keyboard_focus::LandingEvent),
    WorktreeRestore(worktree_restore::Action),
    NoticeRow(notice_row::Action),
    MissingCheckout(channel_ui::missing_checkout::Action),
    ChromeUi(chrome_ui::Action),
    ChannelUi(channel_ui::Action),
    SidebarSelection(sidebar_selection_ui::Action),
    CandidatesSelection(candidates_selection_ui::Action),
    MergePullRequest(merge_pull_request::Action),
    Steward(steward_ui::Action),
    /// What came of looking for the latest chat of a bot that was chosen.
    BotChatFound(bot_chat::Found),
    BranchUi(branch_ui::Action),
    CommitUi(history_ui::Action),
    RefreshUi(refresh_ui::Action),
    ReviewRequests(review_request_ui::Action),
    GitUi(git_ui::Action),
    NotificationUi(notification_ui::Action),
    DaemonHealth(crate::daemon_health::State),
    DeviceHealth(device_health::DeviceStates),
    /// The saved devices were read for the window to observe them.
    DeviceMirrorsListed(Result<Vec<crate::device::DeviceEndpoint>, String>),
    /// A run of another device's shared model updates.
    DeviceModelArrived(device_mirrors::Arrived),
    /// This computer woke after sleeping this long (see `computer_wake`).
    ComputerWoke(std::time::Duration),
    /// The desktop's text-cursor blink and reduced-motion preferences.
    CursorBlink(crate::desktop_cursor_blink::Preferences),
    DaemonHealthUi(daemon_health_ui::Action),
    AccountUi(account_ui::Action),
    AutomationUi(crate::automation_ui::Action),
    /// What the person attaches to a bot's instructions came.
    BotImages(automation_ui::images::Brought),
    /// Bots were written to a file, or the person picked none.
    BotsExported(Result<Option<bot_file::Exported>, String>),
    /// A file of bots was read, or the person picked none.
    BotsRead(Result<Option<bot_file::Read>, String>),
    BotInspector(bot_inspector::Action),
    AutomationPaneOpened(automation_pane::Opened),
    AutomationPaneHoverReady(CardId),
    /// Whether the automation keeps the run whose pane came into view.
    AutomationPaneSeen {
        card: CardId,
        registry: uuid::Uuid,
        kept: bool,
    },
    /// The person left a run's pane that was held only for them.
    AutomationPaneLeft,
    /// The saved commands: their cached list and the pane's Commands view.
    Commands(command_ui::Action),
    PromptAnswering(crate::prompt_answering_ui::Action),
    AutomationReceived {
        sequence: u64,
        result: Arc<Result<crate::automations::Response, String>>,
        receipt_source: Option<(CardId, HostSessionProof)>,
        open_from: Option<(CardId, u64)>,
    },
    WorkUi(crate::work_ui::Action),
    /// A new reading of this window's device's load (used directly in tests).
    DeviceLoad(device_load_ui::DeviceLoad),
    /// A watcher-published availability transition (`Waiting`/`Unavailable` <->
    /// `Live`) whose new reading is already stored in `device_ui.load`; wakes
    /// the view to rebuild without overwriting newer live readings.
    DeviceLoadTransition,
    CandidatesUi(crate::candidates_ui::Action),
    /// Something done on the page of a branch opened from the candidates, or
    /// the answer to one of its reads. The number names the page.
    BranchPage(u64, crate::candidates_ui::page::Action),
    /// A key pressed on the tab of a pane that shows such a branch.
    BranchKey(CardId, crate::candidates_ui::BranchKey),
    DecisionInbox(decision_inbox::Way),
    AutomationApproval(automation_approval::Action),
    /// The shell's light or dark mode changed, so a rendered document page no
    /// longer matches the surface it sits on.
    DocumentToneStale,
    /// Opens the confirmation; `ConfirmResetSettings` performs the reset.
    ResetSettings,
    ConfirmResetSettings,
    CancelResetSettings,
    SessionSaveHealthChanged(SessionSaveHealthEvent),
    Lsp(LspEvent),
    LanguageServersReaped,
    /// The exit stopped waiting for outstanding daemon replies.
    ExitDaemonRequestsTimedOut,
    /// Exit cleanup and the post-close flush grace period have finished.
    FinishApplicationExit,
    RetrySessionSave,
    RetrySharedViewSeeds,
    SessionRecovery(session_recovery::Action),
    AcknowledgeSessionRecovery,
    DismissStatus,
    /// Dismisses exactly one logged notice; a stale id is a no-op.
    DismissNotice(u64),
    RetrySharedWorktreeClose(u64),
    DismissAllNotices,
    /// The earliest confirmation in the notice log is due to retire.
    ExpireNotices,
    /// The retiring notices control has finished its conditional focus handoff.
    NoticeControlRetired,
}

/// What a source-control reload read, compared with the snapshot the panel
/// was built from.
#[derive(Debug, Clone)]
pub enum SourceControlRead {
    /// The worktree differs from what the panel shows. The reader built the
    /// replacement model, so the UI thread only installs it.
    Changed(Box<SourceControlModel>),
    /// The read equals the snapshot the panel shows, so its model stands.
    /// `digest` is what this read hashed to, which can differ from the
    /// model's when a file was touched without being edited.
    Unchanged {
        digest: Option<crate::repository::SnapshotDigest>,
    },
}
