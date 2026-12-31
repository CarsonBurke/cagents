use super::*;
use iced::runtime::clipboard::WriteResult;

/// Result of asking the daemon's `chat.account_route.v1` which account a new
/// draft should start on.
#[derive(Clone, Debug)]
pub enum CapacityRouteOutcome {
    /// The daemon selected and reserved an account for the draft.
    Routed(crate::terminal_ipc::named::ChatAccountRouteReply),
    /// The daemon could not answer (offline or busy), so the window may fall
    /// back to the draft's shown account when it is not blocked.
    Fallback,
    /// The daemon predates the route. A device can keep an older one, so
    /// there the window moves the draft off a blocked account by itself.
    Unsupported,
    /// The daemon selected another account, which doesn't have every skill
    /// the draft names as the shown account has it.
    LacksSkill,
    /// The daemon explicitly refused the send (for example, all accounts are
    /// blocked after refreshing stale alternates, or daemon shutdown
    /// committed).
    Refused { refusal: SendRefusal, note: String },
    /// The daemon selected another account, whose own configuration would
    /// start the draft with other permissions than it shows.
    OtherPermissions,
}

/// Provenance captured when drawing request answer controls so submission can
/// revalidate the host, conversation, runtime, exact request, and action.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AnswerContext {
    pub host: Option<crate::model::HostSessionProof>,
    pub session: TerminalId,
}

impl AnswerContext {
    #[cfg(test)]
    pub(in crate::app) fn fixture(session: TerminalId) -> Self {
        Self {
            host: None,
            session,
        }
    }
}

/// Validated decision payload bound to the exact host, conversation, runtime,
/// request, and choice rendered when the user clicked or pressed Enter.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AnswerSubmission {
    pub target: Target,
    pub host: Option<crate::model::HostSessionProof>,
    pub session: TerminalId,
    pub request: Arc<crate::chat::Request>,
    pub action: String,
}

#[derive(Clone)]
pub enum Action {
    PreparationAvailable,
    /// The daemon's answer about its update restore (see `update_recovery`).
    UpdateRecoveryAnswered(
        Result<crate::terminal::ipc::StartupState, super::update_recovery::Unanswered>,
    ),
    /// Time to ask the daemon about its update restore again.
    UpdateRecoveryDue,
    /// Time for a disconnected conversation to try its connection again (see
    /// `reattach`).
    ReattachDue(Instant),
    /// The daemon finished its update restore: release what it refused.
    UpdateRecoveryReady,
    /// Sends a first message the update restore refused, once the daemon no
    /// longer says that refusal stands.
    SendAgain(Target),
    /// Starts again a conversation whose refusal the reader can lift (see
    /// `blocked_recovery::Reopen::reopens`).
    ReopenStopped(CardId),
    FlowAvailable,
    /// Formulas have been rasterized, which drawing the visible
    /// conversations again shows; see [`math`].
    MathRendered,
    /// A large patch has been read for its edit card, which drawing the
    /// visible conversations again shows; see [`edit_card::Slot`].
    EditPreviewsRead,
    FlowRequest(Target, flow_layout::Request),
    FlowReady(
        Target,
        flow_layout::Request,
        Option<Arc<flow_layout::Prepared>>,
    ),
    /// Points a draft at a model of any provider, or at a provider's default
    /// model where none is named.
    DraftModel(Target, Provider, Option<String>),
    /// Points a draft at another account of its provider.
    ChooseAccount(Target, AccountId),
    NewChatOnAvailableAccount(Target),
    /// Moves a draft storage won't start here to a new chat like this one,
    /// unsent.
    MoveDraftToNewChat(Target),
    RecoverAccount(CardId, AccountId),
    /// Asks the device to list a conversation's account again: its home is
    /// still there, but the account list lost it.
    RestoreAccount(CardId),
    AccountRestored(
        CardId,
        uuid::Uuid,
        Result<Box<account::remote::RestoredHome>, String>,
    ),
    /// The skills a draft's provider offers, read without starting it, or
    /// none when they couldn't be found, which keeps those already listed.
    DraftSkills(Target, chat::Launch, Option<Vec<chat::Skill>>),
    /// The commands a draft's first message can use, or none when they
    /// couldn't be found, which keeps those already listed.
    DraftCommands(Target, chat::Launch, Option<Vec<chat::SlashCommand>>),
    DraftPermissionResolved(Target, u64, DraftPermissionReading),
    /// The model a draft's provider settings name for this launch.
    DraftModelConfigured(Target, chat::Launch, Result<Option<String>, String>),
    RefreshDraftPermissions,
    /// Opens or closes the account choice.
    AccountPicker(Target, bool),
    /// Opens or closes a new chat's project or device choice.
    ScopePicker(Target, ScopeKind, bool),
    /// What is typed into that choice's search.
    ScopeQuery(Target, String),
    /// Moves a new chat to another project of this window's device.
    ChooseProject(Target, ProjectId),
    /// Opens a folder as a project, for a new chat to move to.
    OpenProjectFolder(Target),
    /// Puts a new chat on another device.
    ChooseDevice(Target, String),
    /// Saves another device, for a new chat to go to.
    ConnectDevice(Target),
    /// The window a new chat is going to is up, or couldn't be opened.
    DeviceWindowOpened(Target, String, DeviceWindow),
    /// What that window answered, and the chat it was offered.
    ChatHandedOver(
        Target,
        String,
        Box<crate::instance::new_chat::NewChat>,
        Result<crate::instance::new_chat::Answer, String>,
    ),
    /// Keeps a new chat here that is on its way to another device.
    KeepChatHere(Target),
    /// Looks again at a new chat another window left for this one.
    ReceiveNewChat,
    /// Takes the next step of sending a draft's first message.
    DispatchQueued(Target),
    /// Whether saved history shows restored prompts sent; none when the
    /// device couldn't say.
    RestoredPromptHistory(Target, uuid::Uuid, crate::update::held_prompt_history::Look),
    /// Takes back a draft's first message before its conversation has it,
    /// so the draft can be edited or moved again.
    CancelQueued(Target),
    /// Loads a refused channel or project into the shared workspace again
    /// and sends the first message that came back for it.
    RetryRefusedView(Target),
    Switch(CardId),
    /// The daemon ended the Codex a person ran in this terminal, and what
    /// resumes its conversation; or why it didn't.
    CodexEnded(CardId, TerminalId, Result<String, chat::StartFailure>),
    Ready(Target, Ready),
    ReopeningReady(Target, Ready),
    ReadyAfterExitedQueue(Target, TerminalId, Arc<Vec<chat::QueuedMessage>>, Ready),
    AccountCommitted(Target, Ready, Result<(), String>),
    UpgradeCommitted(Target, Ready, Result<(), String>),
    ReopeningCommitted(Target, Result<(), crate::session::ChatRebindError>),
    ReopeningExpired(Instant),
    ResumeCommitted(Target, Ready, Result<(), String>),
    RetainedCopyCommitted(CardId, Result<(), String>),
    /// The result of giving up a conversation's daemon actor after its card
    /// stopped holding it: a closed card, an abandoned start, or a start that
    /// finished for a card which could no longer hold it.
    Retired(Target, Result<(), String>),
    FirstSendRollbackRead(Target, bool, Result<FirstSendWorkspace, String>),
    ChatCloseAccepted(Target, background_close::CloseHandoff),
    ChatCloseOutcome(
        Target,
        uuid::Uuid,
        Result<crate::terminal::ipc::ChatCloseOutcome, String>,
    ),
    ChatCloseAcknowledgementsFinished {
        device: crate::device::DeviceKey,
        attempted: BTreeSet<uuid::Uuid>,
        acknowledged: Vec<uuid::Uuid>,
        retry: bool,
    },
    RetryChatCloseAcknowledgements(crate::device::DeviceKey, u64),
    /// A chat card with no daemon handoff to take has given up its actor, so
    /// a terminal can take its place.
    ReturnedLocally(Target, Result<(), ReturnRefused>),
    Wake(Target, Wake),
    /// The reader of an unconnected chat's saved conversation opened, or
    /// could not.
    SavedViewOpened(Target, Ready),
    /// A page has waited for this start for long enough to say so.
    PageWaited(Target),
    /// What the opening of a pane's conversation names its channel, read
    /// once because the chat's loaded window starts after it.
    OpeningName(
        CardId,
        String,
        Result<Option<String>, crate::device_service::ReadFailure>,
    ),
    RetryOpeningName(CardId, String, Instant),
    /// What to call panes saved under a name Muse picked at random.
    MuseTitles(Vec<opening_name::Retitle>),
    UpdatesAcknowledged(Target, Result<(), String>, bool),
    Reconnect(Target),
    /// Bring the chat back once more, with the message that the attempt that
    /// failed was made for.
    Retry(Target),
    DraftStartCheckpointed(
        Target,
        uuid::Uuid,
        Result<(), crate::session::PaneSaveRefusal>,
    ),
    DeviceDraftStartPermissionChecked(
        Box<DeviceDraftStartPermission>,
        Result<cagents_conversation_history::wire::DraftPermissionResolution, String>,
    ),
    LocalDraftStartPermissionChecked(
        Box<LocalDraftStartPermission>,
        LocalDraftPermissionResolution,
    ),
    /// What the project a draft is about to start in brings was read.
    ProjectTrustChecked(Box<project_trust::Checked>),
    /// The settings' list of projects was read, by the read's number. `None`
    /// where it couldn't be.
    ProjectTrustListed(u64, Option<Vec<cagents_ui_settings::ProjectAnswer>>),
    /// The person chose whether to trust the project a draft asks about.
    AnswerProjectTrust(Target, bool),
    /// The person has chats and automations in this project use this key or
    /// gateway of its settings; see [`cagents_project_trust::payer`].
    UseProjectPayer(String, String),
    /// That answer was kept, or why not.
    ProjectPayerKept(Result<(), String>),
    /// Explicitly continue a settled saved-history reader in this same pane.
    /// Restoring a pane never acquires this launch permission.
    ResumeSaved(Target),
    HistoryResumeCheckpointed(Target, uuid::Uuid, Result<(), String>),
    CopyClosedDraft(Target, u64),
    DiscardClosedDraft(Target, u64),
    SignIn(Target, Account),
    ResumeAfterSignIn(Target),
    /// Starts a new conversation in the same session directory and working
    /// directory as a saved one that cannot be resumed.
    ///
    /// Separate from `Reconnect` because the two are not interchangeable: one
    /// asks for the saved conversation again, the other gives it up. A card
    /// that cannot resume offers both and does neither on its own.
    StartFresh(CardId),
    Composer(Target, text_editor::Action),
    /// The composer's draft while its conversation changes hands: it can be
    /// scrolled, selected and copied, but edits are dropped.
    ReadComposer(Target, text_editor::Action),
    /// Lets the laid-out editor move Up before starting prompt history.
    ComposerUp(Target),
    ComposerCursor(Target, text_editor::Cursor),
    Paste(Target),
    PastedImage(
        attachment_inserts::Work<draft_input::Clipboard>,
        iced::runtime::clipboard::ReadResult<clipboard_image::Image>,
    ),
    PastedText(
        attachment_inserts::Work<draft_input::Text>,
        iced::runtime::clipboard::ReadResult<String>,
    ),
    PastedPlainText(
        draft_input::Ticket<draft_input::Text>,
        iced::runtime::clipboard::ReadResult<String>,
    ),
    /// A clipboard image the chat could not take, with any text to keep.
    PasteRefused(
        attachment_inserts::Work<draft_input::Text>,
        attachment_inserts::ImageRefusal,
        Option<String>,
    ),
    ImageSaved(
        attachment_inserts::Work<draft_input::Image>,
        Result<Attachment, clipboard_image::StagingError>,
    ),
    /// Chosen files staged.
    AttachmentsPrepared(
        attachment_inserts::Work<draft_input::Files>,
        Result<Vec<Attachment>, clipboard_image::StagingError>,
    ),
    /// Dropped files staged, with the text to insert.
    DropPrepared(
        attachment_inserts::Work<draft_input::Files>,
        Provider,
        Arc<attachment_inserts::DropText>,
        Result<Vec<Attachment>, clipboard_image::StagingError>,
    ),
    /// How much of an attachment being sent to a device window's device has
    /// arrived there: bytes received, of how many.
    AttachmentProgress(draft_input::InputId, u64, u64),
    /// Stops the attachments still loading and the Send waiting for them.
    CancelAttachmentTransfers(Target),
    /// Sends again what a device didn't receive.
    RetryUnsentAttachments(Target),
    /// Forgets what a device didn't receive.
    DiscardUnsentAttachments(Target),
    Submit(Target, PromptMode),
    RoutingUsageReady(Target, Arc<()>),
    RoutingUsageTimedOut(Target, Arc<()>),
    /// The daemon chose the account a draft's Send starts on, refused the send
    /// (for example because all accounts are blocked or the daemon is shutting
    /// down), or was unavailable so the window falls back to the draft's own
    /// account when unblocked.
    CapacityRouted(Target, Arc<()>, CapacityRouteOutcome),
    /// A press of one of the composer's send controls. It submits like
    /// [`Action::Submit`], then returns the keyboard to the draft: the control
    /// shows only while there is a draft, so the one just pressed is gone
    /// once the draft is sent, and its focus would otherwise go with it.
    SubmitControl(Target, PromptMode),
    /// A Send generated by a draft that showed a specific Antigravity mode.
    SubmitDraftWithPermission(Target, PromptMode, String, bool),
    /// Recalls the message sent before the one the composer shows, or the
    /// unsent draft again once the recall has walked forward past the newest.
    HistoryOlder(Target),
    HistoryNewer(Target),
    AppendProviderDraft(Target),
    Command(Target, Command),
    /// Cancels the active turn, or, where that would also stop subagents
    /// running in the background, asks for the cancel to be pressed again.
    Interrupt(Target),
    /// Lets a cancel waiting for its second press lapse, if it is that one.
    DisarmInterrupt(Target, Instant),
    /// The Stop pressed at this time has had long enough to end its turn.
    StopOverdue(Target, Instant),
    /// Takes back the message waiting for an automatic account switch to
    /// send it, keeping it in the composer.
    CancelAutomaticSend(CardId),
    CommandFinished(Target, u64, Result<(), chat::client::CommandFailure>),
    /// The Stop with this ID was for a turn that had ended, so the agent's
    /// next one runs on.
    StopCameLate(Target, u64),
    ProviderParkedBeforeSend(Target, u64),
    /// The daemon's answers about messages whose outcome was never confirmed.
    UnconfirmedBecame(Target, Vec<(chat::DeliveryKey, chat::sent::Became)>),
    /// Asks the daemon again about those still being delivered.
    AskDeliveringAgain(Target),
    /// Sends again the message whose outcome was never confirmed under this
    /// key, as a copy: the reader was told that it could arrive twice.
    RetryUnconfirmed(Target, chat::DeliveryKey),
    /// Stops showing a message whose outcome was never confirmed.
    DismissUnconfirmed(Target, chat::DeliveryKey),
    /// Looks again at a message the provider took once its turn has had
    /// time to begin, as no report may come to show it never will.
    CommandsDue(Target),
    Toggle(Target, RowTarget),
    /// Opens or closes one group's step strip, addressed by the id of the item
    /// that started the group.
    ToggleTurn(Target, String),
    /// Opens one group's step strip on all of its rows, from the line that
    /// counts what its live preview leaves out.
    OpenTurn(Target, String),
    /// Opens or closes a finished exchange's fold, the work between its
    /// prompt and its answer, by the fold's key.
    ToggleFold(Target, String),
    /// Lists the Plan section's finished steps, or folds them back behind
    /// their count.
    PlanFinished(Target, bool),
    /// Opens a child agent's transcript, or returns to the main conversation.
    SelectSubagent(Target, Option<String>),
    /// The pointer came over the inspector's Agents rows, or left them, so
    /// they hold still beneath it while subagents change state.
    AgentsHover(Target, bool),
    /// Lists the Agents section's finished subagents in full, or folds them
    /// back behind their count.
    AgentsFinished(Target, bool),
    /// Lists the next page of the Agents section's rows, past those it lists
    /// at first, and hands a keyboard that pressed for it to one of them.
    AgentsMore(Target, widget::Id),
    /// Brings forward the pane of an agent the conversation started.
    OpenStartedAgent(Target, crate::model::AgentId),
    /// Opens an automation related to the conversation in the Automations
    /// pane.
    OpenAutomation(Target, uuid::Uuid),
    /// Lists every automation related to the conversation in the Scheduled
    /// section, past the first few, and hands a keyboard that pressed for it
    /// to the first of them.
    AutomationsMore(Target, widget::Id),
    /// Opens the Automations pane, for the related automations the daemon
    /// left out of its listing.
    OpenAutomations(Target),
    /// Opens the pane's inspector on one of its sections, such as Scheduled
    /// from the footer's mark.
    ShowInInspector(Target, crate::app::context_sections::Section),
    /// Text typed on one of an open picker's rows, which goes on searching
    /// in that picker's own field.
    SearchType(Target, SearchPicker, String),
    /// The account picker's search took focus by a click, so the arrows'
    /// walk starts again from it.
    SearchFocused(Target),
    ToggleFailure(Target, String),
    /// Continues a chat its account stopped on the account the person chose.
    ContinueOn(Target, crate::account::AccountId),
    ContinuedOn(
        CardId,
        Result<crate::terminal_ipc::named::ChatContinueOnReply, continue_on::NoAnswer>,
    ),
    /// Opens or closes the list of accounts such a chat can continue on.
    ToggleContinueOn(Target),
    CopyFailure(Target, String),
    FailureCopied(
        Target,
        String,
        text_copy::FailureRequest,
        Result<String, String>,
    ),
    /// Shows the whole of one folded part of a coordination card, addressed
    /// by the exact row and the part's name, or folds it again.
    Unfold(Target, RowTarget, String),
    /// Brings forward the open session whose id starts with the given one,
    /// as an agent addressed it in a command.
    OpenSession(String),
    /// Brings forward the tab of the agent whose ID starts with the given
    /// one, as the CLI printed it when a conversation started the agent.
    OpenAgent(String),
    /// Opens the page of a bot that a chat changed, with what changed.
    OpenChangedBot(uuid::Uuid),
    /// What was asked of an agent in the list of the conversation at `target`,
    /// if all of it ended without being sent.
    UnstartedAgentRead {
        target: Target,
        agent: crate::model::AgentId,
        read: Result<Option<Box<crate::agent_execution::Submitted>>, String>,
    },
    /// Where the session that the link's ID, or start of one, names is.
    SessionResolved(String, Result<session_links::Destination, String>),
    SessionLinkOpened(Result<(), String>),
    SessionLinkWindowBackend(String, TerminalId, bool),
    SessionLinkToken(String, TerminalId, Option<String>),
    Copy(Target, RowTarget, CopyPart),
    CopyMessage(Target, RowTarget, Option<chat::TextCopySource>),
    /// Opens a chat that holds what came before one of the reader's messages,
    /// with that message to edit.
    EditInNewChat(Target, RowTarget),
    /// How asking for that chat went.
    EditedAnswered(Target, chat::BranchedBefore),
    /// Whether messages can be edited that way is known, where it wasn't.
    EditsKnown(Target),
    /// Copies a step whose row shows only an excerpt of its output, reading
    /// the whole output from its source.
    CopyStep(Target, RowTarget, CopyPart, chat::TextCopySource),
    MessageCopied(
        Target,
        RowTarget,
        Box<text_copy::Request>,
        Result<String, String>,
    ),
    /// A complete message read for a window that shows only part of it.
    LogicalProseRead(Target, chat::TextCopySource, Result<String, String>),
    LogicalProsePrefix(
        Target,
        chat::TextCopySource,
        Option<logical_prose::PrefixScan>,
    ),
    /// Messages of the chat finished parsing and wait to be installed.
    MarkdownPrepared(Target),
    LocalPromptPrepared(Target, u64, preparation::Ready),
    RetryMarkdown(Target),
    OpenUrl(String),
    /// Opens the copy the daemon kept of a page an agent showed.
    OpenArtifact(Target, crate::artifact::Shown),
    OpenDocument(Target, String),
    OpenSharedDocument(Target, markdown::Uri),
    OpenSharedUrl(Target, markdown::Uri),
    /// Captured by the rendered surface, independently of later focus changes.
    OpenDocumentFrom(Target, Option<PathBuf>, String),
    OpenChangedFile(Target, PathBuf),
    /// Opens the edited file that waited for its worktree's changes; see
    /// [`Cagents::held_edit_due`].
    OpenHeldEdit,
    ChangedFileResolved(Target, u64, PathBuf, Result<PathBuf, String>),
    OpenImage(Target, RowTarget),
    LoadImage(Target, RowTarget),
    ImageLoaded(Target, Arc<chat::Item>, u64, images::Viewed),
    /// A picture whose preview couldn't be drawn, from the app's stored
    /// copy, opened in another app.
    OpenImageExternally(Target, RowTarget),
    /// A file the reader attached by its path, such as a spreadsheet,
    /// opened with the application the system opens it with.
    OpenAttachedFile(Target, RowTarget),
    /// A Markdown image came near the viewport and may need loading.
    LoadFigure(Target, u64),
    FigureLoaded(Target, u64, u64, images::figure::Outcome),
    /// The device images seen since the first are asked about together.
    ProbeFigures(Target),
    /// What a device's daemon said of the images asked about.
    FiguresProbed(Target, Vec<images::figure::Probed>),
    /// A picture a person waits for lacks memory that Markdown images out of
    /// sight hold.
    MakeImageRoom,
    /// A while after a Markdown image could not be shown: it is looked at
    /// again if it is still near the viewport.
    RecheckFigure(Target, u64),
    /// A Markdown image or a page's preview left the viewport, so coming
    /// back asks for it again.
    FigureOutOfSight,
    /// A page card came near the viewport, and its preview in the scheme
    /// given may need drawing.
    LoadPagePreview(Target, uuid::Uuid, bool),
    PagePreviewLoaded(Target, uuid::Uuid, bool, page_previews::Outcome),
    /// A while after a page's preview couldn't be drawn just now: it is
    /// asked for again if its card is still near the viewport.
    RecheckPagePreview(Target, uuid::Uuid, bool),
    /// A click or context menu entry acting on a Markdown image.
    Figure(Target, u64, images::figure::Command),
    ThumbnailLoaded(Target, Arc<PathBuf>, images::Viewed),
    /// Keyboard to the pane's image viewer, as sending from its composer
    /// hands it back.
    FocusImage(Target),
    /// What in the pane's image viewer has the keyboard now, if anything.
    ImageKeyboard(Target, Option<images::ViewerFocus>),
    CloseImage(images::ViewerHost),
    ImageNext(images::ViewerHost, bool),
    /// The whole picture the viewer the host shows, opened as the given
    /// serial, read for the entry the string names.
    ViewerLoaded(images::ViewerHost, u64, String, images::Viewed),
    ResumeImageViewer(Target, u64),
    ImageFit(images::ViewerHost),
    /// One step in (`true`) or out about the viewer's center.
    ImageZoom(images::ViewerHost, bool),
    /// How large the viewer the host shows draws its picture now, in
    /// percent of the picture's own size.
    ImageZoomed(images::ViewerHost, Option<u32>),
    ImageExternal(images::ViewerHost),
    /// A context menu, viewer control or shortcut acting on displayed pixels.
    Image(images::ImageRef, images::ImageCommand),
    /// PNG encoding finished; `None` when a newer copy superseded it first.
    ImageCopied(
        text_copy::Intent,
        Result<Option<images::clipboard::Png>, String>,
    ),
    /// The clipboard took a copied image, or didn't.
    ImageWritten(text_copy::Intent, WriteResult),
    /// The clipboard took text copied from the named control, or didn't.
    TextWritten(text_copy::Intent, Target, text_copy::CopyKey, WriteResult),
    /// The clipboard took text copied with [`text_copy::copy_saying`], which
    /// the notice then says in these words, or didn't.
    CopySaid(text_copy::Intent, String, WriteResult),
    CopyLiteral(String),
    CopySharedCode(Target, Arc<str>),
    CopyQueued(Target, QueueCopy),
    Latest(Target),
    /// The same from the button that says there is something new, which goes
    /// with its press.
    JumpToLatest(Target),
    /// Takes a waiting message back into the composer to be revised: the one
    /// named, or the newest that can be taken back.
    TakeBackQueued(Target, Option<QueueEntry>),
    /// Takes every waiting message that can come back into the composer,
    /// in the order they wait, ahead of the draft.
    TakeBackAllQueued(Target),
    /// Folds the queue docked on the composer down to its heading, or opens
    /// it again.
    ToggleQueue(Target),
    RemoveQueued(Target, QueueEntry),
    /// Drops what another agent or the CLI queued for this chat's agent.
    RemoveWaitingWork(Target, uuid::Uuid),
    /// What the daemon said of that, or why it wasn't dropped.
    WaitingWorkRemoved(Target, uuid::Uuid, Result<(), String>),
    /// Hands everything the provider holds queued to the running turn now,
    /// without stopping its subagents.
    SendQueuedNow(Target),
    /// The send key pressed with nothing typed while messages wait: what
    /// [`Self::SendQueuedNow`] does. Text typed since is sent in this mode.
    SendQueueByKey(Target, PromptMode),
    /// Puts away the notice that messages a provider was holding when it
    /// stopped are back in the composer.
    DismissRestoredWaiting(Target),
    /// Copies the messages that notice says stayed out of the composer, as
    /// they were queued.
    CopyLeftOutMessages(Target),
    /// Puts away the composer's note of something that didn't happen.
    DismissComposerNote(Target),
    /// What the person decides about a conversation that waits for usage.
    ChangeLimitWait(Target, crate::terminal_ipc::named::LimitWaitChange),
    /// What the daemon says such a conversation waits for, by the question it
    /// answers.
    LimitWaitRead(
        Target,
        Arc<()>,
        Result<Option<crate::terminal_ipc::named::LimitWaitsReply>, String>,
    ),
    /// That answer is late, so a limit is said without it.
    LimitAnswerLate(Target, Arc<()>),
    /// What the daemon says waits for agents, as others gave it to them.
    WaitingWorkRead(Vec<waiting_work::Answer>),
    /// The provider took a side question, by its identifier, or refused it.
    SideQuestionSent(Target, String, Result<(), String>),
    SideQuestionExpired(Target, String),
    DismissSideQuestion(Target),
    CopySideAnswer(Target),
    ToggleSideQuestionHistory(Target),
    RetrySideQuestion(Target),
    /// Moves a draft just opened on a provider Accounts finds missing, if it
    /// is still untouched.
    MoveDraftOffMissingProvider(Target),
    /// The microphone or its shortcut: start dictating, or stop.
    Dictate(Target),
    /// Stop dictating and keep what was said.
    DictationStop(Target),
    /// Stop dictating and take back what this dictation wrote.
    DictationDiscard(Target),
    /// Agree to download the speech model.
    DictationDownload(Target),
    /// Put away dictation's question or its note that it is ready.
    DictationDismiss(Target),
    DictationCancelDownload,
    /// Download or remove a speech model from Settings.
    DictationInstall(&'static str),
    DictationRemove(&'static str),
    DictationUpdate(crate::dictation::Update),
    /// Let the dictation helper go if nothing has used it since.
    DictationIdle(u64),
    /// A session waits for the helper to end it, and the helper has sent
    /// no result since its `u64`th for as long as it may take.
    DictationOverdue(u64),
    ComposerActions(Target, bool),
    /// What the reader has typed into the `+` menu's search.
    ComposerActionsQuery(Target, String),
    /// Down or, when true, Up in the `+` menu's search: marks another row for
    /// Enter to take.
    ComposerActionsStep(Target, bool),
    /// The pointer came over a row of the `+` menu while its search has the
    /// keyboard: marks that row for Enter to take.
    ComposerActionsPoint(Target, widget::Id),
    /// Enter in the `+` menu's search: the row it marks.
    ComposerActionsSubmit(Target),
    /// The `+` menu's search took the keyboard or lost it.
    ComposerSearchFocus(Target, bool),
    /// A command or skill chosen from the `+` menu, by the text slash
    /// completion would put in the draft for it.
    ComposerName(Target, String),
    BranchPicker(Target, bool),
    /// Asks the agent to cancel scheduled work: the provider offers no
    /// other way to.
    StopScheduled(Target, view::ScheduleStop),
    /// Stops one command the agent left running, by the row that started it.
    StopTask(Target, String),
    /// How that Stop, pressed at the instant given, went.
    TaskStopFinished(Target, String, Instant, chat::TaskStop),
    /// The command has had time enough to go since that Stop.
    TaskStopOverdue(Target, String, Instant),
    /// Whether one command can be stopped alone is known, where it wasn't.
    TaskStopsKnown(Target),
    /// Whether the chat can start again where its provider stopped by itself,
    /// where the daemon said.
    AfterStopKnown(Target, Option<bool>),
    /// Runs a job or wakeup that came due while the agent had exited, as
    /// soon as the conversation can take it.
    RunMissed(Target, view::ScheduleStop),
    /// Shows one scheduled run's details beneath its row in the inspector,
    /// or none.
    ScheduleShown(Target, Option<view::ScheduleStop>),
    ChangesPicker(Target, bool),
    ChangeFiles(Target, Option<chat::FileChangeKey>),
    ChangeSelect(Target, chat::FileChangeKey),
    ChangeBack(Target),
    ChangePatches(Target, Option<chat::FilePatchCursor>),
    ChangePatch(Target, usize),
    /// Opens a file's edit directly in an editor/diff pane beside the chat.
    OpenEdit(Target, chat::FileChangeKey, String, String),
    /// Reveals the chat pane's inspector Changes list for an exchange that
    /// edited more files than fit inline.
    ReviewTurnEdits(Target),
    /// Shows every edit card of the exchange whose group has this key, or
    /// only its first few again.
    UnfoldEdits(Target, String, bool),
    /// A fold opened, or more of the patch asked for, in the selected patch.
    ChangePatchView(Target, patch_view::Event),
    /// A reply, with a page's patches read for drawing in the syntax theme
    /// the request was sent in.
    ChangesLoaded(
        Target,
        u64,
        Result<chat::FileChangeReply, String>,
        Arc<[patch_view::PatchModel]>,
        crate::settings::SyntaxTheme,
    ),
    /// The colours of an opened step's texts, which opened plain while the
    /// grammars loaded.
    DetailColoured(Target, String, Arc<[tool_text::Coloured]>),
    /// The shown page's patches, coloured again in a changed syntax theme.
    ChangesRecoloured(
        Target,
        u64,
        Arc<[patch_view::PatchModel]>,
        crate::settings::SyntaxTheme,
    ),
    Files(
        Target,
        file_suggestions::Request,
        Result<file_suggestions::ReadResult, file_suggestions::ReadError>,
    ),
    Find(Target, String),
    /// Keystrokes typed into the chat Find bar, debounced before starting a
    /// search so rapid typing echoes without rebuilding transcript highlights.
    FindInput(Target, String),
    /// Fires when the Find debounce window elapses for a given typing epoch.
    FindDebounced(Target, u64),
    /// Back to the match before where it says so, or on to the next: through
    /// those in one message, then to the next newer or older one.
    FindNext(Target, bool),
    /// To the next newer message with a match, or the next older one, with an
    /// arrow key, which opens the list of matches.
    FindArrow(Target, bool),
    /// Takes the match the list is at, or goes on to the next one.
    FindEnter(Target),
    /// Goes to the listed match in this item.
    FindChoose(Target, String),
    /// Lists the matches in commands and their output too.
    FindSteps(Target),
    FindListScrolled(Target, iced::mouse::ScrollDelta),
    /// The transcript under Find is drawn at another size.
    FindRoomChanged(Target, iced::Size, f32),
    /// It has kept that size for a moment.
    FindRoomSettled(Target),
    FindAvailable,
    FindRetry(Target),
    FindGroups(Target, u64, u64, u64, Option<find_navigation::RawResult>),
    /// What the daemon found beyond the loaded window, by the search's epoch.
    FindWhole(
        Target,
        u64,
        find_navigation::whole::Ask,
        Option<Result<Option<Box<chat::find::Found>>, String>>,
    ),
    /// Goes on toward the turn that filed a candidate, by the ticket of the
    /// press that asked, with what the daemon said of where it is.
    SeekFiledTurn(u64, Option<Result<Option<Box<chat::find::Found>>, String>>),
    /// Goes on toward the place kept over a reconnect, with what the daemon
    /// said of where it is.
    SeekKeptPlace(Target, Option<kept_place::Answer>),
    /// The first and last item on screen, where a search starts from.
    FindFrom(Target, Option<(String, String)>),
    /// Where the person's own message beyond the loaded window is, by the
    /// reader's trip it was looked for on.
    OwnMessage(
        Target,
        u64,
        chat::find::Side,
        Result<Option<Box<chat::find::Found>>, String>,
    ),
    FindTryAgain(Target),
    FindHighlight(Target, u64),
    FindHighlighted(
        Target,
        u64,
        Arc<AtomicBool>,
        Option<find_navigation::HighlightResult>,
    ),
    SelectionRequested(Target, Option<selection::CopyRequest>),
    SelectionPrepared(Target, selection::Prepared),
    /// Copies what is selected in the transcript, or quotes it in the message.
    TakeSelection(Target, selection::Purpose),
    /// Copies a link's address, or the full path of the file it names.
    CopyLink(Target, markdown::Uri),
    /// Puts words of the conversation in the message, to write about.
    QuoteWords(Target, String),
    FindResume(Target, find_navigation::Intent),
    FindExpired(Target, find_navigation::Intent),
    FindIndexed(
        Target,
        find_navigation::Intent,
        find_navigation::DocumentEpoch,
        Arc<AtomicBool>,
        Option<find_navigation::CatalogResult>,
    ),
    FindLocated(
        Target,
        find_navigation::Intent,
        find_navigation::DocumentEpoch,
        Option<scroll::LogicalLocation>,
    ),
    /// Closes Find and stays at the match.
    CloseFind(Target),
    /// Closes Find and goes back to where the reader was before it moved
    /// them.
    LeaveFind(Target),
    Tick,
    /// Time has passed: reread "5 min ago" and the like where one is due.
    RelabelTimes,
    /// Time has passed: project the channel rows again if a loop mark's run
    /// has come due or its work has lapsed.
    SchedulesDue,
    ClearCopied(Target, Instant),
    DropHover(Target, bool),
    Attach(Target),
    Attached(
        attachment_inserts::Work<draft_input::Chooser>,
        Result<Option<Vec<PathBuf>>, String>,
    ),
    /// Files or text dropped on the conversation.
    Dropped(Target, file_drop::Payload),
    RemoveAttachment(Target, usize, Removal),
    /// Puts quoted lines in the draft.
    Quote(Target, String),
    /// Takes the draft's `index`th quoted lines off it.
    RemoveQuote(Target, usize, Removal),
    /// Shows the lines of the draft's `index`th quote, or folds them again.
    ToggleQuote(Target, usize),
    /// Shows the lines of a quote in a message not yet in the conversation,
    /// or folds them again.
    ToggleLocalQuote(Target, u64, usize),
    /// Undo in the composer, or redo when `true`.
    ComposerUndo(Target, bool),
    /// The composer's selection is about to be copied or cut.
    ComposerCopied(Target),
    /// Copies what is selected in the composer, or cuts it when `true`.
    CopyFromComposer(Target, bool),
    /// Opens the tray's `index`th image in the image viewer.
    OpenAttachment(Target, usize),
    /// The full-size pixels of a draft image the tray asked to open.
    AttachmentOpened(Target, uuid::Uuid, images::Loaded),
    Model(Target, String),
    Reasoning(Target, String, Option<String>),
    /// Changes the permission mode. New chats of the agent start in it too,
    /// unless a default was made, where the last field is `true`: the person
    /// chose it in the mode menu, not for this chat only, as plan mode is.
    PermissionMode(Target, String, bool),
    /// Lets this read-only Codex chat, and no other, edit files, if that still
    /// changes nothing else about its permissions.
    AllowEdits(Target),
    PermissionRetry(Target, String),
    PermissionDismiss(Target, String),
    PermissionPage(Target, permissions::Page),
    /// Starts new chats with this one's choices, from the menu they were
    /// made in.
    MakeDefault(Target, DefaultPart),
    RemoveDefault(Target, DefaultPart),
    /// Opens Settings where an agent is turned on and off.
    OpenAgentSettings,
    PermissionRuleText(Target, String),
    PermissionBehavior(Target, chat::PermissionBehavior),
    PermissionEnvironmentText(Target, String),
    PermissionSetting(Target, chat::PermissionSettingsUpdate),
    Field(Target, String, String, String),
    /// What a pending request would change, read to be drawn on its card.
    RequestRead(
        Target,
        u64,
        Arc<[super::request_card::Drawn]>,
        crate::settings::SyntaxTheme,
    ),
    /// The pending requests' cards have stood still long enough to answer.
    RequestsSettled(Target),
    /// Shows more of one file's change on a request's card.
    RequestFile(Target, u64, usize, super::request_card::FileEvent),
    /// The end of the request on this card was on screen.
    RequestEndSeen(Target, u64),
    /// Opens the file that holds what a request's card is too small for.
    OpenRequestWhole(Target, u64),
    /// Has the message in the composer ask for changes to the plan that waits.
    AskForChangesWithDraft(Target),
    /// Opens the box for the note a refusal of this request can carry, or
    /// puts it away with what was written.
    DenialNote(Target, String, bool),
    /// Closes that box and keeps what was written in it.
    CloseDenialNote(Target, String),
    /// Moves the keyboard from the composer to the first request that waits.
    FocusRequest(Target),
    /// Refuses the request on this card, as its own refusing answer does.
    RefuseRequest(Target, u64),
    /// Shows the other answers of a request's card, or puts them away.
    RequestChoices(Target, Option<super::request_card::OpenChoices>),
    /// What on this card's answers has the keyboard, if anything.
    RequestKeyboard(Target, u64, Option<super::request_keys::CardFocus>),
    /// Scrolls the answer with the keyboard into view.
    RevealRequestAnswer(Target),
    /// Escape closed the card of a link in the conversation, so a second
    /// press of it neither refuses a request nor stops the turn.
    LinkCardClosed(Target),
    /// A key that must not answer a request or act in its place: one held
    /// down, pressed with others, or pressed again right after it did.
    RequestKeyIgnored,
    /// A control that had the keyboard went and the composer has it, which
    /// ignores a second press of the same key until it hears it is time.
    ComposerRests,
    Choice(Target, String, String, String),
    Answer(Box<AnswerSubmission>),
    /// Turns answering its prompts off, or back on, for the conversation
    /// `Target` shows, for whichever automation answers them.
    PromptAnswering(Target, bool),
    /// Chooses a drawn row for its draft and token. Enter can still do its
    /// ordinary action if that same token has already been spelled out.
    Complete(Target, completion::Choice, Option<Box<Action>>),
    AcceptSuggestion(Target, chat::PromptSuggestion),
    /// Asks a conversation whose last turn ended without an outcome to
    /// check its work and carry on, as a message from the reader.
    CheckAndContinue(Target),
    /// Sends the reader's last message again, after the sign-in that kept it
    /// from being answered was renewed.
    SendUnanswered(Target),
    /// Asks the agent to carry on after an error ended its reply.
    TryAgain(Target),
    /// Moves the completion highlight down, or up when `false`.
    CompletionMove(Target, bool),
    /// Sends the completion list away until the reader types again.
    CompletionDismiss(Target),
    HandoffFinished(Target, Result<Box<TerminalSession>, chat::StartFailure>),
    CloseFinished(Target, Result<(), String>),
    HeldCloseFinished(Target, Box<chat::Session>, Result<(), String>),
    FreshCloseFinished(
        Target,
        Box<chat::Session>,
        Box<chat::Session>,
        Result<(), String>,
    ),
    /// The daemon recorded a private pane's new draft, under this ID.
    LocalFreshRecorded(
        Target,
        Box<chat::Session>,
        Box<chat::Session>,
        Result<TerminalId, String>,
    ),
    ToggleBlockedDetails(CardId, Box<chat::Session>),
    CopyBlockedDetails(CardId, Box<chat::Session>),
    /// Copies the unsent message an unreachable agent's card would discard.
    CopyBlockedDraft(CardId, Box<chat::Session>),
    /// The processes of an unreachable agent's conversation the daemon
    /// proved still running.
    UnnamedAgentRunning(
        CardId,
        Box<chat::Session>,
        Vec<crate::terminal::ipc::ProcessStart>,
    ),
    /// What ending an unreachable agent's processes, before its card
    /// closes, left running.
    UnnamedAgentEnded(
        CardId,
        Box<chat::Session>,
        Result<Vec<crate::terminal::ipc::LostProcess>, String>,
    ),
    /// Asks the daemon what still runs for a conversation whose Close it
    /// refused.
    AskCloseHolders(Target, Box<chat::Session>),
    /// What still runs for a conversation whose Close was refused.
    CloseHolders(
        Target,
        Box<chat::Session>,
        Result<Vec<crate::terminal::ipc::LostProcess>, String>,
    ),
    /// Ends what the daemon proves still runs for the conversation, then
    /// closes it again.
    EndCloseHolders(Target),
    CloseHoldersEnded(
        Target,
        Box<chat::Session>,
        Result<Vec<crate::terminal::ipc::LostProcess>, String>,
    ),
    DismissCloseRefusal(Target),
    /// Reopens a conversation whose close the daemon refused after its pane
    /// left, on a pane that says why.
    ReopenRefusedClose(TerminalId),
    /// Asks again to stop a conversation whose close the daemon refused after
    /// its pane left.
    StopRefusedChat(TerminalId),
    /// Puts away the notice of a refused close, leaving the conversation
    /// where it is.
    DismissCloseFailure(TerminalId),
    /// Stop waiting for the computer of a conversation closed while it was
    /// away, leaving the conversation running there.
    KeepRunningParkedStop(TerminalId),
    /// Try again a stop whose device didn't answer, while that device's
    /// health still says it answers.
    RetryParkedStop(Target, u64),
    /// Hide the notice of a stop that waits for its computer and may
    /// already have been sent. It still settles when that computer answers.
    DismissParkedStop(TerminalId),
    /// Native viewport geometry and, for deliberate navigation, its direction.
    /// A collapsed page can fit at both edges; geometry cannot choose its next page.
    Scrolled(Target, Option<String>, view::Scroll, Option<view::Page>),
    HistoryViewportChanged(Target),
    /// The page for space on screen has had its time to arrive.
    HistorySpaceDue(Target, revised::Stamp),
    RetryHistory(Target),
    /// Opens or closes the model search.
    ModelPicker(Target, bool),
    PermissionPicker(Target, bool),
    /// Opens the permissions from the footer's blocked-permissions control,
    /// or closes them.
    ResolvePermissions(Target),
    /// Escape or Close closed the open account, model or permission picker:
    /// focus goes back to where it was when the picker opened.
    DismissPicker(Target, widget::Id),
    ModelQuery(Target, String),
    /// What is typed into the open account choice's search.
    AccountQuery(Target, String),
    /// Lists one provider's models in the open model picker, without
    /// choosing anything.
    ModelRail(Target, Provider),
}

impl std::fmt::Debug for Action {
    /// The variant's name alone, so diagnostics such as the UI trace can tell
    /// the actions apart. App-message diagnostics must never expose secret
    /// answers, composer text, attachment paths, or provider authorization
    /// URLs, so no payload is formatted.
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.name())
    }
}

impl Action {
    /// What the action confines itself to, when it never touches the
    /// workspace beyond the facts [`ProjectionInputs`] holds.
    ///
    /// These are a conversation's wakes and the results of the background
    /// work they start. An account report changes the window's accounts, so
    /// its wake is not among them.
    pub(in crate::app) fn local_scope(&self) -> Option<LocalScope> {
        match self {
            Self::Wake(_, Wake::AccountUsage) => None,
            Self::Wake(target, _)
            | Self::SavedViewOpened(target, _)
            | Self::PageWaited(target)
            | Self::FlowRequest(target, ..)
            | Self::FlowReady(target, ..)
            | Self::LogicalProseRead(target, ..)
            | Self::LogicalProsePrefix(target, ..)
            | Self::MarkdownPrepared(target, ..)
            | Self::DetailColoured(target, ..)
            | Self::LocalPromptPrepared(target, ..)
            | Self::DraftPermissionResolved(target, ..)
            | Self::DraftModelConfigured(target, ..)
            | Self::ThumbnailLoaded(target, ..)
            | Self::FindGroups(target, ..)
            | Self::FindWhole(target, ..)
            | Self::FindFrom(target, ..)
            | Self::SeekKeptPlace(target, ..)
            | Self::OwnMessage(target, ..)
            | Self::FindRoomChanged(target, ..)
            | Self::FindRoomSettled(target)
            | Self::FindInput(target, ..)
            | Self::FindDebounced(target, ..)
            | Self::FindHighlight(target, ..)
            | Self::FindHighlighted(target, ..)
            | Self::SelectionRequested(target, ..)
            | Self::SelectionPrepared(target, ..)
            | Self::FindResume(target, ..)
            | Self::FindExpired(target, ..)
            | Self::FindIndexed(target, ..)
            | Self::FindLocated(target, ..)
            // Typing, caret moves and scrolling arrive at input rate.
            | Self::Composer(target, ..)
            | Self::ReadComposer(target, ..)
            | Self::ComposerCursor(target, ..)
            | Self::Files(target, ..)
            | Self::Scrolled(target, ..)
            | Self::HistoryViewportChanged(target)
            | Self::HistorySpaceDue(target, _)
            | Self::CompletionMove(target, ..)
            | Self::DropHover(target, ..)
            | Self::ClearCopied(target, ..)
            // A read mark that couldn't be saved says so in its chat.
            | Self::UpdatesAcknowledged(target, ..)
            | Self::ImageKeyboard(target, _)
            // A wheel turn over the viewer reports its zoom at input rate.
            | Self::ImageZoomed(images::ViewerHost::Pane(target), _) => {
                Some(LocalScope::Card(target.card))
            }
            // Asking changes nothing, and an answer changes only what the
            // panes waiting on it say; releasing them is its own action.
            Self::PreparationAvailable
            | Self::FlowAvailable
            | Self::MathRendered
            | Self::EditPreviewsRead
            | Self::FindAvailable
            | Self::RefreshDraftPermissions
            | Self::ChatCloseAcknowledgementsFinished { .. }
            | Self::RetryChatCloseAcknowledgements(..)
            | Self::UpdateRecoveryAnswered(..)
            | Self::UpdateRecoveryDue
            // Each step only looks whether the turn is there yet, or scrolls to
            // it.
            | Self::SeekFiledTurn(..) => {
                Some(LocalScope::Visible)
            }
            _ => None,
        }
    }

    /// The variant's name, which carries none of its payload.
    pub(in crate::app) fn name(&self) -> &'static str {
        match self {
            Self::PreparationAvailable => "PreparationAvailable",
            Self::RelabelTimes => "RelabelTimes",
            Self::SchedulesDue => "SchedulesDue",
            Self::Dictate(..) => "Dictate",
            Self::DictationStop(..) => "DictationStop",
            Self::DictationDiscard(..) => "DictationDiscard",
            Self::DictationDownload(..) => "DictationDownload",
            Self::DictationDismiss(..) => "DictationDismiss",
            Self::DictationCancelDownload => "DictationCancelDownload",
            Self::DictationInstall(..) => "DictationInstall",
            Self::DictationRemove(..) => "DictationRemove",
            Self::DictationUpdate(..) => "DictationUpdate",
            Self::DictationIdle(..) => "DictationIdle",
            Self::DictationOverdue(..) => "DictationOverdue",
            Self::UpdateRecoveryAnswered(..) => "UpdateRecoveryAnswered",
            Self::UpdateRecoveryDue => "UpdateRecoveryDue",
            Self::ReattachDue(_) => "ReattachDue",
            Self::UpdateRecoveryReady => "UpdateRecoveryReady",
            Self::SendAgain(..) => "SendAgain",
            Self::ReopenStopped(..) => "ReopenStopped",
            Self::FlowAvailable => "FlowAvailable",
            Self::MathRendered => "MathRendered",
            Self::EditPreviewsRead => "EditPreviewsRead",
            Self::FlowRequest(..) => "FlowRequest",
            Self::FlowReady(..) => "FlowReady",
            Self::DraftModel(..) => "DraftModel",
            Self::ChooseAccount(..) => "ChooseAccount",
            Self::NewChatOnAvailableAccount(..) => "NewChatOnAvailableAccount",
            Self::MoveDraftToNewChat(..) => "MoveDraftToNewChat",
            Self::RecoverAccount(..) => "RecoverAccount",
            Self::RestoreAccount(..) => "RestoreAccount",
            Self::AccountRestored(..) => "AccountRestored",
            Self::DraftSkills(..) => "DraftSkills",
            Self::DraftCommands(..) => "DraftCommands",
            Self::DraftPermissionResolved(..) => "DraftPermissionResolved",
            Self::DraftModelConfigured(..) => "DraftModelConfigured",
            Self::RefreshDraftPermissions => "RefreshDraftPermissions",
            Self::AccountPicker(..) => "AccountPicker",
            Self::ScopePicker(..) => "ScopePicker",
            Self::ScopeQuery(..) => "ScopeQuery",
            Self::ChooseProject(..) => "ChooseProject",
            Self::OpenProjectFolder(..) => "OpenProjectFolder",
            Self::ChooseDevice(..) => "ChooseDevice",
            Self::ConnectDevice(..) => "ConnectDevice",
            Self::DeviceWindowOpened(..) => "DeviceWindowOpened",
            Self::ChatHandedOver(..) => "ChatHandedOver",
            Self::KeepChatHere(..) => "KeepChatHere",
            Self::ReceiveNewChat => "ReceiveNewChat",
            Self::DispatchQueued(..) => "DispatchQueued",
            Self::RestoredPromptHistory(..) => "RestoredPromptHistory",
            Self::CancelQueued(..) => "CancelQueued",
            Self::RetryRefusedView(..) => "RetryRefusedView",
            Self::Switch(..) => "Switch",
            Self::CodexEnded(..) => "CodexEnded",
            Self::Ready(..) => "Ready",
            Self::SavedViewOpened(..) => "SavedViewOpened",
            Self::PageWaited(..) => "PageWaited",
            Self::ReopeningReady(..) => "ReopeningReady",
            Self::ReadyAfterExitedQueue(..) => "ReadyAfterExitedQueue",
            Self::AccountCommitted(..) => "AccountCommitted",
            Self::UpgradeCommitted(..) => "UpgradeCommitted",
            Self::ReopeningCommitted(..) => "ReopeningCommitted",
            Self::ReopeningExpired(..) => "ReopeningExpired",
            Self::ResumeCommitted(..) => "ResumeCommitted",
            Self::RetainedCopyCommitted(..) => "RetainedCopyCommitted",
            Self::Retired(..) => "Retired",
            Self::FirstSendRollbackRead(..) => "FirstSendRollbackRead",
            Self::ChatCloseAccepted(..) => "ChatCloseAccepted",
            Self::ChatCloseOutcome(..) => "ChatCloseOutcome",
            Self::ChatCloseAcknowledgementsFinished { .. } => "ChatCloseAcknowledgementsFinished",
            Self::RetryChatCloseAcknowledgements(..) => "RetryChatCloseAcknowledgements",
            Self::ReturnedLocally(..) => "ReturnedLocally",
            Self::Wake(..) => "Wake",
            Self::OpeningName(..) => "OpeningName",
            Self::RetryOpeningName(..) => "RetryOpeningName",
            Self::MuseTitles(..) => "MuseTitles",
            Self::UpdatesAcknowledged(..) => "UpdatesAcknowledged",
            Self::Reconnect(..) => "Reconnect",
            Self::Retry(..) => "Retry",
            Self::DraftStartCheckpointed(..) => "DraftStartCheckpointed",
            Self::DeviceDraftStartPermissionChecked(..) => "DeviceDraftStartPermissionChecked",
            Self::LocalDraftStartPermissionChecked(..) => "LocalDraftStartPermissionChecked",
            Self::ProjectTrustChecked(..) => "ProjectTrustChecked",
            Self::ProjectTrustListed(..) => "ProjectTrustListed",
            Self::AnswerProjectTrust(..) => "AnswerProjectTrust",
            Self::UseProjectPayer(..) => "UseProjectPayer",
            Self::ProjectPayerKept(..) => "ProjectPayerKept",
            Self::ResumeSaved(..) => "ResumeSaved",
            Self::HistoryResumeCheckpointed(..) => "HistoryResumeCheckpointed",
            Self::CopyClosedDraft(..) => "CopyClosedDraft",
            Self::DiscardClosedDraft(..) => "DiscardClosedDraft",
            Self::SignIn(..) => "SignIn",
            Self::ResumeAfterSignIn(..) => "ResumeAfterSignIn",
            Self::StartFresh(..) => "StartFresh",
            Self::FreshCloseFinished(..) => "FreshCloseFinished",
            Self::LocalFreshRecorded(..) => "LocalFreshRecorded",
            Self::ToggleBlockedDetails(..) => "ToggleBlockedDetails",
            Self::CopyBlockedDetails(..) => "CopyBlockedDetails",
            Self::CopyBlockedDraft(..) => "CopyBlockedDraft",
            Self::UnnamedAgentRunning(..) => "UnnamedAgentRunning",
            Self::UnnamedAgentEnded(..) => "UnnamedAgentEnded",
            Self::Composer(..) => "Composer",
            Self::ReadComposer(..) => "ReadComposer",
            Self::ComposerUp(..) => "ComposerUp",
            Self::ComposerCursor(..) => "ComposerCursor",
            Self::Paste(..) => "Paste",
            Self::PastedImage(..) => "PastedImage",
            Self::PastedText(..) => "PastedText",
            Self::PastedPlainText(..) => "PastedPlainText",
            Self::PasteRefused(..) => "PasteRefused",
            Self::ImageSaved(..) => "ImageSaved",
            Self::AttachmentsPrepared(..) => "AttachmentsPrepared",
            Self::DropPrepared(..) => "DropPrepared",
            Self::AttachmentProgress(..) => "AttachmentProgress",
            Self::CancelAttachmentTransfers(..) => "CancelAttachmentTransfers",
            Self::RetryUnsentAttachments(..) => "RetryUnsentAttachments",
            Self::DiscardUnsentAttachments(..) => "DiscardUnsentAttachments",
            Self::Submit(..) => "Submit",
            Self::RoutingUsageReady(..) => "RoutingUsageReady",
            Self::RoutingUsageTimedOut(..) => "RoutingUsageTimedOut",
            Self::CapacityRouted(..) => "CapacityRouted",
            Self::SubmitControl(..) => "SubmitControl",
            Self::SubmitDraftWithPermission(..) => "SubmitDraftWithPermission",
            Self::HistoryOlder(..) => "HistoryOlder",
            Self::HistoryNewer(..) => "HistoryNewer",
            Self::AppendProviderDraft(..) => "AppendProviderDraft",
            Self::Command(..) => "Command",
            Self::Interrupt(..) => "Interrupt",
            Self::DisarmInterrupt(..) => "DisarmInterrupt",
            Self::StopOverdue(..) => "StopOverdue",
            Self::CancelAutomaticSend(..) => "CancelAutomaticSend",
            Self::CommandFinished(..) => "CommandFinished",
            Self::StopCameLate(..) => "StopCameLate",
            Self::ProviderParkedBeforeSend(..) => "ProviderParkedBeforeSend",
            Self::UnconfirmedBecame(..) => "UnconfirmedBecame",
            Self::AskDeliveringAgain(..) => "AskDeliveringAgain",
            Self::RetryUnconfirmed(..) => "RetryUnconfirmed",
            Self::DismissUnconfirmed(..) => "DismissUnconfirmed",
            Self::CommandsDue(..) => "CommandsDue",
            Self::Toggle(..) => "Toggle",
            Self::ToggleTurn(..) => "ToggleTurn",
            Self::OpenTurn(..) => "OpenTurn",
            Self::ToggleFold(..) => "ToggleFold",
            Self::PlanFinished(..) => "PlanFinished",
            Self::SelectSubagent(..) => "SelectSubagent",
            Self::AgentsHover(..) => "AgentsHover",
            Self::AgentsFinished(..) => "AgentsFinished",
            Self::AgentsMore(..) => "AgentsMore",
            Self::OpenStartedAgent(..) => "OpenStartedAgent",
            Self::OpenAutomation(..) => "OpenAutomation",
            Self::AutomationsMore(..) => "AutomationsMore",
            Self::OpenAutomations(..) => "OpenAutomations",
            Self::ShowInInspector(..) => "ShowInInspector",
            Self::SearchType(..) => "SearchType",
            Self::SearchFocused(..) => "SearchFocused",
            Self::ToggleFailure(..) => "ToggleFailure",
            Self::ContinueOn(..) => "ContinueOn",
            Self::ContinuedOn(..) => "ContinuedOn",
            Self::ToggleContinueOn(..) => "ToggleContinueOn",
            Self::CopyFailure(..) => "CopyFailure",
            Self::FailureCopied(..) => "FailureCopied",
            Self::Unfold(..) => "Unfold",
            Self::OpenSession(..) => "OpenSession",
            Self::OpenAgent(..) => "OpenAgent",
            Self::OpenChangedBot(..) => "OpenChangedBot",
            Self::UnstartedAgentRead { .. } => "UnstartedAgentRead",
            Self::SessionResolved(..) => "SessionResolved",
            Self::SessionLinkOpened(..) => "SessionLinkOpened",
            Self::SessionLinkWindowBackend(..) => "SessionLinkWindowBackend",
            Self::SessionLinkToken(..) => "SessionLinkToken",
            Self::Copy(..) => "Copy",
            Self::CopyMessage(..) => "CopyMessage",
            Self::EditInNewChat(..) => "EditInNewChat",
            Self::EditedAnswered(..) => "EditedAnswered",
            Self::EditsKnown(..) => "EditsKnown",
            Self::CopyStep(..) => "CopyStep",
            Self::MessageCopied(..) => "MessageCopied",
            Self::LogicalProseRead(..) => "LogicalProseRead",
            Self::LogicalProsePrefix(..) => "LogicalProsePrefix",
            Self::MarkdownPrepared(..) => "MarkdownPrepared",
            Self::LocalPromptPrepared(..) => "LocalPromptPrepared",
            Self::RetryMarkdown(..) => "RetryMarkdown",
            Self::OpenUrl(..) => "OpenUrl",
            Self::OpenArtifact(..) => "OpenArtifact",
            Self::OpenDocument(..) => "OpenDocument",
            Self::OpenSharedDocument(..) => "OpenSharedDocument",
            Self::OpenSharedUrl(..) => "OpenSharedUrl",
            Self::OpenDocumentFrom(..) => "OpenDocumentFrom",
            Self::OpenChangedFile(..) => "OpenChangedFile",
            Self::OpenHeldEdit => "OpenHeldEdit",
            Self::ChangedFileResolved(..) => "ChangedFileResolved",
            Self::OpenImage(..) => "OpenImage",
            Self::LoadImage(..) => "LoadImage",
            Self::ImageLoaded(..) => "ImageLoaded",
            Self::OpenImageExternally(..) => "OpenImageExternally",
            Self::OpenAttachedFile(..) => "OpenAttachedFile",
            Self::LoadFigure(..) => "LoadFigure",
            Self::FigureLoaded(..) => "FigureLoaded",
            Self::LoadPagePreview(..) => "LoadPagePreview",
            Self::PagePreviewLoaded(..) => "PagePreviewLoaded",
            Self::RecheckPagePreview(..) => "RecheckPagePreview",
            Self::ProbeFigures(..) => "ProbeFigures",
            Self::FiguresProbed(..) => "FiguresProbed",
            Self::MakeImageRoom => "MakeImageRoom",
            Self::RecheckFigure(..) => "RecheckFigure",
            Self::FigureOutOfSight => "FigureOutOfSight",
            Self::Figure(..) => "Figure",
            Self::ThumbnailLoaded(..) => "ThumbnailLoaded",
            Self::FocusImage(..) => "FocusImage",
            Self::ImageKeyboard(..) => "ImageKeyboard",
            Self::CloseImage(..) => "CloseImage",
            Self::ImageNext(..) => "ImageNext",
            Self::ViewerLoaded(..) => "ViewerLoaded",
            Self::ResumeImageViewer(..) => "ResumeImageViewer",
            Self::ImageFit(..) => "ImageFit",
            Self::ImageZoom(..) => "ImageZoom",
            Self::ImageZoomed(..) => "ImageZoomed",
            Self::ImageExternal(..) => "ImageExternal",
            Self::Image(..) => "Image",
            Self::ImageCopied(..) => "ImageCopied",
            Self::ImageWritten(..) => "ImageWritten",
            Self::TextWritten(..) => "TextWritten",
            Self::CopySaid(..) => "CopySaid",
            Self::CopyLiteral(..) => "CopyLiteral",
            Self::CopySharedCode(..) => "CopySharedCode",
            Self::CopyQueued(..) => "CopyQueued",
            Self::Latest(..) => "Latest",
            Self::JumpToLatest(..) => "JumpToLatest",
            Self::TakeBackQueued(..) => "TakeBackQueued",
            Self::TakeBackAllQueued(..) => "TakeBackAllQueued",
            Self::ToggleQueue(..) => "ToggleQueue",
            Self::RemoveQueued(..) => "RemoveQueued",
            Self::RemoveWaitingWork(..) => "RemoveWaitingWork",
            Self::WaitingWorkRemoved(..) => "WaitingWorkRemoved",
            Self::SendQueuedNow(..) => "SendQueuedNow",
            Self::SendQueueByKey(..) => "SendQueueByKey",
            Self::DismissRestoredWaiting(..) => "DismissRestoredWaiting",
            Self::CopyLeftOutMessages(..) => "CopyLeftOutMessages",
            Self::DismissComposerNote(..) => "DismissComposerNote",
            Self::ChangeLimitWait(..) => "ChangeLimitWait",
            Self::LimitWaitRead(..) => "LimitWaitRead",
            Self::LimitAnswerLate(..) => "LimitAnswerLate",
            Self::WaitingWorkRead(..) => "WaitingWorkRead",
            Self::SideQuestionSent(..) => "SideQuestionSent",
            Self::SideQuestionExpired(..) => "SideQuestionExpired",
            Self::DismissSideQuestion(..) => "DismissSideQuestion",
            Self::CopySideAnswer(..) => "CopySideAnswer",
            Self::ToggleSideQuestionHistory(..) => "ToggleSideQuestionHistory",
            Self::RetrySideQuestion(..) => "RetrySideQuestion",
            Self::MoveDraftOffMissingProvider(..) => "MoveDraftOffMissingProvider",
            Self::ComposerActions(..) => "ComposerActions",
            Self::ComposerActionsQuery(..) => "ComposerActionsQuery",
            Self::ComposerActionsStep(..) => "ComposerActionsStep",
            Self::ComposerActionsPoint(..) => "ComposerActionsPoint",
            Self::ComposerActionsSubmit(..) => "ComposerActionsSubmit",
            Self::ComposerSearchFocus(..) => "ComposerSearchFocus",
            Self::ComposerName(..) => "ComposerName",
            Self::BranchPicker(..) => "BranchPicker",
            Self::StopScheduled(..) => "StopScheduled",
            Self::StopTask(..) => "StopTask",
            Self::TaskStopFinished(..) => "TaskStopFinished",
            Self::TaskStopOverdue(..) => "TaskStopOverdue",
            Self::TaskStopsKnown(..) => "TaskStopsKnown",
            Self::AfterStopKnown(..) => "AfterStopKnown",
            Self::RunMissed(..) => "RunMissed",
            Self::ScheduleShown(..) => "ScheduleShown",
            Self::ChangesPicker(..) => "ChangesPicker",
            Self::ChangeFiles(..) => "ChangeFiles",
            Self::ChangeSelect(..) => "ChangeSelect",
            Self::ChangeBack(..) => "ChangeBack",
            Self::ChangePatches(..) => "ChangePatches",
            Self::ChangePatch(..) => "ChangePatch",
            Self::OpenEdit(..) => "OpenEdit",
            Self::ReviewTurnEdits(..) => "ReviewTurnEdits",
            Self::UnfoldEdits(..) => "UnfoldEdits",
            Self::ChangePatchView(..) => "ChangePatchView",
            Self::ChangesLoaded(..) => "ChangesLoaded",
            Self::DetailColoured(..) => "DetailColoured",
            Self::ChangesRecoloured(..) => "ChangesRecoloured",
            Self::Files(..) => "Files",
            Self::Find(..) => "Find",
            Self::FindInput(..) => "FindInput",
            Self::FindDebounced(..) => "FindDebounced",
            Self::FindNext(..) => "FindNext",
            Self::FindArrow(..) => "FindArrow",
            Self::FindEnter(..) => "FindEnter",
            Self::FindChoose(..) => "FindChoose",
            Self::FindSteps(..) => "FindSteps",
            Self::FindListScrolled(..) => "FindListScrolled",
            Self::FindRoomChanged(..) => "FindRoomChanged",
            Self::FindRoomSettled(..) => "FindRoomSettled",
            Self::FindAvailable => "FindAvailable",
            Self::FindRetry(..) => "FindRetry",
            Self::FindGroups(..) => "FindGroups",
            Self::FindWhole(..) => "FindWhole",
            Self::SeekFiledTurn(..) => "SeekFiledTurn",
            Self::SeekKeptPlace(..) => "SeekKeptPlace",
            Self::FindFrom(..) => "FindFrom",
            Self::OwnMessage(..) => "OwnMessage",
            Self::FindTryAgain(..) => "FindTryAgain",
            Self::FindHighlight(..) => "FindHighlight",
            Self::FindHighlighted(..) => "FindHighlighted",
            Self::SelectionRequested(..) => "SelectionRequested",
            Self::SelectionPrepared(..) => "SelectionPrepared",
            Self::TakeSelection(..) => "TakeSelection",
            Self::CopyLink(..) => "CopyLink",
            Self::QuoteWords(..) => "QuoteWords",
            Self::FindResume(..) => "FindResume",
            Self::FindExpired(..) => "FindExpired",
            Self::FindIndexed(..) => "FindIndexed",
            Self::FindLocated(..) => "FindLocated",
            Self::CloseFind(..) => "CloseFind",
            Self::LeaveFind(..) => "LeaveFind",
            Self::Tick => "Tick",
            Self::ClearCopied(..) => "ClearCopied",
            Self::DropHover(..) => "DropHover",
            Self::Attach(..) => "Attach",
            Self::Attached(..) => "Attached",
            Self::Dropped(..) => "Dropped",
            Self::RemoveAttachment(..) => "RemoveAttachment",
            Self::Quote(..) => "Quote",
            Self::RemoveQuote(..) => "RemoveQuote",
            Self::ToggleQuote(..) => "ToggleQuote",
            Self::ToggleLocalQuote(..) => "ToggleLocalQuote",
            Self::ComposerUndo(..) => "ComposerUndo",
            Self::ComposerCopied(..) => "ComposerCopied",
            Self::CopyFromComposer(..) => "CopyFromComposer",
            Self::OpenAttachment(..) => "OpenAttachment",
            Self::AttachmentOpened(..) => "AttachmentOpened",
            Self::Model(..) => "Model",
            Self::Reasoning(..) => "Reasoning",
            Self::PermissionMode(..) => "PermissionMode",
            Self::AllowEdits(..) => "AllowEdits",
            Self::PermissionRetry(..) => "PermissionRetry",
            Self::PermissionDismiss(..) => "PermissionDismiss",
            Self::PermissionPage(..) => "PermissionPage",
            Self::MakeDefault(..) => "MakeDefault",
            Self::RemoveDefault(..) => "RemoveDefault",
            Self::OpenAgentSettings => "OpenAgentSettings",
            Self::PermissionRuleText(..) => "PermissionRuleText",
            Self::PermissionBehavior(..) => "PermissionBehavior",
            Self::PermissionEnvironmentText(..) => "PermissionEnvironmentText",
            Self::PermissionSetting(..) => "PermissionSetting",
            Self::Field(..) => "Field",
            Self::RequestRead(..) => "RequestRead",
            Self::RequestsSettled(..) => "RequestsSettled",
            Self::RequestFile(..) => "RequestFile",
            Self::RequestEndSeen(..) => "RequestEndSeen",
            Self::OpenRequestWhole(..) => "OpenRequestWhole",
            Self::AskForChangesWithDraft(..) => "AskForChangesWithDraft",
            Self::DenialNote(..) => "DenialNote",
            Self::CloseDenialNote(..) => "CloseDenialNote",
            Self::FocusRequest(..) => "FocusRequest",
            Self::RefuseRequest(..) => "RefuseRequest",
            Self::RequestChoices(..) => "RequestChoices",
            Self::RequestKeyboard(..) => "RequestKeyboard",
            Self::RevealRequestAnswer(..) => "RevealRequestAnswer",
            Self::LinkCardClosed(..) => "LinkCardClosed",
            Self::RequestKeyIgnored => "RequestKeyIgnored",
            Self::ComposerRests => "ComposerRests",
            Self::Choice(..) => "Choice",
            Self::Answer(..) => "Answer",
            Self::PromptAnswering(..) => "PromptAnswering",
            Self::Complete(..) => "Complete",
            Self::AcceptSuggestion(..) => "AcceptSuggestion",
            Self::CheckAndContinue(..) => "CheckAndContinue",
            Self::SendUnanswered(..) => "SendUnanswered",
            Self::TryAgain(..) => "TryAgain",
            Self::CompletionMove(..) => "CompletionMove",
            Self::CompletionDismiss(..) => "CompletionDismiss",
            Self::HandoffFinished(..) => "HandoffFinished",
            Self::CloseFinished(..) => "CloseFinished",
            Self::HeldCloseFinished(..) => "HeldCloseFinished",
            Self::AskCloseHolders(..) => "AskCloseHolders",
            Self::CloseHolders(..) => "CloseHolders",
            Self::EndCloseHolders(..) => "EndCloseHolders",
            Self::CloseHoldersEnded(..) => "CloseHoldersEnded",
            Self::DismissCloseRefusal(..) => "DismissCloseRefusal",
            Self::ReopenRefusedClose(..) => "ReopenRefusedClose",
            Self::StopRefusedChat(..) => "StopRefusedChat",
            Self::DismissCloseFailure(..) => "DismissCloseFailure",
            Self::KeepRunningParkedStop(..) => "KeepRunningParkedStop",
            Self::RetryParkedStop(..) => "RetryParkedStop",
            Self::DismissParkedStop(..) => "DismissParkedStop",
            Self::Scrolled(..) => "Scrolled",
            Self::HistoryViewportChanged(..) => "HistoryViewportChanged",
            Self::HistorySpaceDue(..) => "HistorySpaceDue",
            Self::RetryHistory(..) => "RetryHistory",
            Self::ModelPicker(..) => "ModelPicker",
            Self::PermissionPicker(..) => "PermissionPicker",
            Self::ResolvePermissions(..) => "ResolvePermissions",
            Self::DismissPicker(..) => "DismissPicker",
            Self::ModelQuery(..) => "ModelQuery",
            Self::AccountQuery(..) => "AccountQuery",
            Self::ModelRail(..) => "ModelRail",
        }
    }

    /// Whether this is something the person did: a click, a key or a choice.
    /// Only that is refused while a dialog, menu or rename is open, or an
    /// update is prepared. Everything else is an answer, a timer or a report
    /// of what is on screen; it comes once, so it is always heard, and its
    /// handler must leave the keyboard and what is open over the chat alone.
    ///
    /// Every action is named so that a new one has to choose.
    pub(in crate::app) fn is_from_reader(&self) -> bool {
        match self {
            // Closing a picker also comes of what opened over it.
            Self::AccountPicker(_, open) | Self::ScopePicker(_, _, open) => *open,
            // A file that has left must not keep its drop target lit.
            Self::DropHover(_, hovering) => *hovering,
            // Without words to copy, the layout asks for the selection it draws.
            Self::SelectionRequested(_, copy) => copy.is_some(),
            // Without a direction, the layout reports where it came to rest.
            Self::Scrolled(_, _, _, page) => page.is_some(),
            // The image dialog's own controls; a pane's viewer sits under a
            // dialog like the rest of its pane.
            Self::CloseImage(host)
            | Self::ImageNext(host, _)
            | Self::ImageFit(host)
            | Self::ImageZoom(host, _)
            | Self::ImageExternal(host) => matches!(host, images::ViewerHost::Pane(_)),
            Self::Image(image, _) => !matches!(
                image,
                images::ImageRef::Viewer(images::ViewerHost::Dialog, _)
            ),
            Self::SendAgain(..)
            | Self::ReopenStopped(..)
            | Self::DraftModel(..)
            | Self::ChooseAccount(..)
            | Self::NewChatOnAvailableAccount(..)
            | Self::MoveDraftToNewChat(..)
            | Self::RecoverAccount(..)
            | Self::RestoreAccount(..)
            | Self::ScopeQuery(..)
            | Self::ChooseProject(..)
            | Self::OpenProjectFolder(..)
            | Self::ChooseDevice(..)
            | Self::ConnectDevice(..)
            | Self::KeepChatHere(..)
            | Self::CancelQueued(..)
            | Self::RetryRefusedView(..)
            | Self::Switch(..)
            | Self::Reconnect(..)
            | Self::Retry(..)
            | Self::AnswerProjectTrust(..)
            | Self::UseProjectPayer(..)
            | Self::ResumeSaved(..)
            | Self::CopyClosedDraft(..)
            | Self::DiscardClosedDraft(..)
            | Self::SignIn(..)
            | Self::ResumeAfterSignIn(..)
            | Self::StartFresh(..)
            | Self::Composer(..)
            | Self::ReadComposer(..)
            | Self::ComposerUp(..)
            | Self::ComposerCursor(..)
            | Self::Paste(..)
            | Self::CopyFromComposer(..)
            | Self::CancelAttachmentTransfers(..)
            | Self::RetryUnsentAttachments(..)
            | Self::DiscardUnsentAttachments(..)
            | Self::Submit(..)
            | Self::SubmitControl(..)
            | Self::SubmitDraftWithPermission(..)
            | Self::HistoryOlder(..)
            | Self::HistoryNewer(..)
            | Self::AppendProviderDraft(..)
            | Self::Command(..)
            | Self::Interrupt(..)
            | Self::StopTask(..)
            | Self::CancelAutomaticSend(..)
            | Self::RetryUnconfirmed(..)
            | Self::DismissUnconfirmed(..)
            | Self::Toggle(..)
            | Self::ToggleTurn(..)
            | Self::OpenTurn(..)
            | Self::ToggleFold(..)
            | Self::PlanFinished(..)
            | Self::SelectSubagent(..)
            | Self::AgentsFinished(..)
            | Self::AgentsMore(..)
            | Self::OpenStartedAgent(..)
            | Self::OpenAutomation(..)
            | Self::AutomationsMore(..)
            | Self::OpenAutomations(..)
            | Self::ShowInInspector(..)
            | Self::SearchType(..)
            | Self::SearchFocused(..)
            | Self::ToggleFailure(..)
            | Self::ContinueOn(..)
            | Self::ToggleContinueOn(..)
            | Self::CopyFailure(..)
            | Self::Unfold(..)
            | Self::OpenSession(..)
            | Self::OpenAgent(..)
            | Self::OpenChangedBot(..)
            | Self::Copy(..)
            | Self::CopyMessage(..)
            | Self::EditInNewChat(..)
            | Self::CopyStep(..)
            | Self::RetryMarkdown(..)
            | Self::OpenUrl(..)
            | Self::OpenArtifact(..)
            | Self::OpenDocument(..)
            | Self::OpenSharedDocument(..)
            | Self::OpenSharedUrl(..)
            | Self::OpenDocumentFrom(..)
            | Self::OpenChangedFile(..)
            | Self::OpenImage(..)
            | Self::LoadImage(..)
            | Self::OpenImageExternally(..)
            | Self::OpenAttachedFile(..)
            | Self::Figure(..)
            | Self::FocusImage(..)
            | Self::CopyLiteral(..)
            | Self::CopySharedCode(..)
            | Self::CopyQueued(..)
            | Self::Latest(..)
            | Self::JumpToLatest(..)
            | Self::TakeBackQueued(..)
            | Self::TakeBackAllQueued(..)
            | Self::ToggleQueue(..)
            | Self::RemoveQueued(..)
            | Self::RemoveWaitingWork(..)
            | Self::SendQueuedNow(..)
            | Self::SendQueueByKey(..)
            | Self::DismissRestoredWaiting(..)
            | Self::CopyLeftOutMessages(..)
            | Self::DismissComposerNote(..)
            | Self::ChangeLimitWait(..)
            | Self::DismissSideQuestion(..)
            | Self::CopySideAnswer(..)
            | Self::ToggleSideQuestionHistory(..)
            | Self::RetrySideQuestion(..)
            | Self::Dictate(..)
            | Self::DictationStop(..)
            | Self::DictationDiscard(..)
            | Self::DictationDownload(..)
            | Self::DictationDismiss(..)
            | Self::DictationCancelDownload
            | Self::DictationInstall(..)
            | Self::DictationRemove(..)
            | Self::ComposerActions(..)
            | Self::ComposerActionsQuery(..)
            | Self::ComposerActionsStep(..)
            | Self::ComposerActionsPoint(..)
            | Self::ComposerActionsSubmit(..)
            | Self::ComposerName(..)
            | Self::BranchPicker(..)
            | Self::StopScheduled(..)
            | Self::RunMissed(..)
            | Self::ScheduleShown(..)
            | Self::ChangesPicker(..)
            | Self::ChangeFiles(..)
            | Self::ChangeSelect(..)
            | Self::ChangeBack(..)
            | Self::ChangePatches(..)
            | Self::ChangePatch(..)
            | Self::OpenEdit(..)
            | Self::ReviewTurnEdits(..)
            | Self::UnfoldEdits(..)
            | Self::ChangePatchView(..)
            | Self::Find(..)
            | Self::FindInput(..)
            | Self::FindNext(..)
            | Self::FindArrow(..)
            | Self::FindEnter(..)
            | Self::FindChoose(..)
            | Self::FindSteps(..)
            | Self::FindListScrolled(..)
            | Self::FindRetry(..)
            | Self::FindTryAgain(..)
            | Self::TakeSelection(..)
            | Self::CopyLink(..)
            | Self::CloseFind(..)
            | Self::LeaveFind(..)
            | Self::Attach(..)
            | Self::Dropped(..)
            | Self::RemoveAttachment(..)
            | Self::Quote(..)
            | Self::RemoveQuote(..)
            | Self::ToggleQuote(..)
            | Self::ToggleLocalQuote(..)
            | Self::ComposerUndo(..)
            | Self::ComposerCopied(..)
            | Self::OpenAttachment(..)
            | Self::Model(..)
            | Self::Reasoning(..)
            | Self::PermissionMode(..)
            | Self::AllowEdits(..)
            | Self::PermissionRetry(..)
            | Self::PermissionDismiss(..)
            | Self::PermissionPage(..)
            | Self::MakeDefault(..)
            | Self::RemoveDefault(..)
            | Self::OpenAgentSettings
            | Self::PermissionRuleText(..)
            | Self::PermissionBehavior(..)
            | Self::PermissionEnvironmentText(..)
            | Self::PermissionSetting(..)
            | Self::Field(..)
            | Self::RequestFile(..)
            | Self::OpenRequestWhole(..)
            | Self::AskForChangesWithDraft(..)
            | Self::DenialNote(..)
            | Self::CloseDenialNote(..)
            | Self::FocusRequest(..)
            | Self::RefuseRequest(..)
            | Self::RequestChoices(..)
            | Self::RevealRequestAnswer(..)
            | Self::LinkCardClosed(..)
            | Self::RequestKeyIgnored
            | Self::Choice(..)
            | Self::Answer(..)
            | Self::PromptAnswering(..)
            | Self::Complete(..)
            | Self::AcceptSuggestion(..)
            | Self::CheckAndContinue(..)
            | Self::SendUnanswered(..)
            | Self::TryAgain(..)
            | Self::CompletionMove(..)
            | Self::CompletionDismiss(..)
            | Self::ToggleBlockedDetails(..)
            | Self::CopyBlockedDetails(..)
            | Self::CopyBlockedDraft(..)
            | Self::EndCloseHolders(..)
            | Self::DismissCloseRefusal(..)
            | Self::ReopenRefusedClose(..)
            | Self::StopRefusedChat(..)
            | Self::DismissCloseFailure(..)
            | Self::KeepRunningParkedStop(..)
            | Self::DismissParkedStop(..)
            | Self::RetryHistory(..)
            | Self::ModelPicker(..)
            | Self::PermissionPicker(..)
            | Self::ResolvePermissions(..)
            | Self::ModelQuery(..)
            | Self::AccountQuery(..)
            | Self::ModelRail(..) => true,
            Self::PreparationAvailable
            | Self::UpdateRecoveryAnswered(..)
            | Self::UpdateRecoveryDue
            // A timer fires once: one dropped here would leave its
            // conversations waiting for an attempt nothing makes.
            | Self::ReattachDue(..)
            | Self::UpdateRecoveryReady
            | Self::FlowAvailable
            | Self::MathRendered
            | Self::EditPreviewsRead
            | Self::FlowRequest(..)
            | Self::FlowReady(..)
            | Self::AccountRestored(..)
            | Self::DraftSkills(..)
            | Self::DraftCommands(..)
            | Self::DraftPermissionResolved(..)
            | Self::DraftModelConfigured(..)
            | Self::RefreshDraftPermissions
            | Self::DeviceWindowOpened(..)
            | Self::ChatHandedOver(..)
            | Self::ReceiveNewChat
            | Self::DispatchQueued(..)
            | Self::RestoredPromptHistory(..)
            | Self::Ready(..)
            | Self::ReopeningReady(..)
            | Self::ReadyAfterExitedQueue(..)
            | Self::AccountCommitted(..)
            | Self::UpgradeCommitted(..)
            | Self::ReopeningCommitted(..)
            | Self::ReopeningExpired(..)
            | Self::ResumeCommitted(..)
            | Self::RetainedCopyCommitted(..)
            | Self::Retired(..)
            | Self::FirstSendRollbackRead(..)
            | Self::ChatCloseAccepted(..)
            | Self::ChatCloseOutcome(..)
            | Self::ChatCloseAcknowledgementsFinished { .. }
            | Self::RetryChatCloseAcknowledgements(..)
            | Self::ReturnedLocally(..)
            | Self::Wake(..)
            | Self::SavedViewOpened(..)
            | Self::PageWaited(..)
            | Self::OpeningName(..)
            | Self::RetryOpeningName(..)
            | Self::MuseTitles(..)
            | Self::UpdatesAcknowledged(..)
            | Self::DraftStartCheckpointed(..)
            | Self::DeviceDraftStartPermissionChecked(..)
            | Self::LocalDraftStartPermissionChecked(..)
            | Self::ProjectTrustChecked(..)
            | Self::ProjectTrustListed(..)
            | Self::ProjectPayerKept(..)
            | Self::HistoryResumeCheckpointed(..)
            | Self::PastedImage(..)
            | Self::PastedText(..)
            | Self::PastedPlainText(..)
            | Self::PasteRefused(..)
            | Self::ImageSaved(..)
            | Self::AttachmentsPrepared(..)
            | Self::DropPrepared(..)
            | Self::AttachmentProgress(..)
            | Self::RoutingUsageReady(..)
            | Self::RoutingUsageTimedOut(..)
            | Self::CapacityRouted(..)
            | Self::DisarmInterrupt(..)
            | Self::StopOverdue(..)
            | Self::CommandFinished(..)
            | Self::StopCameLate(..)
            | Self::ProviderParkedBeforeSend(..)
            | Self::UnconfirmedBecame(..)
            | Self::AskDeliveringAgain(..)
            | Self::CommandsDue(..)
            | Self::TaskStopFinished(..)
            | Self::TaskStopOverdue(..)
            | Self::TaskStopsKnown(..)
            | Self::EditedAnswered(..)
            | Self::EditsKnown(..)
            | Self::AfterStopKnown(..)
            | Self::AgentsHover(..)
            | Self::ContinuedOn(..)
            | Self::FailureCopied(..)
            | Self::UnstartedAgentRead { .. }
            | Self::SessionResolved(..)
            | Self::SessionLinkOpened(..)
            | Self::SessionLinkWindowBackend(..)
            | Self::SessionLinkToken(..)
            | Self::MessageCopied(..)
            | Self::LogicalProseRead(..)
            | Self::LogicalProsePrefix(..)
            | Self::MarkdownPrepared(..)
            | Self::LocalPromptPrepared(..)
            | Self::ChangedFileResolved(..)
            | Self::ImageLoaded(..)
            | Self::MakeImageRoom
            | Self::LoadFigure(..)
            | Self::FigureLoaded(..)
            | Self::ProbeFigures(..)
            | Self::FiguresProbed(..)
            | Self::RecheckFigure(..)
            | Self::FigureOutOfSight
            | Self::LoadPagePreview(..)
            | Self::PagePreviewLoaded(..)
            | Self::RecheckPagePreview(..)
            | Self::ThumbnailLoaded(..)
            | Self::ImageKeyboard(..)
            | Self::ViewerLoaded(..)
            | Self::ResumeImageViewer(..)
            | Self::ImageZoomed(..)
            | Self::ImageCopied(..)
            | Self::ImageWritten(..)
            | Self::TextWritten(..)
            | Self::CopySaid(..)
            | Self::LimitWaitRead(..)
            | Self::LimitAnswerLate(..)
            | Self::WaitingWorkRead(..)
            | Self::WaitingWorkRemoved(..)
            | Self::SideQuestionSent(..)
            | Self::SideQuestionExpired(..)
            | Self::MoveDraftOffMissingProvider(..)
            | Self::DictationUpdate(..)
            | Self::DictationIdle(..)
            | Self::DictationOverdue(..)
            | Self::ComposerSearchFocus(..)
            | Self::ChangesLoaded(..)
            | Self::DetailColoured(..)
            | Self::ChangesRecoloured(..)
            | Self::Files(..)
            | Self::FindRoomChanged(..)
            | Self::FindRoomSettled(..)
            | Self::FindDebounced(..)
            | Self::FindAvailable
            | Self::FindGroups(..)
            | Self::FindWhole(..)
            | Self::SeekFiledTurn(..)
            | Self::SeekKeptPlace(..)
            | Self::FindFrom(..)
            | Self::OwnMessage(..)
            | Self::FindHighlight(..)
            | Self::FindHighlighted(..)
            | Self::SelectionPrepared(..)
            | Self::QuoteWords(..)
            | Self::FindResume(..)
            | Self::FindExpired(..)
            | Self::FindIndexed(..)
            | Self::FindLocated(..)
            | Self::Tick
            | Self::RelabelTimes
            | Self::SchedulesDue
            | Self::ClearCopied(..)
            | Self::Attached(..)
            | Self::AttachmentOpened(..)
            | Self::RequestRead(..)
            | Self::RequestsSettled(..)
            | Self::RequestEndSeen(..)
            | Self::RequestKeyboard(..)
            | Self::ComposerRests
            | Self::HandoffFinished(..)
            // Codex has ended by then, or says why it hasn't.
            | Self::CodexEnded(..)
            | Self::CloseFinished(..)
            | Self::HeldCloseFinished(..)
            | Self::FreshCloseFinished(..)
            | Self::LocalFreshRecorded(..)
            | Self::UnnamedAgentRunning(..)
            | Self::UnnamedAgentEnded(..)
            | Self::AskCloseHolders(..)
            | Self::CloseHolders(..)
            | Self::CloseHoldersEnded(..)
            | Self::RetryParkedStop(..)
            | Self::HistoryViewportChanged(..)
            | Self::HistorySpaceDue(..)
            // The person pressed the edit earlier; this is its wait ending.
            | Self::OpenHeldEdit
            // Closing what is open is never refused.
            | Self::DismissPicker(..) => false,
        }
    }

    /// The card whose provider session this action starts afresh.
    pub(in crate::app) fn starts_session(&self) -> Option<CardId> {
        match self {
            Self::Reconnect(target)
            | Self::Retry(target)
            | Self::ResumeSaved(target)
            | Self::ResumeAfterSignIn(target)
            | Self::RetryRefusedView(target)
            | Self::SendAgain(target)
            | Self::BranchPicker(target, true)
            | Self::EditInNewChat(target, _)
            | Self::Command(target, Command::Branch { .. }) => Some(target.card),
            Self::Switch(card)
            | Self::StartFresh(card)
            | Self::RecoverAccount(card, _)
            | Self::ReopenStopped(card) => Some(*card),
            _ => None,
        }
    }

    pub(in crate::app) fn submission_target(&self) -> Option<Target> {
        match self {
            Self::Submit(target, _)
            | Self::SubmitControl(target, _)
            | Self::SubmitDraftWithPermission(target, ..) => Some(*target),
            _ => None,
        }
    }

    /// Whether this only reads the conversation or answers what it asks, of
    /// the actions [`Self::mutation_target`] names. The chat of an
    /// automation's run stays the automation's through them.
    pub(in crate::app) fn reads_or_answers(&self) -> bool {
        match self {
            Self::Composer(_, action) => !action.is_edit(),
            Self::Command(_, command) => {
                !command.directs_agent() || command.answered_request().is_some()
            }
            _ => matches!(
                self,
                Self::Answer(..)
                    | Self::RefuseRequest(..)
                    | Self::Field(..)
                    | Self::Choice(..)
                    | Self::DenialNote(..)
                    | Self::CloseDenialNote(..)
                    | Self::AskForChangesWithDraft(..)
                    | Self::Scrolled(..)
                    | Self::RetryHistory(..)
                    | Self::ToggleQueue(..)
                    | Self::ModelPicker(..)
                    | Self::ModelQuery(..)
                    | Self::ModelRail(..)
                    | Self::AccountPicker(..)
                    | Self::AccountQuery(..)
                    | Self::ScopePicker(..)
                    | Self::ScopeQuery(..)
                    | Self::PermissionPage(..)
                    | Self::MakeDefault(..)
                    | Self::RemoveDefault(..)
            ),
        }
    }

    pub(in crate::app) fn mutation_target(&self) -> Option<Target> {
        match self {
            Self::Composer(target, action) if action.is_edit() => Some(*target),
            Self::DraftModel(target, _, _)
            | Self::ChooseAccount(target, _)
            | Self::NewChatOnAvailableAccount(target)
            | Self::MoveDraftToNewChat(target)
            | Self::EditInNewChat(target, _)
            | Self::AccountPicker(target, _)
            | Self::ScopePicker(target, _, _)
            | Self::ScopeQuery(target, _)
            | Self::ChooseProject(target, _)
            | Self::OpenProjectFolder(target)
            | Self::ChooseDevice(target, _)
            | Self::ConnectDevice(target)
            | Self::Reconnect(target)
            | Self::Retry(target)
            | Self::ResumeSaved(target)
            | Self::SignIn(target, _)
            | Self::ResumeAfterSignIn(target)
            | Self::AcceptSuggestion(target, _)
            | Self::CheckAndContinue(target)
            | Self::SendUnanswered(target)
            | Self::TryAgain(target)
            | Self::RetryRefusedView(target)
            | Self::DiscardClosedDraft(target, _)
            | Self::AppendProviderDraft(target)
            | Self::Command(target, _)
            | Self::RetryHistory(target)
            | Self::Interrupt(target)
            | Self::ChangeLimitWait(target, _)
            | Self::ContinueOn(target, _)
            | Self::Attach(target)
            | Self::Paste(target)
            | Self::Dropped(target, _)
            | Self::RemoveAttachment(target, ..)
            | Self::Quote(target, _)
            | Self::QuoteWords(target, _)
            | Self::RemoveQuote(target, ..)
            | Self::ComposerUndo(target, _)
            | Self::TakeBackQueued(target, _)
            | Self::TakeBackAllQueued(target)
            | Self::ToggleQueue(target)
            | Self::RemoveQueued(target, _)
            | Self::RemoveWaitingWork(target, _)
            | Self::SendQueuedNow(target)
            | Self::SendQueueByKey(target, _)
            | Self::Model(target, _)
            | Self::Reasoning(target, _, _)
            | Self::PermissionMode(target, ..)
            | Self::AllowEdits(target)
            | Self::PermissionRetry(target, _)
            | Self::PermissionDismiss(target, _)
            | Self::PermissionPage(target, _)
            | Self::MakeDefault(target, _)
            | Self::RemoveDefault(target, _)
            | Self::PermissionRuleText(target, _)
            | Self::PermissionBehavior(target, _)
            | Self::PermissionEnvironmentText(target, _)
            | Self::PermissionSetting(target, _)
            | Self::Field(target, _, _, _)
            | Self::DenialNote(target, _, _)
            | Self::CloseDenialNote(target, _)
            | Self::RefuseRequest(target, _)
            | Self::AskForChangesWithDraft(target)
            | Self::Choice(target, _, _, _)
            | Self::PromptAnswering(target, _)
            | Self::Complete(target, _, _)
            | Self::Scrolled(target, _, _, _)
            | Self::ModelPicker(target, _)
            | Self::ModelQuery(target, _)
            | Self::AccountQuery(target, _)
            | Self::ModelRail(target, _) => Some(*target),
            Self::Answer(submission) => Some(submission.target),
            _ => None,
        }
    }

    /// Whether this only moves the reader through the conversation, for which
    /// its saved page does.
    pub(super) fn reads_page(&self) -> bool {
        match self {
            Self::Scrolled(..) | Self::RetryHistory(_) => true,
            Self::Command(_, command) => saved_view::reads_history(command),
            _ => false,
        }
    }

    /// Whether this only changes what is written in the composer, which waits
    /// for nothing of the agent's.
    pub(super) fn writes_draft(&self) -> bool {
        match self {
            Self::Composer(_, action) => action.is_edit(),
            Self::ComposerUndo(..)
            | Self::Complete(..)
            | Self::Attach(_)
            | Self::Paste(_)
            | Self::Dropped(..)
            | Self::RemoveAttachment(..)
            | Self::Quote(..)
            | Self::QuoteWords(..)
            | Self::RemoveQuote(..) => true,
            _ => false,
        }
    }

    /// Whether this only changes what this window itself holds in its queue,
    /// which waits for nothing of the agent's either.
    pub(super) fn changes_held_queue(&self) -> bool {
        matches!(
            self,
            Self::TakeBackQueued(_, None | Some(QueueEntry::Local(_)))
                | Self::TakeBackAllQueued(_)
                | Self::RemoveQueued(_, QueueEntry::Local(_))
                | Self::ToggleQueue(_)
        )
    }

    /// Whether this only writes in the pane, or moves through it. Nothing of
    /// it goes to the agent. What comes back later, as a file chooser, drop or
    /// clipboard read does, holds a reconnecting chat's start until it lands
    /// (see [`Cagents::page_waits_for_attachments`]).
    pub(super) fn only_writes(&self) -> bool {
        self.writes_draft()
            || matches!(
                self,
                Self::Composer(..)
                    | Self::Field(..)
                    | Self::Choice(..)
                    | Self::DenialNote(..)
                    | Self::CloseDenialNote(..)
                    | Self::Scrolled(..)
            )
    }

    /// The chat whose draft the person changes with this, or whose request
    /// they answer.
    pub(super) fn writes_or_answers(&self) -> Option<Target> {
        match self {
            Self::Composer(target, action) if action.is_edit() => Some(*target),
            Self::ComposerUndo(target, _)
            | Self::HistoryOlder(target)
            | Self::HistoryNewer(target)
            | Self::AppendProviderDraft(target)
            | Self::AcceptSuggestion(target, _)
            | Self::Complete(target, _, _)
            | Self::Attach(target)
            | Self::Paste(target)
            | Self::Dropped(target, _)
            | Self::RemoveAttachment(target, ..)
            | Self::Quote(target, _)
            | Self::RemoveQuote(target, ..)
            | Self::Field(target, _, _, _)
            | Self::Choice(target, _, _, _)
            | Self::DenialNote(target, _, _)
            | Self::CloseDenialNote(target, _)
            | Self::RefuseRequest(target, _)
            | Self::AskForChangesWithDraft(target)
            | Self::ComposerName(target, _)
            | Self::TakeBackQueued(target, _)
            | Self::TakeBackAllQueued(target)
            | Self::Dictate(target)
            | Self::DictationDiscard(target) => Some(*target),
            Self::Answer(submission) => Some(submission.target),
            _ => None,
        }
    }

    /// The pane whose files this action reads or sends: attaching, or
    /// opening or copying an image, an attachment or a page it showed. See
    /// [`Cagents::card_elsewhere`]. A drop isn't one: its text and links go
    /// in wherever the pane is, as a device window's do. Nor is a file link
    /// a step shows, which `open_chat_url` refuses for the pane's device.
    pub(in crate::app) fn device_files_target(&self) -> Option<Target> {
        use images::{ImageCommand, ImageRef, ViewerHost, figure::Command as FigureCommand};
        match self {
            Self::Attach(target) | Self::OpenAttachment(target, _) => Some(*target),
            // The pane's viewer is put away as its pane leaves the primary,
            // so one over a pane elsewhere is never left to act on.
            Self::OpenImage(target, _)
            | Self::Image(
                ImageRef::Transcript(target, _) | ImageRef::Viewer(ViewerHost::Pane(target), _),
                ImageCommand::Open | ImageCommand::Copy,
            ) => Some(*target),
            // Copying an image's path or link reads nothing.
            Self::OpenImageExternally(target, _)
            | Self::OpenAttachedFile(target, _)
            | Self::ImageExternal(ViewerHost::Pane(target))
            | Self::Image(
                ImageRef::Transcript(target, _) | ImageRef::Viewer(ViewerHost::Pane(target), _),
                ImageCommand::OpenExternally,
            )
            | Self::Figure(target, _, FigureCommand::Open { .. } | FigureCommand::OpenSource) => {
                Some(*target)
            }
            // The copy the window keeps of a page is this computer's.
            Self::OpenArtifact(target, _) => Some(*target),
            _ => None,
        }
    }

    /// The pane whose files a preview reads by itself as it comes into
    /// sight: a figure or page drawn from a file the conversation showed.
    pub(in crate::app) fn preview_read_target(&self) -> Option<Target> {
        match self {
            Self::LoadFigure(target, _)
            | Self::ProbeFigures(target)
            | Self::LoadPagePreview(target, ..) => Some(*target),
            _ => None,
        }
    }

    pub(in crate::app) fn settings_choice(&self) -> Option<Target> {
        match self {
            Self::DraftModel(target, ..)
            | Self::ChooseAccount(target, _)
            | Self::Model(target, _)
            | Self::Reasoning(target, ..)
            | Self::PermissionMode(target, ..)
            | Self::AllowEdits(target) => Some(*target),
            _ => None,
        }
    }
}
