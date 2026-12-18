mod session_links;
use super::*;
use crate::account::cache::CatalogObservation;
use crate::account::{Account, AccountId};
use crate::agent::{Activity, Provider};
use crate::app::account_ui::ChatAccounts;
use crate::app::device_keys::CloseEndpoint;
use crate::chat::client::{Cancelled, ClientHandle, SwitchCancel, Wake};
use crate::chat::draft_permission::{PermissionPreview, recipe_permission_mode};
use crate::chat::{self, Attachment, Command, ItemContent, PromptMode, Snapshot};
use crate::file_drop;
use crate::model::{
    ChatDraftDelivery, ChatDraftModel, ExitedQueueKey, RestoredQueue, SavedQueue, SentAfter,
};
use crate::performance::chat_stage::{self, Stage};
use crate::terminal_ipc::RemovedAccount;
use crate::update::in_flight::ResumePoint;
use base64::Engine as _;
use cagents_ui_composer::{admission as draft_input, history::message_key};
use cosmic::widget::text_editor;
use std::collections::VecDeque;
use std::sync::{
    Mutex, Weak,
    atomic::{AtomicBool, AtomicU64, Ordering},
};

pub(super) fn terminal_switch_progress_view() -> Element<'static, Message> {
    widget::container(
        widget::row::with_children(vec![
            crate::ui_controls::activity_spinner(16.0, design::accent_color),
            design::body("Switching to native chat…").into(),
        ])
        .spacing(space::S)
        .align_y(Alignment::Center),
    )
    .class(cosmic::theme::Container::custom(|theme| {
        let component = &theme.cosmic().background(false).component;
        iced::widget::container::Style {
            text_color: Some(component.on.into()),
            background: Some(iced::Background::Color(component.base.into())),
            ..Default::default()
        }
    }))
    .padding([space::S, space::M])
    .width(Length::Fill)
    .into()
}

pub(super) const WAITING_FOR_WORKSPACE: &str = "Waiting for the shared workspace";
/// What a conversation's controls say while the shared workspace holds
/// what they start or change back.
const WORKSPACE_HOLDS_START: &str =
    "This conversation can start once the shared workspace is ready. Try again then.";
/// Why an automatic account switch refused at admission left the message
/// unsent, in place of the daemon's internal reason.
const SWITCH_WAITED_FOR_WORKSPACE: &str =
    "The shared workspace was still reopening after an update. Send again once it's ready.";
const WORKSPACE_HOLDS_CHANGE: &str =
    "This draft can change once the shared workspace is ready. Try again then.";
/// What Enter and Send say while the shared workspace holds a first
/// message back.
const WORKSPACE_REFUSAL: &str = "The conversation can start once the shared workspace is ready. Try sending then; your message is kept.";
const STALE_COMPOSER: &str =
    "This draft changed before it could be sent. Check it and send it again.";
pub(super) const DIALOG_OPEN_REFUSAL: &str =
    "Close or answer the open dialog first, then send again.";
const FIRST_MESSAGE_PENDING: &str =
    "Your first message is still being sent. Send this one after it.";
const STARTING_REFUSAL: &str =
    "This conversation is still starting. Your message is kept. Try sending in a moment.";

/// A value the whole application shares, such as an admission queue. Each
/// libtest thread is its own application, so a concurrent test can neither
/// take nor release what this test holds. Call it on the UI thread and keep
/// the returned `Arc`; it stays valid on whichever thread it moves to.
macro_rules! application_shared {
    ($shared:ty, $init:expr) => {{
        #[cfg(not(test))]
        let shared = {
            static SHARED: std::sync::OnceLock<Arc<$shared>> = std::sync::OnceLock::new();
            SHARED.get_or_init(|| Arc::new($init)).clone()
        };
        #[cfg(test)]
        let shared = {
            thread_local! {
                static SHARED: Arc<$shared> = Arc::new($init);
            }
            SHARED.with(Arc::clone)
        };
        shared
    }};
}

/// A bounded executor that the whole application shares, under the same
/// per-test-thread rule as `application_shared`. A permit keeps its semaphore
/// alive on whichever thread it drops.
macro_rules! application_capacity {
    ($permits:expr) => {
        application_shared!(
            tokio::sync::Semaphore,
            tokio::sync::Semaphore::new($permits)
        )
    };
}

/// A zeroed atomic the whole application shares, such as which selection owns
/// the keyboard, under the same per-test-thread rule as
/// `application_shared`. The returned reference may be stored and used from
/// any thread. Each test thread leaks one cell.
macro_rules! application_atomic {
    ($vis:vis fn $name:ident() -> $atomic:ident) => {
        $vis fn $name() -> &'static $atomic {
            #[cfg(not(test))]
            {
                static VALUE: $atomic = $atomic::new(0);
                &VALUE
            }
            #[cfg(test)]
            {
                thread_local! {
                    static VALUE: &'static $atomic = Box::leak(Box::new($atomic::new(0)));
                }
                VALUE.with(|value| *value)
            }
        }
    };
}

// The chat pane's rendering leaves live in cagents-ui-transcript, so that
// editing the application does not recompile them and their tests build
// without it. They keep their paths here, as `super::markdown` or
// `chat_ui::fold`, from when they were this module's.
pub(super) use cagents_ui_transcript::chat_ui::patch_view;
use cagents_ui_transcript::chat_ui::{
    artifacts, attachment_draft, attachment_tile, clipboard_image, draft_choice, draft_images,
    edit_card, find, fold, hover, layout, markdown, markdown_source, math, prose_document,
    pull_request_links, reader_source, reasoning, retained, revised, row_owners, syntax_fences,
    table_layout, tool_title, unloaded, virtualized,
};
use draft_images::TrayPlace;
mod attachment_inserts;
mod auth_recovery;
mod background_close;
pub(in crate::app) use background_close::shares_conversation;
mod agents;
#[cfg(test)]
pub(in crate::app) mod blocked_recovery_tests;
mod changes;
pub(in crate::app) use changes::Follow as FollowChanges;
mod close_refusal;
#[cfg(test)]
pub(in crate::app) use close_refusal::{close_refusal_dismiss_id, close_refusal_end_id};
mod closed_draft;
mod commands;
use commands::ChosenModel;
mod completion;
mod composer_history;
mod composer_note;
mod coordination;
#[cfg(test)]
mod diagnostic_chronology_tests;
mod dictation;
mod disclosure;
mod edits;
mod failure;
mod file_suggestions;
mod find_navigation;
mod flow_layout;
#[cfg(test)]
mod frozen_source_tests;
pub(super) mod images;
mod kept_draft;
use kept_draft::ConfirmedLoss;
use revised::Revised;
mod held_first_send;
mod history_resume;
mod literal_content;
mod logical_prose;
mod opening_name;
mod page_previews;
mod pending_admission;
#[cfg(test)]
pub(in crate::app) use pending_admission::RETAINED_COPY_TITLE;
pub(in crate::app) use pending_admission::same_conversation;
mod permissions;
mod preparation;
mod prompt;
mod prose;
#[cfg(test)]
mod prose_document_cost;
mod pull_request_card;
pub(super) use pull_request_links::Board as PullRequestBoard;
mod reattach;
pub(super) use closed_draft::closed_draft_source_matches;
pub(super) mod blocked_recovery;
mod pane_resume;
pub(in crate::app) use update_recovery::UpdateWait;
mod scroll;
mod selectable_prose;
mod selection;
mod side_question;
mod status;
mod step;
mod stopped;
mod subagent_transcript;
mod text_copy;
mod thumbnails;
mod tool_text;
mod turn;
mod update_held;
mod update_recovery;
mod view;
mod warm;

pub(super) use view::{schedule_changes_at, schedule_row_headline};

pub(super) fn invalidate_copy_intent() {
    text_copy::invalidate();
}

pub(super) fn prune_pasted_images() {
    clipboard_image::prune_cache();
}

/// [`Action::MathRendered`] each time the rasterizer has made formulas.
fn math_rendered() -> impl iced::futures::Stream<Item = Message> + Send {
    iced::futures::stream::unfold(math::rendered(), |mut receiver| async move {
        receiver.changed().await.ok()?;
        receiver.borrow_and_update();
        Some((action(Action::MathRendered), receiver))
    })
}

/// [`Action::EditPreviewsRead`] each time a large patch has been read for
/// its edit card.
fn edit_previews_read() -> impl iced::futures::Stream<Item = Message> + Send {
    iced::futures::stream::unfold(edit_card::read(), |mut receiver| async move {
        receiver.changed().await.ok()?;
        receiver.borrow_and_update();
        Some((action(Action::EditPreviewsRead), receiver))
    })
}

fn action(action: Action) -> Message {
    Message::ChatUi(action)
}

/// How long a cancel that would also stop background subagents waits for
/// its second press.
const INTERRUPT_CONFIRMATION: Duration = Duration::from_secs(4);

/// One icon control on the chat surface.
///
/// Shared by the transcript and the composer so a control means the same
/// thing, and is the same size, wherever it appears.
fn icon<'a>(
    name: Icon,
    label: impl Into<crate::interaction::TipBody<'a>>,
    enabled: bool,
    message: Action,
) -> Element<'a, Message> {
    crate::ui_controls::icon_button(name, label)
        .on_press_maybe(enabled.then_some(action(message)))
        .into()
}

/// A message's own control, at caption scale.
///
/// An answer's footer sits directly under prose, so its controls are drawn
/// smaller than the composer's: at the primary size a single copy button
/// looked like a toolbar bolted to every answer.
fn small_icon<'a>(
    name: Icon,
    label: impl Into<crate::interaction::TipBody<'a>>,
    message: Action,
) -> Element<'a, Message> {
    let owner = match &message {
        Action::Copy(_, row, part) => Some((row.clone(), part.clone())),
        _ => None,
    };
    let control = crate::ui_controls::icon_button(name, label)
        .compact()
        .on_press(action(message))
        // Muted at rest: these sit at the foot of every answer, and drawn in the
        // text color they competed with the answer for attention.
        .tone(crate::design::Tone::Themed(crate::design::muted_icon_color));
    match owner {
        Some(owner) => crate::ui_controls::owned(owner, control),
        None => control.into(),
    }
}

/// One message waiting above the composer.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum QueueEntry {
    /// Held by the provider, under the id it queued the message with.
    Provider(String),
    /// Held here for a provider that keeps no queue of its own.
    Local(u64),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct Target {
    pub card: CardId,
    pub generation: u64,
}

pub(super) use crate::diagnostics::ChatSendRefusal as SendRefusal;

/// A row in the active transcript. Its allocation identifies it, except when
/// an exact timestamp-only update carries that ownership to a new allocation.
#[derive(Debug, Clone)]
pub struct RowTarget {
    id: String,
    item: Weak<chat::Item>,
    child: Option<String>,
    #[cfg(test)]
    test_by_id: bool,
}

/// Only duplicate display IDs need presentation aliases. Keep both the
/// provider's IDs and the immutable source items unchanged.
fn row_cache_key<'a>(aliases: &'a HashMap<usize, String>, item: &'a chat::Item) -> &'a str {
    aliases
        .get(&(std::ptr::from_ref(item) as usize))
        .map_or(&item.id, String::as_str)
}

fn requires_row_identity(collisions: &HashSet<String>, id: &str) -> bool {
    collisions.contains(id) || chat::TranscriptPart::parse(id).is_some()
}

impl PartialEq for RowTarget {
    fn eq(&self, other: &Self) -> bool {
        self.id == other.id && self.child == other.child && self.item.ptr_eq(&other.item)
    }
}
impl Eq for RowTarget {}
impl std::hash::Hash for RowTarget {
    fn hash<H: std::hash::Hasher>(&self, state: &mut H) {
        std::hash::Hash::hash(&(&self.id, &self.child, self.item.as_ptr()), state);
    }
}

impl RowTarget {
    fn is(&self, item: *const chat::Item, child: Option<&str>) -> bool {
        self.child.as_deref() == child && std::ptr::eq(self.item.as_ptr(), item)
    }
}

#[cfg(test)]
impl From<String> for RowTarget {
    fn from(id: String) -> Self {
        Self {
            id,
            item: Weak::new(),
            child: None,
            test_by_id: true,
        }
    }
}
#[cfg(test)]
impl From<&str> for RowTarget {
    fn from(id: &str) -> Self {
        id.to_owned().into()
    }
}

#[derive(Clone)]
pub struct Ready(Arc<Mutex<Option<Result<Arc<ClientHandle>, chat::StartFailure>>>>);
impl std::fmt::Debug for Ready {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("ChatReady")
    }
}

impl Ready {
    /// Turns a started reply into a retryable failure, returning the actor the
    /// start produced so the caller decides what becomes of it.
    fn fail(&self, message: String) -> Option<Arc<ClientHandle>> {
        let mut reply = self.0.lock().ok()?;
        let started = reply.take().and_then(Result::ok);
        *reply = Some(Err(chat::StartFailure::retry(message)));
        started
    }
}

/// Waits for the session writer's answer to a card rebind.
async fn rebind_receipt(
    receipt: crate::session::ChatRebindReceipt,
) -> Result<(), crate::session::ChatRebindError> {
    use crate::session::ChatRebindError;

    let receipt = receipt?;
    tokio::task::spawn_blocking(move || {
        receipt
            .recv()
            .map_err(|error| {
                ChatRebindError::Failed(format!("Session writer disconnected: {error}"))
            })
            .and_then(|result| result)
    })
    .await
    .map_err(|error| ChatRebindError::Failed(error.to_string()))
    .and_then(|result| result)
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum CopyPart {
    Text,
    Input,
    /// A tool call's input exactly as the provider sent it, where the
    /// detail shows it as readable lines.
    Sent,
    Output,
    /// A tool's result exactly as it returned it, where the detail shows it
    /// as readable lines.
    Received,
    Change(usize),
    /// What one of the coordinating steps of a command that took several
    /// carries, by its place among them: its message or prompt.
    Step(usize),
}

/// What a copy of an excerpted step puts ahead of the whole output it reads,
/// joined as `copy_text` joins a step shown whole: the command or input for
/// the step's own Copy, nothing for its output's. `None` for a part that has
/// no whole output to read.
fn step_copy_prefix(part: &CopyPart, content: &ItemContent) -> Option<String> {
    match (part, content) {
        (CopyPart::Text, ItemContent::Command { command, .. }) => Some(command.clone()),
        (CopyPart::Text, ItemContent::Tool { input, .. }) => {
            Some(tool_text::tool_input(input).0.into_owned())
        }
        (CopyPart::Output, ItemContent::Command { .. } | ItemContent::Tool { .. }) => {
            Some(String::new())
        }
        _ => None,
    }
}

/// Why a chat with no daemon handoff did not give its actor up.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ReturnRefused {
    /// The daemon still runs the conversation's CLI, which ends with the
    /// chat; only reconnecting and taking the daemon's handoff reaches it.
    SourceLive,
    /// Giving the actor up could not be confirmed.
    Unconfirmed(String),
}

/// Why an image a draft's text names could not join a chat whose current
/// model takes none.
const IMAGES_NOT_ACCEPTED: &str = "the current model cannot accept images.";

/// What Enter and Send say while the file chooser this composer opened is
/// still up: what it picks lands in the draft.
const CHOOSING_REFUSAL: &str = "Finish or cancel the file chooser before sending.";

/// Whether `content` is a picture the transcript previews: an image item
/// other than a file the provider was handed by its path, such as a
/// spreadsheet, which shows as that file (see [`ItemContent::attached_file`]).
pub(super) fn is_picture(content: &ItemContent) -> bool {
    matches!(content, ItemContent::Image { .. }) && content.attached_file().is_none()
}

/// The composer note for images whose references stay as text because
/// they could not be attached, or `None` when every one was.
fn not_attached(labels: Vec<String>, why: &str) -> Option<String> {
    (!labels.is_empty()).then(|| {
        format!(
            "{} {} not attached: {why}",
            labels.join(", "),
            if labels.len() == 1 { "was" } else { "were" },
        )
    })
}

/// How a tile's removal was asked for, which decides where the keyboard
/// goes after it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Removal {
    /// Delete or Backspace on the focused tile.
    Key,
    /// A press of the tile's ×.
    Pointer,
}

/// A picker whose result rows send typed text to its search field.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SearchPicker {
    Model,
    Account,
}

impl SearchPicker {
    /// The control id of this picker's search field.
    pub(super) fn search_control(self) -> &'static str {
        match self {
            Self::Model => "chat-model-search",
            Self::Account => ACCOUNT_SEARCH_CONTROL,
        }
    }
}

mod action;
mod runtime;
pub use action::Action;

/// Why the daemon does not host a pane's conversation yet; see
/// [`Cagents::chat_unhosted`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(in crate::app) enum Unhosted {
    /// A draft: nothing has run it, and nothing will until its first
    /// message is sent, so it has done no work.
    Unstarted,
    /// This window is starting the conversation, or attaching to it, and
    /// the daemon has not answered with it yet.
    Starting,
}

/// What an action may confine itself to: one conversation, or the
/// background work of every visible one.
#[derive(Debug, Clone, Copy)]
pub(super) enum LocalScope {
    Card(CardId),
    Visible,
}

/// The facts a workspace projection reads that a conversation-local action
/// can change, captured on either side of it.
#[derive(PartialEq)]
pub(super) struct ProjectionInputs {
    card: Option<CardState>,
    presence: Option<PanePresence>,
    channel_title: Option<String>,
    scope: Option<std::path::PathBuf>,
    activity: Option<crate::agent::Activity>,
    attention: sidebar::AttentionSummary,
    /// The revision of what panes' agents will run by themselves, which
    /// their channels' rows mark.
    schedules: u64,
    attention_stale: bool,
    update: bool,
    preview: Option<usize>,
    cards: usize,
    channels: usize,
    active_channel: Option<crate::model::ChannelId>,
    focused: Option<CardId>,
}

impl ProjectionInputs {
    fn capture(app: &Cagents, scope: LocalScope) -> Self {
        let card = match scope {
            LocalScope::Card(card) => Some(card),
            LocalScope::Visible => None,
        };
        let state = card.and_then(|card| app.card_state(card));
        let session = state.and_then(|state| match &state.kind {
            CardKind::Chat(session) => Some(session.id),
            _ => None,
        });
        Self {
            card: state.cloned(),
            presence: card.map(|card| app.presence(card).clone()),
            channel_title: card.and_then(|card| {
                app.durable
                    .channels
                    .iter()
                    .find(|channel| channel.cards.contains(&card))
                    .map(|channel| channel.title.clone())
            }),
            // The worktree the pane holds, which its protections and
            // sidebar row follow.
            scope: card.and_then(|card| {
                app.worktree_owners
                    .get(&card)
                    .or_else(|| app.durable.card_scopes.get(&card))
                    .cloned()
            }),
            activity: card.and_then(|card| app.sidebar_state.card_activity(card)),
            attention: card.map_or_else(Default::default, |card| {
                app.sidebar_state.card_attention(card)
            }),
            schedules: app.sidebar_state.schedules_revision(),
            // Attention can change owner without changing its summary.
            attention_stale: app.sidebar_state.attention_projection_stale(),
            update: card.is_some_and(|card| app.sidebar_state.has_card_update(card)),
            preview: session
                .and_then(|session| app.notification_ui.previews.get(&session))
                .map(|preview| preview.rank),
            cards: app.durable.cards.len(),
            channels: app.durable.channels.len(),
            active_channel: app.durable.active_channel,
            focused: app.workspace.focused(),
        }
    }

    /// A changed title reaches only the chrome, as a terminal's does; any
    /// other change reaches the whole projection.
    fn projection(&self, after: &Self) -> Projection {
        if self == after {
            return Projection::Unchanged;
        }
        let retitled = match (&self.card, &after.card) {
            (Some(before), Some(after)) => {
                before.title != after.title
                    && CardState {
                        title: after.title.clone(),
                        ..before.clone()
                    } == *after
            }
            _ => false,
        };
        let others_unchanged = self.presence == after.presence
            && self.channel_title == after.channel_title
            && self.scope == after.scope
            && self.activity == after.activity
            && self.attention == after.attention
            && self.schedules == after.schedules
            && self.attention_stale == after.attention_stale
            && self.update == after.update
            && self.preview == after.preview
            && self.cards == after.cards
            && self.channels == after.channels
            && self.active_channel == after.active_channel
            && self.focused == after.focused;
        if retitled && others_unchanged {
            Projection::Chrome
        } else {
            Projection::Full
        }
    }
}

struct AccountRecovery {
    source: chat::Session,
    committed: bool,
    /// Only a composer submission that has never reached a provider can be
    /// sent after handoff. An exhausted/failed provider turn is never replayed.
    submit: Option<AutomaticSend>,
}

/// Give higher-priority backups a brief chance once any backup is confirmed.
const ROUTING_PRIORITY_GRACE: Duration = Duration::from_millis(350);

/// A Send waiting for current quota. It still belongs to the same draft and
/// conversation when the readings arrive, or the person must send again.
struct RoutingSend {
    receipt: Arc<()>,
    remaining: BTreeSet<AccountId>,
    confirmed: BTreeSet<AccountId>,
    deadline: Instant,
    priority_deadline: Option<Instant>,
    source: Account,
    revision: u64,
    turn_generation: u64,
    launch: chat::Launch,
    settings: SendSettings,
}

struct SendSettings {
    permission_mode: Option<String>,
    model: Option<String>,
    reasoning: Option<String>,
}

impl SendSettings {
    fn shown(runtime: &Runtime) -> Self {
        let model = runtime.chosen_model();
        Self {
            permission_mode: runtime.chosen_permission_mode().map(str::to_owned),
            model: model.id.map(str::to_owned),
            reasoning: model.reasoning.map(str::to_owned),
        }
    }
}

/// The send that asked for an automatic account switch. It goes once the
/// conversation is on the other account, unless the person cancels it first.
struct AutomaticSend {
    /// The composer revision that was sent; an edit since then sends nothing.
    revision: u64,
    mode: PromptMode,
    settings: SendSettings,
    cancel: SwitchCancel,
    /// How far the switch had gone when the person cancelled the send.
    cancelled: Option<Cancelled>,
}

#[derive(Clone)]
enum SharedChatAttachment {
    Upgrade(chat::Session),
    Reissued(chat::Session),
}

impl SharedChatAttachment {
    fn session(&self) -> &chat::Session {
        match self {
            Self::Upgrade(session) | Self::Reissued(session) => session,
        }
    }
}

struct Attempt {
    target: Target,
    /// Whether this begins the launch or puts a saved conversation back,
    /// which decides whether a failure is reported as a start or a reopen.
    intent: chat::Intent,
    session: chat::Session,
    recovery: Option<AccountRecovery>,
    /// A new reader can close before this exact attachment reaches Ready.
    disconnect: Option<String>,
    upgrade_committed: bool,
    /// Whether the daemon-prepared successor of a stranded retained card has
    /// been saved in that card's place.
    resume_committed: bool,
    /// Exact target from the shared view, checked again when attachment completes.
    shared_attachment: Option<SharedChatAttachment>,
    /// Scope and observer proof for an attach that does not admit the view.
    reopening_admission: Option<(crate::workspace_model::views::Scope, HostSessionProof)>,
}

struct LocalReturn {
    /// The conversation being given up.
    session: chat::Session,
    /// What the terminal that takes the chat's place runs.
    launch: LaunchRecipe,
    /// Whether the terminal resumes the conversation, and so must not start
    /// beside an actor that may still hold it.
    resumes: bool,
}

/// One operation owns an existing card at a time. A card absent from this map
/// is ready for input; its runtime and durable descriptor describe its content.
/// Detached actors have their own target-keyed retirement ledger, since an old
/// actor can still be shutting down while this card starts another one.
enum Phase {
    SavingDraft {
        target: Target,
    },
    SavingHistoryResume(Box<history_resume::Checkpoint>),
    Starting(Box<Attempt>),
    Returning {
        target: Target,
        local: Option<LocalReturn>,
        close_requested: bool,
    },
    Closing {
        target: Target,
        restart: Option<chat::Session>,
    },
}

impl Phase {
    fn target(&self) -> Target {
        match self {
            Self::SavingDraft { target } => *target,
            Self::SavingHistoryResume(checkpoint) => checkpoint.target,
            Self::Starting(attempt) => attempt.target,
            Self::Returning { target, .. } | Self::Closing { target, .. } => *target,
        }
    }
}

const REPLACED_DRAFT: &str = "This draft changed in another window. Nothing was started; your draft is retained, so review it and send again.";

const PANE_MOVING: &str = "This pane is still moving to another channel. Nothing was started; your draft is retained, so send it again once the pane has moved.";

const ALREADY_STARTED: &str = "This conversation has already started, so it can't start again here. Copy your draft into a new chat and send it there.";
const FIRST_SEND_WORKSPACE_UNAVAILABLE: &str =
    "The workspace was unavailable. Your draft is still here. Send it again after reconnecting.";

/// The save intent is private until this exact writer accepts it. Neither
/// shared views nor a provider may borrow a candidate from a pending save.
#[derive(Clone)]
struct DraftStartCheckpoint {
    target: Target,
    attempt: uuid::Uuid,
    source: chat::Session,
    candidate: chat::Session,
    writer: std::sync::Weak<crate::persistence::StateStore>,
    registry: uuid::Uuid,
    scope: Option<crate::workspace_model::views::Scope>,
    backend: Option<(String, String, String)>,
    revision: u64,
    text: String,
    resolved_text: String,
    attachments: Vec<Attachment>,
    model: Option<(String, Option<String>)>,
    /// The permission mode to verify before giving the draft to the provider.
    expected_permission: Option<String>,
    automatic_account: bool,
}

#[derive(Clone)]
pub struct DeviceDraftStartPermission {
    checkpoint: DraftStartCheckpoint,
    shown: String,
    account: Account,
}

#[derive(Clone)]
pub struct LocalDraftStartPermission {
    checkpoint: DraftStartCheckpoint,
    shown: Option<String>,
    requested: String,
    account: Option<Account>,
}

#[derive(Clone, Debug)]
pub struct LocalDraftPermissionResolution {
    mode: Option<String>,
    apply_remembered: bool,
    claude_configured_default: Option<String>,
}

struct HeldChatTransition {
    target: Target,
    registry: uuid::Uuid,
    source: Option<CardKind>,
    scope: Option<crate::workspace_model::views::Scope>,
    action: Action,
}

struct HeldChatFork {
    target: Target,
    registry: uuid::Uuid,
    source: CardKind,
    scope: Option<crate::workspace_model::views::Scope>,
    session: chat::Session,
}

fn draft_start_backend() -> Option<(String, String, String)> {
    crate::device::selected().map(|device| {
        (
            device.name.clone(),
            device.host.clone(),
            device.executable.clone(),
        )
    })
}

/// Why an agent's card that never saved its provider's conversation ID can't
/// reopen it; [`blocked_recovery::Reopen::UnnamedAgent`] says what to do.
fn unnamed_agent_conversation(session: &chat::Session) -> String {
    format!(
        "{} hadn't reported this agent's conversation ID when cagents' background service stopped, so this tab has no saved conversation to reconnect to.",
        session.launch.provider.label()
    )
}

const ANTIGRAVITY_ORIGINAL_HOME_NOTE: &str =
    "Your message wasn’t sent. Antigravity keeps this conversation in its original account home.";
const ANTIGRAVITY_NEW_CHAT_NOTE: &str = "Your message wasn’t sent. Antigravity keeps this conversation in its original account home. You can copy your draft to a new chat on another account.";
const ANTIGRAVITY_ASK: &str = "default";
/// The button that links an Antigravity conversation's account home again.
const RELINK_HOME: &str = "Relink original home";
/// The button that brings a removed account back for its conversation.
const RESTORE_ACCOUNT: &str = "Restore account";
const RELINK_DRAFT_NOTE: &str = "Relink the original account home, then send your draft.";

/// Why sending cannot move a conversation to another account yet: a
/// background subagent holds it, which the daemon would refuse to close.
fn account_switch_hold(snapshot: &chat::Snapshot) -> Option<String> {
    let hold = snapshot.work_hold();
    let held = hold.subagents();
    (!held.is_empty()).then(|| {
        format!(
            "Sending would move this conversation to another account, but it can't move while background work is still going. {} Stop {} in the conversation, then send again.",
            held.detail(),
            held.where_to_stop()
        )
    })
}

/// The account home `session` launches its provider in, as its launch names it.
fn chat_account_home(session: &chat::Session) -> Option<&str> {
    if session.launch.provider == Provider::Antigravity {
        // Its home is an option of its command, not a variable.
        return crate::agent::antigravity::selected_home(&session.launch.recipe.arguments)
            .ok()??
            .to_str();
    }
    let variable = account::home_variable(session.launch.provider)?;
    session
        .launch
        .recipe
        .environment
        .get(variable)
        .map(String::as_str)
}

/// The account a refused start was on, which the account list lost but whose
/// home the device kept.
#[derive(Debug, Clone, PartialEq, Eq)]
struct RestorableAccount {
    provider: Provider,
    key: uuid::Uuid,
    /// Identifies the in-flight restore of this offer.
    request: Option<uuid::Uuid>,
    /// Why the last restore left it unlisted.
    failure: Option<String>,
    /// A draft's message the refusal returned to its composer, sent once the
    /// account is back.
    resend: Option<Resend>,
}

/// What a refused draft was about to send. Once the reader edits the message
/// or chooses another account, it is no longer what they asked to send.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Resend {
    text: String,
    /// The home the draft's account choice names; `None` while it lets the
    /// router choose.
    account: Option<String>,
}

impl Resend {
    fn of(runtime: &Runtime) -> Option<Self> {
        let text = runtime.composer.text();
        (runtime.is_draft() && !text.trim().is_empty()).then(|| Self {
            text,
            account: chat_account_home(&runtime.session).map(str::to_owned),
        })
    }
}

struct CompletedChatQueue {
    source: chat::Session,
    messages: Vec<chat::QueuedMessage>,
    key: Option<ExitedQueueKey>,
    current: bool,
}

impl CompletedChatQueue {
    fn new(
        source: chat::Session,
        messages: Vec<chat::QueuedMessage>,
        current: bool,
    ) -> Option<Self> {
        if !source
            .proof
            .as_ref()
            .is_some_and(HostSessionProof::is_complete)
            || messages.iter().any(|message| !message.editable)
        {
            return None;
        }
        let key = completed_queue_key(source.id, &messages);
        Some(Self {
            source,
            messages,
            key,
            current,
        })
    }

    fn matches(&self, session: &chat::Session) -> bool {
        self.source.id == session.id
            && self.source.proof == session.proof
            && self.source.launch.provider == session.launch.provider
            && self.source.launch.recipe == session.launch.recipe
            && self.source.terminal == session.terminal
            && self.source.owned_codex_listener == session.owned_codex_listener
            && (self.source.launch.session_id == session.launch.session_id
                || self.source.launch.session_id.is_none()
                || session.launch.session_id.is_none())
    }
}

struct PendingCompletedChatQueues {
    target: Target,
    receipts: Vec<CompletedChatQueue>,
}

impl PendingCompletedChatQueues {
    fn push(&mut self, receipt: CompletedChatQueue) {
        if let Some(previous) = self
            .receipts
            .iter_mut()
            .find(|previous| previous.key == receipt.key && previous.matches(&receipt.source))
        {
            previous.current |= receipt.current;
        // One exact archive may be announced at attachment, then the
        // attachment's current actor may complete before Ready is delivered.
        } else if self.receipts.len() < 2 {
            self.receipts.push(receipt);
        }
    }
}

pub(super) struct State {
    channel_names: HashMap<Target, ChannelNameObservation>,
    /// Opening-name reads belonging to each pane's conversation.
    opening_names: HashMap<(CardId, String), opening_name::ReadState>,
    /// The image viewer as a dialog, for an image no conversation shows. A
    /// conversation's own images open in its pane: [`Runtime::image_viewer`].
    pub(super) image_dialog: Option<images::Gallery>,
    sender: async_channel::Sender<(Target, Wake)>,
    receiver: async_channel::Receiver<(Target, Wake)>,
    generation: u64,
    phases: HashMap<CardId, Phase>,
    reopening_checkpoints: HashMap<CardId, pending_admission::ReopeningCheckpoint>,
    reopening_deadline: Option<Instant>,
    draft_checkpoints: HashMap<CardId, DraftStartCheckpoint>,
    routing_sends: HashMap<Target, RoutingSend>,
    /// Cards whose first message waits for its scope's admission. Each one's
    /// `Queued::admission` holds the start; this only finds them.
    admission_holds: HashSet<CardId>,
    /// Cards whose first message came back because the registry refused
    /// their scope; the reconcile that settles the refusal withdraws it.
    view_refusals: HashSet<CardId>,
    /// Transient user intent, never an execution proof. Automatic restoration
    /// cannot acquire this permission; an exact failed History start can retry.
    explicit_starts: HashMap<CardId, (chat::Session, chat::Intent)>,
    /// Starts and restart closes still in flight for a card that has since
    /// been closed, with the conversation each one concerns.
    ///
    /// The card is gone as soon as the user asks, but whatever the request
    /// leaves in the daemon is only known when it answers, so the answer is
    /// what retires it.
    abandoned: HashMap<Target, chat::Session>,
    /// Conversations being given up in the background after their card left.
    retiring: HashSet<Target>,
    first_send_rollbacks: HashMap<CardId, FirstSendRollback>,
    /// Conversations the reader closed, still stopping after their pane left.
    background_closes: HashMap<Target, background_close::Closing>,
    /// Whether the window has resumed the stops its last window saved, as it
    /// opened. Before then a device that answers asks for none of them.
    stops_resumed: bool,
    chat_close_acknowledgements_pending: bool,
    /// Conversations whose last close was refused. Their next close waits on
    /// its pane for the daemon, so a refusal stays where it can be acted on.
    close_refused: HashSet<TerminalId>,
    /// Conversations still running after their close, whose reopen attaches
    /// to what runs them, each with why the daemon refused the close, shown
    /// on the pane that reopens it once attached. None when there is nothing
    /// to report, as when the reader kept it running.
    refusals_to_show: HashMap<TerminalId, Option<String>>,
    /// Closed panes whose conversation has stopped, with that conversation.
    /// A shared view that never heard of the close, as when the window closed
    /// first, can bring one back. Its automatic removal consumes this entry.
    stopped_closes: HashMap<CardId, chat::Session>,
    /// Returned panes waiting for placement, admission or another removal.
    returns_to_remove: HashSet<CardId>,
    /// Whether one of those waited for another pane's removal to finish, and
    /// goes once it has.
    returns_await_removal: bool,
    /// Closed panes a shared view put back, kept out of sight until their
    /// stop settles or their pending removal commits.
    hidden_returns: HashSet<CardId>,
    /// Unsent composer text belonging to a card whose chat runtime has been
    /// dropped.
    ///
    /// Returning a chat card to its terminal view and back used to discard
    /// whatever was typed, which is why leaving the surface at all had to be
    /// refused. Holding the draft here makes the round trip lossless, and the
    /// workspace snapshot saves this stash across a restart.
    drafts: HashMap<CardId, String>,
    draft_attachments: HashMap<CardId, Vec<Attachment>>,
    recovered_draft_selections: HashMap<CardId, pending_admission::RecoveredDraftSelection>,
    restored_draft_queues: HashMap<CardId, RestoredWaiting>,
    /// The model and effort of drafts whose runtime has been dropped, and what
    /// the saved window held, until their draft opens again.
    draft_models: HashMap<CardId, ChatDraftModel>,
    /// The conversation each card attached to when another window started its
    /// draft. If that window's start fails, the shared pane goes back to the
    /// same conversation as a draft, and so does this card.
    peer_started: HashMap<CardId, TerminalId>,
    /// The provider queue each card last saved, until a connection to its
    /// conversation shows whether the provider that held it is still there.
    waiting: HashMap<CardId, SavedQueue>,
    /// Exit receipts whose draft is currently between runtimes.
    restored_queues: HashMap<CardId, RestoredQueue>,
    /// Complete queue recoveries awaiting their first ordered workspace offer.
    pub(super) pending_queue_checkpoints: HashSet<(CardId, ExitedQueueKey)>,
    /// An authenticated exit can be delivered before its start installs the runtime.
    completed_queues: HashMap<CardId, PendingCompletedChatQueues>,
    /// The chats whose docked queue the reader folded, so that each action
    /// checks only them for a queue that has since emptied.
    folded_queues: HashSet<Target>,
    /// What the reader confirmed a card's close discards, for the
    /// conversation the question was about, so that close keeps no more
    /// than the rest to bring back.
    confirmed_losses: HashMap<CardId, (TerminalId, ConfirmedLoss)>,
    /// Cards reopening a conversation with the message their last card was
    /// still sending as it closed, with what the reader had said before it.
    /// Their composer drops it once the transcript shows it arrived.
    sending_on_close: HashMap<CardId, SentAfter>,
    /// Delivery checks waiting for their composer runtime to attach.
    draft_deliveries: HashMap<CardId, ChatDraftDelivery>,
    /// Drafts another window started, whose cards are attaching to that
    /// conversation. Their carried-over unsent text may repeat its first
    /// message, which is checked once the transcript shows it.
    started_elsewhere: HashSet<CardId>,
    /// Automatically opened placeholders, discarded when their scope is left
    /// until the reader puts work into them or starts their conversation.
    default_chats: HashSet<CardId>,
    parked: HashMap<CardId, Box<Runtime>>,
    /// The cards whose saved conversation cannot be resumed by trying again.
    ///
    /// A card in this set has no chat runtime to hold the offer, because its
    /// start never produced one, so the failed card itself has to carry it.
    fresh_offers: HashSet<CardId>,
    /// Capacity failures before a chat runtime exists (saved-pane hydration).
    capacity_offers: HashSet<CardId>,
    /// Starts refused as nonretryable before a runtime exists.
    blocked_starts: HashMap<CardId, blocked_recovery::BlockedStart>,
    /// Fresh starts that need the daemon to acknowledge their shared source edit.
    fresh_starts: HashMap<CardId, blocked_recovery::PendingFreshStart>,
    deferred_pane_resumes: HashMap<CardId, pane_resume::DeferredResume>,
    /// A message to resume a conversation's stopped work, held for a card
    /// reopening without a chat runtime until its conversation attaches.
    held_for_start: HashMap<CardId, HeldUpdateResume>,
    /// Prompts a confirmed update held, saved by an earlier window, for each
    /// chat to send once it can: see [`crate::model::UpdateHeldPrompt`].
    held_for_update: HashMap<CardId, Vec<crate::model::UpdateHeldPrompt>>,
    /// Cards given a message to resume stopped work that are on their way
    /// to taking it, with how many more of their pane's ways back they may
    /// still take for it. Once attached, one whose provider is still stopped
    /// takes the way back to send it, as a reconnect that comes back as saved
    /// history then starts a provider.
    resuming_on_attach: HashMap<CardId, u8>,
    /// What the daemon last said about its update restore, for the panes
    /// that wait on it.
    update_recovery: update_recovery::Watch,
    /// The conversations that lost their connection and are being put back
    /// without being asked.
    reattach: reattach::Reattach,
    held_workspace_transitions: Vec<HeldChatTransition>,
    held_workspace_forks: Vec<HeldChatFork>,
    held_background_reopens: Vec<background_close::HeldBackgroundReopen>,
    /// Expanded diagnostics belong to the exact failed source, never a replacement.
    blocked_details: HashMap<CardId, chat::Session>,
    removed_accounts: HashSet<CardId>,
    /// Cards refused because the account list does not name their account,
    /// whose home is still on the device and can be restored.
    restorable_accounts: HashMap<CardId, RestorableAccount>,
    /// Remembered models that a launch refused in this window.
    rejected_draft_models: HashMap<Provider, String>,
    /// What the reader last copied or cut from a composer, when it named the
    /// draft's images, which pasting it into another draft brings along.
    copied_images: Option<draft_images::Copied>,
    /// Dictation: the helper, the pane listening, and the model download.
    pub(super) dictation: dictation::Shared,
}
impl Default for State {
    fn default() -> Self {
        let (sender, receiver) = async_channel::unbounded();
        Self {
            image_dialog: None,
            channel_names: HashMap::new(),
            opening_names: HashMap::new(),
            sender,
            receiver,
            generation: 0,
            phases: HashMap::new(),
            reopening_checkpoints: HashMap::new(),
            reopening_deadline: None,
            draft_checkpoints: HashMap::new(),
            routing_sends: HashMap::new(),
            admission_holds: HashSet::new(),
            view_refusals: HashSet::new(),
            explicit_starts: HashMap::new(),
            abandoned: HashMap::new(),
            retiring: HashSet::new(),
            first_send_rollbacks: HashMap::new(),
            background_closes: HashMap::new(),
            stops_resumed: false,
            chat_close_acknowledgements_pending: false,
            close_refused: HashSet::new(),
            refusals_to_show: HashMap::new(),
            stopped_closes: HashMap::new(),
            returns_to_remove: HashSet::new(),
            returns_await_removal: false,
            hidden_returns: HashSet::new(),
            drafts: HashMap::new(),
            draft_attachments: HashMap::new(),
            recovered_draft_selections: HashMap::new(),
            restored_draft_queues: HashMap::new(),
            draft_models: HashMap::new(),
            peer_started: HashMap::new(),
            waiting: HashMap::new(),
            restored_queues: HashMap::new(),
            pending_queue_checkpoints: HashSet::new(),
            completed_queues: HashMap::new(),
            folded_queues: HashSet::new(),
            confirmed_losses: HashMap::new(),
            sending_on_close: HashMap::new(),
            draft_deliveries: HashMap::new(),
            started_elsewhere: HashSet::new(),
            default_chats: HashSet::new(),
            parked: HashMap::new(),
            fresh_offers: HashSet::new(),
            capacity_offers: HashSet::new(),
            blocked_starts: HashMap::new(),
            fresh_starts: HashMap::new(),
            deferred_pane_resumes: HashMap::new(),
            held_for_start: HashMap::new(),
            held_for_update: HashMap::new(),
            resuming_on_attach: HashMap::new(),
            update_recovery: update_recovery::Watch::default(),
            reattach: reattach::Reattach::default(),
            held_workspace_transitions: Vec::new(),
            held_workspace_forks: Vec::new(),
            held_background_reopens: Vec::new(),
            blocked_details: HashMap::new(),
            removed_accounts: HashSet::new(),
            restorable_accounts: HashMap::new(),
            rejected_draft_models: HashMap::new(),
            copied_images: None,
            dictation: dictation::Shared::default(),
        }
    }
}
impl State {
    pub(super) fn for_workspace(workspace: &WorkspaceState) -> Self {
        let mut state = Self::with_draft_attachments(
            workspace.chat_drafts.clone(),
            workspace.chat_draft_attachments.clone(),
        )
        .with_waiting_messages(workspace.chat_waiting_messages.clone())
        .with_draft_models(workspace.chat_draft_models.clone());
        state
            .held_for_update
            .clone_from(&workspace.chat_update_held);
        state
            .draft_deliveries
            .clone_from(&workspace.chat_draft_deliveries);
        if !workspace.pending_chat_pane_removals.is_empty() {
            state
                .hidden_returns
                .extend(workspace.cards.iter().filter_map(|saved| {
                    let source = workspace.pending_chat_pane_removals.get(&saved.id)?;
                    (saved.existence.is_open()
                        && matches!(&saved.kind, CardKind::Chat(session)
                    if background_close::returned_pane_source_matches(source, session)))
                    .then_some(saved.id)
                }));
        }
        state
    }

    #[cfg(test)]
    pub(super) fn with_drafts(drafts: HashMap<CardId, String>) -> Self {
        Self {
            drafts,
            ..Self::default()
        }
    }
    pub(super) fn with_draft_attachments(
        drafts: HashMap<CardId, String>,
        draft_attachments: HashMap<CardId, Vec<Attachment>>,
    ) -> Self {
        Self {
            drafts,
            draft_attachments,
            ..Self::default()
        }
    }
    pub(super) fn with_waiting_messages(mut self, waiting: HashMap<CardId, SavedQueue>) -> Self {
        for (card, mut queue) in waiting {
            if let Some(restored) = queue.restored.take() {
                self.restored_queues.insert(card, restored);
            }
            if !queue.is_empty() {
                self.waiting.insert(card, queue);
            }
        }
        self
    }
    pub(super) fn with_draft_models(mut self, models: HashMap<CardId, ChatDraftModel>) -> Self {
        self.draft_models = models;
        self
    }
}

impl State {
    /// Give parked chats a changed syntax theme: one can still be warm, and is
    /// shown again as it is.
    pub(super) fn set_parked_syntax_theme(
        &mut self,
        theme: crate::settings::SyntaxTheme,
    ) -> Task<Message> {
        Task::batch(
            self.parked
                .values_mut()
                .map(|runtime| runtime.change_syntax_theme(theme)),
        )
    }

    pub(super) fn transition_pending(&self) -> bool {
        !self.phases.is_empty() || !self.abandoned.is_empty() || !self.retiring.is_empty()
    }

    /// Whether a closed chat's conversation is still being stopped. Its pane
    /// is gone, so this holds nothing the reader is looking at; only work that
    /// replaces the daemon or the process hearing its answer waits for it.
    /// A stop parked while its computer is away waits for nothing here: it
    /// is saved, and the next window resumes it.
    pub(super) fn closing_in_background(&self) -> bool {
        self.background_closes
            .values()
            .any(|closing| !closing.parked)
    }

    pub(super) fn close_handoffs_pending(&self) -> bool {
        self.background_closes
            .values()
            .any(|closing| closing.awaiting_acceptance)
    }

    fn attempt(&self, card: CardId) -> Option<&Attempt> {
        match self.phases.get(&card) {
            Some(Phase::Starting(attempt)) => Some(attempt),
            _ => None,
        }
    }

    /// Completion messages may consume only the operation they were issued
    /// for, never a newer operation now occupying the same card.
    fn finish(&mut self, target: Target, expected: impl FnOnce(&Phase) -> bool) -> Option<Phase> {
        let phase = self.phases.get(&target.card)?;
        if phase.target() != target || !expected(phase) {
            return None;
        }
        self.phases.remove(&target.card)
    }

    /// A target no runtime or attempt holds, for a request of its own.
    fn next_target(&mut self, card: CardId) -> Target {
        self.generation = self.generation.wrapping_add(1).max(1);
        Target {
            card,
            generation: self.generation,
        }
    }
}

/// FNV-1a over the last bytes of `text`, seeded with `seed` and the text's
/// byte length.
///
/// This bounded digest is a hint, not proof of complete content identity.
/// Earlier bytes may differ while length and trailing bytes remain identical.
fn tail_digest(seed: u64, text: &str) -> u64 {
    const WINDOW: usize = 64;
    let bytes = text.as_bytes();
    let mut hash = seed ^ text.len() as u64;
    for byte in &bytes[bytes.len().saturating_sub(WINDOW)..] {
        hash ^= u64::from(*byte);
        hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
    }
    hash
}

/// A bounded hint describing an item's shape, length and trailing bytes.
///
/// Different complete contents can have the same token. Reusing a presentation
/// requires immutable item identity or exact content equality; extending its
/// parser additionally requires the exact previous text prefix.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
struct ChangeToken {
    /// The content variant plus the flags that sit beside its text.
    shape: u8,
    /// Byte length of the field that streams, so a pure append is recognized
    /// and its suffix located.
    body: usize,
    /// Digest over the tail of every field.
    digest: u64,
}

impl ChangeToken {
    /// Text's shape carries both flags that sit beside its body, because a
    /// message that turns from commentary into an answer must not be mistaken
    /// for an append of the same length.
    fn text_shape(thinking: bool, phase: chat::Phase) -> u8 {
        u8::from(thinking) | (u8::from(phase == chat::Phase::Commentary) << 1)
    }
    fn status_offset(status: chat::ToolStatus) -> u8 {
        match status {
            chat::ToolStatus::Running => 0,
            chat::ToolStatus::Succeeded => 1,
            chat::ToolStatus::Failed => 2,
            chat::ToolStatus::Denied => 3,
            chat::ToolStatus::Stopped => 4,
            chat::ToolStatus::Waiting => 5,
            chat::ToolStatus::Ended => 6,
        }
    }
    /// Folds a number into a digest so a field that is not a string still
    /// changes the token. An exit code arriving on a command whose output is
    /// already complete is exactly that case.
    fn mix(digest: u64, value: u64) -> u64 {
        (digest ^ value).wrapping_mul(0x0000_0100_0000_01b3)
    }
    fn of(content: &ItemContent) -> Self {
        match content {
            ItemContent::Text {
                text,
                thinking,
                phase,
            } => Self {
                shape: Self::text_shape(*thinking, *phase),
                body: text.len(),
                digest: tail_digest(0, text),
            },
            ItemContent::Command {
                label,
                command,
                working_directory,
                action,
                status,
                exit_code,
                duration_ms,
                output,
            } => Self {
                shape: 4 + Self::status_offset(*status),
                body: output.len(),
                digest: Self::mix(
                    Self::mix(
                        tail_digest(
                            tail_digest(
                                tail_digest(tail_digest(0, label), command),
                                working_directory,
                            ),
                            output,
                        ),
                        exit_code.map_or(u64::MAX, |code| code as i64 as u64),
                    ),
                    duration_ms.unwrap_or(u64::MAX) ^ u64::from(*action as u8),
                ),
            },
            ItemContent::Changes { changes, status } => Self {
                shape: 9 + Self::status_offset(*status),
                body: changes.last().map_or(0, |change| change.diff.len()),
                digest: changes.iter().fold(
                    Self::mix(0, changes.len() as u64),
                    |digest, change| {
                        // The kind is folded in as its discriminant so an
                        // add that becomes a rename is a change even when
                        // the path and the patch are untouched, and a
                        // rename's source path with it, because the detail
                        // prints it and it is the one field of the variant
                        // that nothing else in this digest covers.
                        let digest = Self::mix(
                            tail_digest(tail_digest(digest, &change.path), &change.diff),
                            match &change.kind {
                                chat::ChangeKind::Added => 0,
                                chat::ChangeKind::Deleted => 1,
                                chat::ChangeKind::Updated => 2,
                                chat::ChangeKind::Renamed { .. } => 3,
                            },
                        );
                        match &change.kind {
                            chat::ChangeKind::Renamed { from } => tail_digest(digest, from),
                            _ => digest,
                        }
                    },
                ),
            },
            ItemContent::WebSearch { query, results } => Self {
                shape: 14,
                body: results.len(),
                digest: results
                    .iter()
                    .fold(tail_digest(0, query), |digest, result| {
                        tail_digest(
                            tail_digest(tail_digest(digest, &result.title), &result.url),
                            &result.snippet,
                        )
                    }),
            },
            ItemContent::Tool {
                name,
                input,
                output,
                status,
            } => Self {
                shape: 15 + Self::status_offset(*status),
                body: output.len(),
                digest: tail_digest(tail_digest(tail_digest(0, name), input), output),
            },
            ItemContent::Image {
                path, description, ..
            } => Self {
                shape: 20,
                body: path.len(),
                digest: tail_digest(tail_digest(0, path), description),
            },
            ItemContent::Delivery {
                kind,
                from,
                sender,
                summary,
                body,
            } => Self {
                shape: match kind {
                    chat::DeliveryKind::Report => 21,
                    chat::DeliveryKind::Message => 22,
                    chat::DeliveryKind::Notice => 23,
                },
                body: body.len(),
                digest: [from, sender, summary, body]
                    .into_iter()
                    .fold(0, |digest, field| tail_digest(digest, field)),
            },
        }
    }
    /// The item's body when the only change since this token was taken is bytes
    /// appended to it, so the cached parse can be extended instead of redone.
    #[cfg(test)]
    fn appended<'a>(&self, previous: &str, content: &'a ItemContent) -> Option<&'a str> {
        self.appended_known(previous, content, false)
    }
    fn appended_known<'a>(
        &self,
        previous: &str,
        content: &'a ItemContent,
        proven: bool,
    ) -> Option<&'a str> {
        let ItemContent::Text {
            text,
            thinking,
            phase,
        } = content
        else {
            return None;
        };
        if self.shape != Self::text_shape(*thinking, *phase) || text.len() <= self.body {
            return None;
        }
        // `get` also rejects a rewrite that left the old length mid-character.
        if proven {
            return Some(text.as_str());
        }
        let parsed = text.get(..self.body)?;
        (parsed == previous).then_some(text.as_str())
    }
}

/// An elapsed time at the precision a reader can act on.
///
/// Sub-second work is reported in milliseconds because the difference between
/// 4 ms and 400 ms is the difference between a cache hit and a process launch;
/// past a second the milliseconds stop carrying information.
pub(super) fn format_duration(millis: u64) -> String {
    match millis {
        0..1_000 => format!("{millis}ms"),
        1_000..60_000 => format!("{:.1}s", millis as f64 / 1_000.0),
        _ => format!("{}m {}s", millis / 60_000, (millis % 60_000) / 1_000),
    }
}

/// Remember reader choices across bounded history pages without retaining transcript bodies.
fn reconcile_disclosure(opened: &mut Revised<HashMap<String, bool>>, turns: &[turn::Turn]) {
    if opened.len() > 4096 {
        let keys: HashSet<&str> = turns.iter().map(|turn| turn.key.as_str()).collect();
        if opened.keys().any(|key| !keys.contains(key.as_str())) {
            opened.edit().retain(|key, _| keys.contains(key.as_str()));
        }
    }
}

/// A page can retain a tool while evicting the prompt that named its group.
/// Match overlapping stable tool IDs before replacing the bounded snapshot.
fn carry_step_disclosures(
    opened: &mut Revised<HashMap<String, bool>>,
    search: &mut find::Disclosure,
    previous: &[turn::Turn],
    previous_items: &[Arc<chat::Item>],
    next: &[turn::Turn],
    next_items: &[Arc<chat::Item>],
) {
    // Streaming and status updates normally keep every group identity. No
    // disclosure can move in that case, so avoid scratch maps on the hot path.
    if previous.len() == next.len()
        && previous
            .iter()
            .zip(next)
            .all(|(old, new)| old.key == new.key)
    {
        return;
    }
    let choices: Vec<_> = previous
        .iter()
        .map(|turn| search.reader_turn(&turn.key, opened))
        .collect();
    let owners: HashMap<_, _> = previous
        .iter()
        .enumerate()
        .flat_map(|(index, turn)| {
            turn.steps
                .iter()
                .filter_map(move |step| Some((previous_items.get(step.index)?.id.as_str(), index)))
        })
        .collect();
    let previous_keys: HashSet<_> = previous.iter().map(|turn| turn.key.as_str()).collect();
    for turn in next {
        if previous_keys.contains(turn.key.as_str()) {
            continue;
        }
        // At most one counter per loaded group, never retained transcript data.
        let mut overlap = vec![0usize; previous.len()];
        for step in &turn.steps {
            if let Some(owner) = next_items
                .get(step.index)
                .and_then(|item| owners.get(item.id.as_str()))
                && choices[*owner].is_some()
            {
                overlap[*owner] += 1;
            }
        }
        if let Some((owner, count)) = overlap
            .iter()
            .enumerate()
            .max_by_key(|(index, count)| (**count, std::cmp::Reverse(*index)))
            && *count > 0
            && let Some(choice) = choices[owner]
        {
            search.inherit_turn(&turn.key, choice, opened);
        }
    }
}

/// A message the reader had open stays in view when the next one folds the
/// two into a group: the group they now share opens over it, as a lone
/// step's does when a second joins it. Only a group the messages newly
/// formed, which the reader has made no choice about.
fn open_folded_messages(
    opened: &mut Revised<HashMap<String, bool>>,
    search: &mut find::Disclosure,
    expanded: &HashSet<String>,
    previous: &[turn::Turn],
    next: &[turn::Turn],
    next_items: &[Arc<chat::Item>],
) {
    for (index, turn) in next.iter().enumerate().filter(|(_, turn)| turn.messages) {
        let Some(first) = turn
            .steps
            .first()
            .and_then(|step| next_items.get(step.index))
        else {
            continue;
        };
        if !expanded.contains(&first.id) || search.reader_turn(&turn.key, opened).is_some() {
            continue;
        }
        let was = previous
            .get(index)
            .filter(|old| old.key == turn.key)
            .or_else(|| previous.iter().find(|old| old.key == turn.key));
        if was.is_some_and(|old| old.messages) {
            continue;
        }
        // A message the search opened opens its group for the search too,
        // which gives both back when it ends.
        if search.opened_item(&first.id) {
            search.turn(&turn.key, opened);
        } else {
            search.inherit_turn(&turn.key, true, opened);
        }
    }
}

/// How a step ended when that is worth a word: without doing what it was
/// asked. A step that worked says nothing, as its group's mark already does,
/// and one still running says so in its verb ("Running", "Editing").
fn unsettled_word(status: chat::ToolStatus) -> Option<&'static str> {
    let settled = matches!(
        status,
        chat::ToolStatus::Succeeded | chat::ToolStatus::Running
    );
    (!settled).then(|| status_word(status))
}

fn status_word(status: chat::ToolStatus) -> &'static str {
    match status {
        chat::ToolStatus::Running => "Running",
        chat::ToolStatus::Succeeded => "Completed",
        chat::ToolStatus::Failed => "Failed",
        chat::ToolStatus::Denied => "Denied",
        chat::ToolStatus::Stopped => "Stopped",
        chat::ToolStatus::Ended => "Ended",
        chat::ToolStatus::Waiting => "Waiting on background work",
    }
}

/// `parts` as one copied text, its empty parts left out.
fn joined(parts: &[&str]) -> Option<String> {
    let text = parts
        .iter()
        .copied()
        .filter(|part| !part.is_empty())
        .collect::<Vec<_>>()
        .join("\n\n");
    (!text.is_empty()).then_some(text)
}

/// What a copy control hands the reader.
///
/// Every step variant answers, because a control that silently does nothing is
/// worse than no control: a command's output and a tool's result are only
/// reachable through their step's detail, so this is the only way out of the
/// transcript for them. `Text` is the whole step as a reader would quote it;
/// `Input` and `Output` are the individual blocks their own headers offer.
fn copy_text(part: CopyPart, content: &ItemContent) -> Option<String> {
    match (part, content) {
        (CopyPart::Text, ItemContent::Text { text, .. }) => joined(&[text]),
        (
            CopyPart::Text,
            ItemContent::Command {
                command, output, ..
            },
        ) => joined(&[command, output]),
        (CopyPart::Text, ItemContent::Changes { changes, .. }) => joined(
            &changes
                .iter()
                .map(|change| change.diff.as_str())
                .collect::<Vec<_>>(),
        ),
        (CopyPart::Text, ItemContent::WebSearch { query, results }) => {
            let mut text = query.clone();
            for result in results {
                text.push_str("\n\n");
                text.push_str(&result.title);
                text.push('\n');
                text.push_str(&result.url);
            }
            Some(text)
        }
        (CopyPart::Text, ItemContent::Tool { input, output, .. }) => joined(&[
            &tool_text::tool_input(input).0,
            &tool_text::tool_output(output).0,
        ]),
        (
            CopyPart::Text,
            ItemContent::Image {
                path, description, ..
            },
        ) => joined(&[description, path]),
        // A delivery's heading names its sender as this conversation lists
        // it, which only the runtime knows: see `Runtime::item_copy_text`.
        (CopyPart::Text, ItemContent::Delivery { .. }) => None,
        // A command has no separate input block, so its header offers the
        // command line under the same name the tool detail uses for one.
        (CopyPart::Input, ItemContent::Command { command, .. }) => joined(&[command]),
        (CopyPart::Input, ItemContent::Tool { input, .. }) => {
            joined(&[&tool_text::tool_input(input).0])
        }
        (CopyPart::Sent, ItemContent::Tool { input, .. }) => joined(&[input]),
        (CopyPart::Output, ItemContent::Command { output, .. }) => joined(&[output]),
        (CopyPart::Output, ItemContent::Tool { output, .. }) => {
            joined(&[&tool_text::tool_output(output).0])
        }
        (CopyPart::Received, ItemContent::Tool { output, .. }) => joined(&[output]),
        // The code blocks of a Markdown answer are the cache's own, resolved
        // by the caller before it reaches this.
        (CopyPart::Change(index), ItemContent::Changes { changes, .. }) => {
            changes.get(index).map(|change| change.diff.clone())
        }
        (CopyPart::Change(_), _)
        | (CopyPart::Input | CopyPart::Sent | CopyPart::Output | CopyPart::Received, _) => None,
        // A step's words are the runtime's reading of the command; without
        // one, its row copies what the whole command did.
        (CopyPart::Step(_), _) => copy_text(CopyPart::Text, content),
    }
}

impl Runtime {
    /// The IDs of the prompts the conversation waits on.
    pub(super) fn waiting_requests(&self) -> impl Iterator<Item = &str> {
        self.snapshot
            .requests
            .iter()
            .map(|request| request.id.as_str())
    }

    /// What a copy control hands the reader for `content`, as [`copy_text`]
    /// says it, except that a delivery's heading is the one its row shows,
    /// naming its sender by name rather than by the provider's ID.
    pub(super) fn item_copy_text(&self, part: CopyPart, content: &ItemContent) -> Option<String> {
        match (&part, content) {
            (
                CopyPart::Text,
                ItemContent::Delivery {
                    kind,
                    from,
                    sender,
                    summary,
                    body,
                },
            ) => joined(&[
                &self.delivery_heading(*kind, from, sender, summary, body),
                body,
            ]),
            _ => copy_text(part, content),
        }
    }
}

#[cfg(test)]
fn contains_text(content: &ItemContent, directory: &str, query: &str) -> bool {
    match content {
        ItemContent::Text { text, .. } => find::contains(text, query),
        ItemContent::Command {
            command,
            output,
            label,
            working_directory,
            ..
        } => {
            find::contains(command, query)
                || find::contains(output, query)
                || find::contains(label, query)
                || turn::command_directory(working_directory, std::path::Path::new(directory))
                    .is_some_and(|shown| find::contains(&shown, query))
        }
        ItemContent::Changes { changes, .. } => changes.iter().any(|change| {
            find::contains(&change.diff, query) || find::contains(&change.path, query) || matches!(&change.kind, chat::ChangeKind::Renamed { from } if find::contains(from, query))
        }),
        ItemContent::Tool {
            name,
            input,
            output,
            ..
        } => {
            find::contains(name, query)
                || find::contains(&tool_text::tool_input(input).0, query)
                || find::contains(&tool_text::tool_output(output).0, query)
        }
        ItemContent::WebSearch {
            query: search,
            results,
        } => {
            find::contains(search, query)
                || results.iter().any(|result| {
                    find::contains(&result.title, query) || find::contains(&result.url, query) || find::contains(&result.snippet, query)
                })
        }
        ItemContent::Image { path, description, .. } => {
            find::contains(path, query) || find::contains(description, query)
        }
        ItemContent::Delivery {
            from,
            sender,
            summary,
            body,
            ..
        } => {
            find::contains(from, query)
                || find::contains(sender, query)
                || find::contains(summary, query)
                || find::contains(body, query)
        }
    }
}

/// One transcript item's presentation, retained across refreshes.
///
/// Retain the immutable item without copying its body. Tail tokens are cheap
/// hints; exact content comparisons authorize parser and presentation reuse.
struct CachedItem {
    preparing: bool,
    /// The worker produced this presentation with the answer still open.
    /// Finalize it when the answer ends, even if switching tabs retired its
    /// streaming parser.
    prepared_while_growing: bool,
    /// A nonselectable loading caption, never conversation content.
    placeholder: bool,
    stamp: Option<(u64, String, String)>,
    preview: tool_text::Preview,
    tool_input: Option<tool_text::ToolText>,
    prepared_tools: Option<Arc<tool_text::PreparedSources>>,
    tool_output: Option<tool_text::ToolText>,
    patches: Vec<tool_text::ToolText>,
    /// What an edit's cards show of each file it changed, one per change,
    /// each read when its card is first drawn and kept while the item's
    /// changes stay the same. Empty for any other item.
    edits: Arc<[edit_card::Slot]>,
    token: ChangeToken,
    item: Option<Arc<chat::Item>>,
    /// Unique presentation identity for retained turns, including tail collisions.
    revision: u64,
    /// Changes only when the item is presented anew rather than carried on
    /// from the one before, with new scroll memory, figures and layout
    /// caches. A Markdown block is kept by its own content and this, so a
    /// streamed update does not build every block again, but a kept block
    /// never outlives the handles it was built with.
    presentation: u64,
    /// Changes when a full-context layout one of its paragraphs or fences
    /// waited for arrives. A kept Markdown block lays out from the layout it
    /// was built with, so it is built again to take up the new one.
    flow_revision: u64,
    diagnostic: bool,
    report_expanded: Option<bool>,
    /// The body as the Markdown parser is given it, resumed on each append.
    source: markdown_source::Source,
    prose_start: logical_prose::ProseStart,
    reference_rows: Option<std::sync::Weak<logical_prose::ReferenceRows>>,
    markdown: markdown::Content,
    reasoning: Option<reasoning::Preview>,
    /// What an incoming message's row previews of its body.
    message_preview: Option<String>,
    document: Option<prose_document::Document>,
    prompt: Option<Box<prompt::Prepared>>,
    literal: Option<literal_content::Content>,
    flow_cache: flow_layout::Cache,
    reader_memory: scroll::Memory,
    reader_context: Option<String>,
    /// The conversation's Markdown images, which this item's images draw from.
    figures: images::figure::Shared,
    fences: syntax_fences::Fences,
    /// A step's trailing metadata — exit status and duration — formed once per
    /// change rather than once per frame.
    detail: Option<String>,
    image: Option<iced::widget::image::Handle>,
    image_source: Option<Arc<chat::Item>>,
    image_item: Option<Arc<chat::Item>>,
    image_unavailable: bool,
    /// The app's stored copy of the picture couldn't be read, so no other
    /// app could be given it either; otherwise its bytes were read and only
    /// drawing them here failed.
    image_unreadable: bool,
    image_error: Option<String>,
    image_attempt: u64,
    image_wait: Option<images::Pressure>,
    image_evicted: bool,
    /// The size the preview is read at, which is where it is drawn: alone,
    /// or as a tile beside other pictures.
    image_fit: Option<images::Fit>,
    /// Whether the preview's pixels are the whole picture, which fitted the
    /// size it was read at, so copying it needs no second read.
    image_whole: bool,
    /// The decoded preview's pixel size, kept after its pixels are released
    /// so the preview's room is held while they are read again.
    image_size: Option<(u32, u32)>,
    /// What the step did to work with other agents, where it did.
    coordination: Option<Box<coordination::Coordinated>>,
    /// What a plain tool call's row says it did, read from its input once
    /// per change to the call rather than while drawing or regrouping.
    title: Option<tool_title::Title>,
    /// What a shell command did, as a reader would tell it: read from the
    /// command once per change to it, like a tool call's title.
    reading: Option<Box<chat::command_reading::Reading>>,
    /// The pull requests the prepared text links to or mentions by number,
    /// so a change of labels finds what it relabels without reading any
    /// text.
    pull_request_links: Arc<[pull_request_links::Named]>,
}
impl Drop for CachedItem {
    fn drop(&mut self) {
        if self.markdown.has_retained_allocations()
            || self.source.retained_capacity() != 0
            || !self.fences.is_empty()
            || self.prepared_tools.is_some()
            || self.prompt.is_some()
        {
            preparation::retire_presentation(preparation::Presentation {
                parsed: preparation::Parsed {
                    source: std::mem::take(&mut self.source),
                    markdown: std::mem::take(&mut self.markdown),
                },
                fences: std::mem::take(&mut self.fences),
                item: self.item.take(),
                prepared_tools: self.prepared_tools.take(),
                prompt: self.prompt.take(),
            });
        }
    }
}

/// What grouping reads from a transcript's presentations, each formed once
/// per change to its item.
struct Presentations<'c>(&'c HashMap<String, CachedItem>);

impl<'c> turn::Presented<'c> for Presentations<'c> {
    fn coordinated(&self, item: &chat::Item) -> Option<&'c coordination::Coordinated> {
        self.0.get(&item.id)?.coordination.as_deref()
    }
    fn titled(&self, item: &chat::Item) -> Option<&'c tool_title::Title> {
        self.0.get(&item.id)?.title_of(item)
    }
    fn reading(&self, item: &chat::Item) -> Option<&'c chat::command_reading::Reading> {
        self.0.get(&item.id)?.reading_of(item)
    }
}

/// What a live transcript's grouping reads: its presentations, and the
/// failure notices it retains outside its items.
struct Grouping<'c> {
    presentations: Presentations<'c>,
    provider: Provider,
    failures: &'c [failure::Note],
    working: bool,
    subagents: &'c [chat::Subagent],
    addresses: &'c std::collections::BTreeMap<String, String>,
    /// Whether the lead's plan card is pinned over this transcript.
    plan_pinned: bool,
    directory: &'c std::path::Path,
}

impl<'c> turn::Presented<'c> for Grouping<'c> {
    fn directory(&self) -> Option<&'c std::path::Path> {
        Some(self.directory)
    }
    fn coordinated(&self, item: &chat::Item) -> Option<&'c coordination::Coordinated> {
        self.presentations.coordinated(item)
    }
    fn titled(&self, item: &chat::Item) -> Option<&'c tool_title::Title> {
        self.presentations.titled(item)
    }
    fn reading(&self, item: &chat::Item) -> Option<&'c chat::command_reading::Reading> {
        self.presentations.reading(item)
    }
    fn separates(&self, typed: &chat::Item, incoming: &chat::Item) -> bool {
        failure::separates_prompt(self.provider, self.failures, &typed.id, &incoming.id)
    }
    fn working(&self) -> bool {
        self.working
    }
    fn listed(&self, address: &str) -> Option<&'c str> {
        self.addresses.get(address).map(String::as_str)
    }
    fn publishes_plan(&self, item: &chat::Item) -> bool {
        // Claude Code's to-do list is the conversation's plan, whether
        // written whole or a task at a time (a subagent's is in that agent's
        // own transcript, not here). Its calls leave the transcript only
        // while the plan card shows the list, so the turns keep a record of
        // a plan put away. A call that failed or was refused changed
        // nothing, so it keeps its row to say so.
        self.plan_pinned
            && self.provider == Provider::Claude
            && matches!(
                &item.content,
                ItemContent::Tool { name, status, .. }
                    if matches!(name.as_str(), "TodoWrite" | "TaskCreate" | "TaskUpdate")
                        && !matches!(status, chat::ToolStatus::Failed | chat::ToolStatus::Denied)
            )
    }
    fn reported_by(&self, item: &chat::Item) -> Option<&'c str> {
        let ItemContent::Delivery {
            kind,
            from,
            sender,
            summary,
            ..
        } = &item.content
        else {
            return None;
        };
        // Claude Code: the agent's task reports, headed by the agent's name,
        // whether with what it found or only that it ended; or the agent
        // handed its report back itself, unheaded, under its task's ID.
        let notified = view::delivery_names_agent(from, sender, summary)
            && matches!(
                kind,
                chat::DeliveryKind::Report | chat::DeliveryKind::Notice
            );
        let handed_back =
            *kind == chat::DeliveryKind::Report && !sender.is_empty() && summary.is_empty();
        if notified || handed_back {
            let listed = self.listed(sender).unwrap_or(sender);
            return self
                .subagents
                .iter()
                .find(|agent| agent.id == listed)
                .map(|agent| agent.id.as_str());
        }
        // Codex: an agent's final answer, from the last part of the path its
        // task names it by, which is what its listing describes it as.
        if *kind != chat::DeliveryKind::Report || from.is_empty() || !sender.is_empty() {
            return None;
        }
        let task = chat::codex_agent_task(from)?;
        let mut named = self
            .subagents
            .iter()
            .filter(|agent| agent.description == task);
        match (named.next(), named.next()) {
            (Some(agent), None) => Some(agent.id.as_str()),
            _ => None,
        }
    }
}

/// Whether two listings of a conversation's subagents are alike in what
/// grouping reads of them: which agents there are, and what they are
/// described as, by which a report finds the launch it folds into.
fn same_agents(previous: &[chat::Subagent], next: &[chat::Subagent]) -> bool {
    previous.len() == next.len()
        && previous
            .iter()
            .zip(next)
            .all(|(old, new)| old.id == new.id && old.description == new.description)
}

/// The launches `turns` fold a report into, by their IDs, each with its
/// own index among `items` and its report's.
fn reports_by_launch(
    turns: &[turn::Turn],
    items: &[Arc<chat::Item>],
) -> HashMap<String, (usize, usize)> {
    turns
        .iter()
        .flat_map(|turn| &turn.reports)
        .filter_map(|&(launch, report)| Some((items.get(launch)?.id.clone(), (launch, report))))
        .collect()
}

/// Whether the agent is at work on the newest item `snapshot` holds, which a
/// window that ends before the conversation does is not.
fn working_on_newest(snapshot: &Snapshot) -> bool {
    snapshot.busy && !snapshot.has_later
}

/// A recorded message time as its footer reads it now, with the full time
/// for its tooltip, and when that reading next changes.
fn recorded_message_stamp(
    at: u64,
    calendar: &crate::ui_controls::Calendar,
) -> Option<((u64, String, String), Option<jiff::Timestamp>)> {
    let time = crate::ui_controls::timestamp_ms(at)?;
    let recent = calendar.recent(time);
    Some(((at, recent.text, calendar.full(time)), recent.changes))
}

/// How often shown relative times are checked, or redrawn, to read as time
/// has passed; a minute label lags by at most this.
const RELABEL_INTERVAL: Duration = Duration::from_secs(20);

/// How often the window checks whether a channel row's loop mark is due to
/// read differently, while one shows; the mark lags by at most this.
const SCHEDULE_CHECK_INTERVAL: Duration = Duration::from_secs(15);

/// The sooner of two times a label changes.
fn sooner(a: Option<jiff::Timestamp>, b: Option<jiff::Timestamp>) -> Option<jiff::Timestamp> {
    match (a, b) {
        (Some(a), Some(b)) => Some(a.min(b)),
        (a, b) => a.or(b),
    }
}

impl CachedItem {
    /// Whether this item's Markdown, or Markdown it carries, shows an image.
    fn shows_figures(&self) -> bool {
        !self.markdown.images().is_empty()
            || self.coordination.as_ref().is_some_and(|coordinated| {
                coordinated
                    .contents()
                    .any(|content| !content.images().is_empty())
            })
    }
    /// Marks this message to be prepared again with the current labels, and
    /// says whether its preparation can be restarted. What is shown stays
    /// until the worker returns the relabelled text.
    fn relabel(&mut self) -> bool {
        // A closed report and a diagnostic are not prepared until shown, and
        // then with the labels of the time.
        if self.diagnostic || self.report_expanded == Some(false) || self.item.is_none() {
            return false;
        }
        self.preparing = true;
        self.revision = Self::next_revision();
        true
    }
    /// What `item`'s row says it did, when this presentation was formed from
    /// that very call. A presentation of an earlier state of the call, or one
    /// still being prepared, has none to offer.
    fn title_of(&self, item: &chat::Item) -> Option<&tool_title::Title> {
        self.title.as_ref().filter(|_| {
            self.item
                .as_deref()
                .is_some_and(|formed| std::ptr::eq(formed, item) || formed.content == item.content)
        })
    }

    /// What `item`'s shell command did, when this presentation was formed
    /// from that very command.
    fn reading_of(&self, item: &chat::Item) -> Option<&chat::command_reading::Reading> {
        let ItemContent::Command { command, .. } = &item.content else {
            return None;
        };
        self.reading.as_deref().filter(|_| {
            self.item.as_deref().is_some_and(|formed| {
                std::ptr::eq(formed, item)
                    || matches!(&formed.content, ItemContent::Command { command: kept, .. } if kept == command)
            })
        })
    }

    fn preparing(item: &Arc<chat::Item>, theme: crate::settings::SyntaxTheme) -> Self {
        let empty = ItemContent::Text {
            text: String::new(),
            thinking: false,
            phase: chat::Phase::Final,
        };
        let mut cached = Self::updated(&empty, theme, None, false, false, None);
        cached.preparing = true;
        cached.placeholder = true;
        cached.token = ChangeToken::of(&item.content);
        cached.item = Some(item.clone());
        // Preview decoding has its own bounded worker/admission. Its immutable
        // source metadata must also exist while literal text is being prepared.
        if is_picture(&item.content) {
            cached.image_item = Some(item.clone());
            cached.image_source = Some(item.clone());
        }
        cached
    }

    fn preparing_replacement(
        item: &Arc<chat::Item>,
        theme: crate::settings::SyntaxTheme,
        previous: Option<&Self>,
    ) -> Self {
        let mut cached = Self::preparing(item, theme);
        if let Some(previous) = previous.filter(|previous| {
            is_picture(&item.content)
                && previous
                    .image_item
                    .as_ref()
                    .is_some_and(|old| old.content == item.content)
        }) {
            // An equal-content replacement needs its own exact literal source,
            // but does not invalidate an accepted/in-flight image decode.
            cached.image = previous.image.clone();
            cached.image_source = previous.image_source.clone();
            cached.image_unavailable = previous.image_unavailable;
            cached.image_unreadable = previous.image_unreadable;
            cached.image_error = previous.image_error.clone();
            cached.image_attempt = previous.image_attempt;
            cached.image_wait = previous.image_wait.clone();
            cached.image_evicted = previous.image_evicted;
            cached.image_fit = previous.image_fit;
            cached.image_whole = previous.image_whole;
            cached.image_size = previous.image_size;
        }
        cached
    }
    /// Approximate exposed presentation storage. Opaque Markdown/parser
    /// allocations and widget/shaping trees are intentionally not estimated.
    fn retained_bytes(&self) -> usize {
        self.literal
            .as_ref()
            .map_or(0, literal_content::Content::retained_bytes)
            + self
                .prompt
                .as_ref()
                .map_or(0, |prompt| prompt.retained_bytes())
            + self.flow_cache.retained_bytes()
            + self.source.retained_capacity()
            + self.fences.retained_bytes()
            + self
                .reasoning
                .as_ref()
                .map_or(0, reasoning::Preview::retained_bytes)
            + self.preview.retained_bytes()
            + self
                .tool_input
                .iter()
                .chain(self.tool_output.iter())
                .chain(self.patches.iter())
                .map(tool_text::ToolText::retained_bytes)
                .sum::<usize>()
            + self
                .edits
                .iter()
                .map(edit_card::Slot::retained_bytes)
                .sum::<usize>()
    }

    fn estimated_heap_bytes(&self) -> usize {
        let [text, nodes, _] = self
            .document
            .as_ref()
            .map_or([0; 3], prose_document::Document::census);
        self.retained_bytes() + text + nodes * warm::NODE_BYTES + warm::ITEM_BYTES
    }

    fn next_revision() -> u64 {
        static REVISION: AtomicU64 = AtomicU64::new(1);
        REVISION.fetch_add(1, Ordering::Relaxed)
    }

    #[cfg(test)]
    fn new(content: &ItemContent, theme: crate::settings::SyntaxTheme) -> Self {
        Self::updated(content, theme, None, false, false, None)
    }

    /// `growing` is whether the item's text may still be appended to, and
    /// `coordination` what the item did to work with other agents.
    fn updated(
        content: &ItemContent,
        theme: crate::settings::SyntaxTheme,
        mut previous: Option<Self>,
        expanded: bool,
        growing: bool,
        coordination: Option<coordination::Prepared>,
    ) -> Self {
        // Only the exact immutable item authorizes descriptor reuse. A tail
        // token cannot prove that a same-ID replacement has the same body.
        let prepared_tools = previous
            .as_ref()
            .filter(|cached| {
                CachedItem::prose(content).is_none()
                    && cached
                        .item
                        .as_ref()
                        .is_some_and(|item| std::ptr::eq(&item.content, content))
            })
            .map(|cached| {
                cached
                    .prepared_tools
                    .clone()
                    .unwrap_or_else(|| Arc::new(tool_text::PreparedSources::retained(cached)))
            });
        let literal = previous
            .as_mut()
            .filter(|cached| {
                cached
                    .item
                    .as_ref()
                    .is_some_and(|item| std::ptr::eq(&item.content, content))
            })
            .and_then(|cached| cached.literal.take());
        // A title is formed from the call's input, so the same call keeps
        // the one it has; a toggle or a retheme does not read it again.
        let title = match content {
            ItemContent::Tool {
                name,
                input,
                status,
                ..
            } => Some(
                previous
                    .as_mut()
                    .filter(|cached| {
                        cached
                            .item
                            .as_ref()
                            .is_some_and(|item| std::ptr::eq(&item.content, content))
                    })
                    .and_then(|cached| cached.title.take())
                    .unwrap_or_else(|| tool_title::Title::of(name, input, *status)),
            ),
            _ => None,
        };
        let reading = match content {
            ItemContent::Command {
                action: chat::CommandAction::Run,
                command,
                ..
            } => previous
                .as_mut()
                .filter(|cached| {
                    cached.item.as_ref().is_some_and(|item| {
                        matches!(&item.content, ItemContent::Command { command: kept, .. } if kept == command)
                    })
                })
                .and_then(|cached| cached.reading.take())
                .or_else(|| Some(Box::new(chat::command_reading::read(command)))),
            _ => None,
        };
        let fresh_coordination = coordination.is_some();
        let retained_coordination = previous
            .as_mut()
            .filter(|cached| {
                cached
                    .item
                    .as_ref()
                    .is_some_and(|item| std::ptr::eq(&item.content, content))
                    && cached.coordination.is_some()
            })
            .map(|cached| {
                cached.fences.settle();
                (
                    cached.coordination.take(),
                    std::mem::take(&mut cached.fences),
                    // The kept card still shows the labels of these links.
                    std::mem::take(&mut cached.pull_request_links),
                )
            });
        let (retained_coordination, retained_fences, retained_links) =
            retained_coordination.unwrap_or_default();
        let item = previous.as_ref().and_then(|cached| cached.item.clone());
        let stamp = previous.as_ref().and_then(|cached| cached.stamp.clone());
        // Weak descriptors survive append publication; only mounted row owners
        // retain glyphs. Each leaf independently proves styled-prefix lineage.
        let presentation = previous
            .as_ref()
            .map_or_else(Self::next_revision, |cached| cached.presentation);
        let flow_revision = previous.as_ref().map_or(0, |cached| cached.flow_revision);
        let flow_cache = previous
            .as_ref()
            .map(|cached| cached.flow_cache.clone())
            .unwrap_or_default();
        let reader_memory = previous
            .as_ref()
            .map(|cached| cached.reader_memory.clone())
            .unwrap_or_default();
        let reader_context = previous
            .as_ref()
            .and_then(|cached| cached.reader_context.clone());
        let figures = previous
            .as_ref()
            .map(|cached| cached.figures.clone())
            .unwrap_or_default();
        let (
            image,
            image_source,
            image_item,
            image_unavailable,
            image_unreadable,
            image_error,
            image_attempt,
            image_wait,
            image_evicted,
            image_fit,
            image_whole,
            image_size,
        ) = previous
            .as_ref()
            .filter(|cached| cached.token == ChangeToken::of(content))
            .map(|cached| {
                (
                    cached.image.clone(),
                    cached.image_source.clone(),
                    cached.image_item.clone(),
                    cached.image_unavailable,
                    cached.image_unreadable,
                    cached.image_error.clone(),
                    cached.image_attempt,
                    cached.image_wait.clone(),
                    cached.image_evicted,
                    cached.image_fit,
                    cached.image_whole,
                    cached.image_size,
                )
            })
            .unwrap_or_default();
        // An edit that only finished, or was drawn again, has the same
        // changes, whose previews need not be read again.
        let edits = match content {
            ItemContent::Changes { changes, .. } => previous
                .as_mut()
                .filter(|cached| {
                    cached.item.as_ref().is_some_and(|item| {
                        std::ptr::eq(&item.content, content)
                            || matches!(&item.content, ItemContent::Changes { changes: kept, .. } if kept == changes)
                    })
                })
                .map(|cached| std::mem::take(&mut cached.edits))
                .filter(|edits| edits.len() == changes.len())
                .unwrap_or_else(|| edit_card::Slot::for_changes(changes.len())),
            _ => Arc::default(),
        };
        let (input, output, preview, patches) = previous
            .map(|mut cached| {
                (
                    cached.tool_input.take(),
                    cached.tool_output.take(),
                    Some(std::mem::replace(
                        &mut cached.preview,
                        tool_text::Preview::empty(theme),
                    )),
                    std::mem::take(&mut cached.patches),
                )
            })
            .unwrap_or_default();
        use tool_text::{Language, ToolText};
        let patches = match content {
            ItemContent::Changes { changes, .. } if expanded => {
                let mut previous = patches.into_iter();
                changes
                    .iter()
                    .enumerate()
                    .map(|(index, change)| {
                        let old = previous.next();
                        if let Some(prepared) = prepared_tools
                            .as_ref()
                            .and_then(|sources| sources.patches.get(index))
                        {
                            ToolText::from_prepared(old, prepared)
                        } else {
                            ToolText::update(old, &change.diff, Language::Diff)
                        }
                    })
                    .collect()
            }
            _ => Vec::new(),
        };
        let prepare_text =
            |previous, text: &str, language, prepared: Option<&tool_text::PreparedText>| {
                if let Some(prepared) = prepared {
                    ToolText::from_prepared(previous, prepared)
                } else {
                    ToolText::update(previous, text, language)
                }
            };
        let prepared_input = prepared_tools
            .as_ref()
            .and_then(|sources| sources.input.as_ref());
        let prepared_output = prepared_tools
            .as_ref()
            .and_then(|sources| sources.output.as_ref());
        let (tool_input, tool_output) = match content {
            _ if !expanded => (None, None),
            ItemContent::Command {
                command,
                output: text,
                ..
            } => (
                Some(prepare_text(
                    input,
                    command,
                    Language::Shell,
                    prepared_input,
                )),
                Some(prepare_text(
                    output,
                    text,
                    if prepared_output.is_some() {
                        Language::Plain
                    } else {
                        Language::structured(text)
                    },
                    prepared_output,
                )),
            ),
            ItemContent::Tool {
                input: text,
                output: result,
                ..
            } => (
                Some(match prepared_input {
                    Some(prepared) => ToolText::from_prepared(input, prepared),
                    None => {
                        let (text, language) = tool_text::tool_input(text);
                        ToolText::update(input, &text, language)
                    }
                }),
                Some(match prepared_output {
                    Some(prepared) => ToolText::from_prepared(output, prepared),
                    None => {
                        let (text, language) = tool_text::tool_output(result);
                        ToolText::update(output, &text, language)
                    }
                }),
            ),
            _ => (None, None),
        };
        let mut cached = Self {
            preparing: false,
            prepared_while_growing: false,
            placeholder: false,
            diagnostic: false,
            report_expanded: matches!(
                content,
                ItemContent::Delivery {
                    kind: chat::DeliveryKind::Report,
                    ..
                }
            )
            .then_some(expanded),
            preview: tool_text::Preview::update(preview, content, title.as_ref(), theme),
            tool_input,
            prepared_tools,
            tool_output,
            patches,
            edits,
            token: ChangeToken::of(content),
            item,
            revision: Self::next_revision(),
            presentation,
            flow_revision,
            source: markdown_source::Source::default(),
            prose_start: logical_prose::ProseStart::Markdown,
            reference_rows: None,
            markdown: markdown::Content::new(),
            reasoning: reasoning::Preview::of(content),
            message_preview: coordination::delivery_preview(content),
            document: None,
            prompt: None,
            literal,
            flow_cache,
            reader_memory,
            reader_context,
            figures,
            fences: retained_fences,
            detail: None,
            stamp,
            image,
            image_source,
            image_item,
            image_unavailable,
            image_unreadable,
            image_error,
            image_attempt,
            image_wait,
            image_evicted,
            image_fit,
            image_whole,
            image_size,
            coordination: coordination
                .map(|prepared| Box::new(coordination::Coordinated::from_prepared(prepared)))
                .or(retained_coordination),
            title,
            reading,
            pull_request_links: retained_links,
        };
        if expanded
            && matches!(
                content,
                ItemContent::Command { .. }
                    | ItemContent::Tool { .. }
                    | ItemContent::Changes { .. }
            )
        {
            cached.prepared_tools = Some(Arc::new(tool_text::PreparedSources::retained(&cached)));
        }
        if fresh_coordination {
            cached.highlight_fences(theme, syntax_fences::InlineEdit::Update);
            cached.fences.settle();
        }
        match content {
            ItemContent::Text { .. } | ItemContent::Delivery { .. } => {
                // Reports stay wholly behind their disclosure, including a
                // one-line API diagnostic. Keep large hidden reports out of
                // Markdown preparation; Toggle and Find prepare the original
                // body when they explicitly open it.
                let hidden_report = !expanded
                    && matches!(
                        content,
                        ItemContent::Delivery {
                            kind: chat::DeliveryKind::Report,
                            ..
                        }
                    );
                if !hidden_report && let Some(body) = Self::prose(content) {
                    cached.extend(body, growing, theme);
                }
            }
            ItemContent::Command {
                status,
                exit_code,
                duration_ms,
                ..
            } => {
                // The label already says what ran, so this line carries only
                // what the label cannot: whether it worked and how long it
                // took. A zero exit code is the uninteresting case and is left
                // out so a failure stands out.
                let mut detail = String::new();
                match exit_code {
                    Some(0) | None => {}
                    Some(code) => detail.push_str(&format!("exit {code}")),
                }
                if let Some(elapsed) = duration_ms {
                    if !detail.is_empty() {
                        detail.push_str(" · ");
                    }
                    detail.push_str(&format_duration(*elapsed));
                }
                // A command that ended without an exit code to say so says
                // how it ended; one that worked needs no word for it.
                if !matches!(exit_code, Some(code) if *code != 0)
                    && let Some(word) = unsettled_word(*status)
                {
                    detail = if detail.is_empty() {
                        word.to_owned()
                    } else {
                        format!("{word} · {detail}")
                    };
                }
                cached.detail = (!detail.is_empty()).then_some(detail);
            }
            ItemContent::Changes { status, .. } => {
                // The row counts the files; this says only how the edit went.
                cached.detail = unsettled_word(*status).map(str::to_owned);
            }
            ItemContent::WebSearch { results, .. } => {
                // A search reported without its results, as Codex reports
                // one, found nothing a reader could count.
                cached.detail = match results.len() {
                    0 => None,
                    1 => Some("1 result".to_owned()),
                    count => Some(format!("{count} results")),
                };
            }
            ItemContent::Tool { status, .. } => {
                cached.detail = unsettled_word(*status).map(str::to_owned);
            }
            ItemContent::Image { .. } => {}
        }
        cached
    }
    /// The text of `content` that is drawn as Markdown.
    fn prose(content: &ItemContent) -> Option<&str> {
        match content {
            ItemContent::Text { text, .. } => Some(text),
            // A notice's body is a log line or a raw result, drawn verbatim.
            ItemContent::Delivery { kind, body, .. } if *kind != chat::DeliveryKind::Notice => {
                Some(body)
            }
            _ => None,
        }
    }

    /// Parses the part of `body` not yet seen, `body` being what was parsed
    /// before with more appended, and `growing` whether more may follow.
    ///
    /// The normalizer and parser preserve their trailing state. Plain tails
    /// and open fences have incremental paths; unfinished rich paragraphs
    /// can still require full trailing-block reparsing. Large changed prose
    /// uses the background preparation engine rather than this UI helper.
    fn extend(&mut self, body: &str, growing: bool, theme: crate::settings::SyntaxTheme) {
        if self.reasoning.is_some() {
            self.reasoning = Some(reasoning::Preview::new(body));
        }
        {
            let _stage = chat_stage::scope(Stage::Parse);
            // A message that goes on to name another repository can change
            // what an earlier `#N` in it means.
            if self.markdown.rescope(body, growing) {
                let mut restarted = markdown::Content::new();
                restarted.set_labels(self.markdown.labels().clone());
                restarted.set_scope(self.markdown.scope().clone());
                self.markdown = restarted;
                self.source = markdown_source::Source::default();
            }
            if let Some(text) = self.source.advance_into(body, growing, &mut self.markdown) {
                self.markdown = markdown::Content::parse_scoped(
                    &text,
                    self.markdown.labels().clone(),
                    self.markdown.scope().clone(),
                );
            }
        }
        // Snapshot the inline cache input once per cache change, including
        // empty loading placeholders. Runtime routes full changed prose
        // through admission instead, and disclosure and row factories reuse
        // prepared roots.
        self.document = Some(prose_document::Document::snapshot(
            &self.markdown,
            preparation::retire_document,
        ));
        self.highlight_fences(theme, syntax_fences::InlineEdit::Update);
        if !growing {
            self.suspend_continuations();
        }
        self.revision = Self::next_revision();
    }

    /// Hands the parser what was kept back from it while `content`, which is
    /// what this was last parsed from, could still grow. A transcript never
    /// does this on the UI thread: a presentation of a growing answer keeps
    /// no unfinished lines, so `refresh` has the worker finish it instead.
    #[cfg(test)]
    fn settle(&mut self, content: &ItemContent, theme: crate::settings::SyntaxTheme) {
        if self.source.provisional()
            && let Some(body) = Self::prose(content)
        {
            self.extend(body, false, theme);
        }
        self.suspend_continuations();
    }

    /// The displayed Markdown/spans and their widget identities remain valid.
    /// Only continuation scratch is shed; a later append reparses its actual
    /// whole body after the rewriter reports Restart.
    fn suspend_continuations(&mut self) {
        self.source.suspend();
        self.markdown.discard_continuation();
        self.fences.settle();
    }

    const HIGHLIGHT_LIMIT: usize = syntax_fences::MAX_BYTES;

    fn highlight_fences(
        &mut self,
        theme: crate::settings::SyntaxTheme,
        edit: syntax_fences::InlineEdit,
    ) {
        let _stage = chat_stage::scope(Stage::Highlight);
        let coordinated = self
            .coordination
            .iter()
            .flat_map(|coordinated| coordinated.contents())
            .flat_map(markdown::Content::iter);
        self.fences
            .inline(self.markdown.iter().chain(coordinated), theme, edit);
    }

    /// Discards the highlighting and does it again in `theme`.
    fn rehighlight(&mut self, theme: crate::settings::SyntaxTheme) {
        self.preview.rehighlight(theme);
        self.highlight_fences(theme, syntax_fences::InlineEdit::Recolour);
    }

    #[cfg(test)]
    fn block(&self, language: Option<&str>, code: &str) -> Option<&prose::CodeBlock> {
        self.fences.block(language, code)
    }
}

/// Provider snapshots also cover restored chats and prompts sent through the
/// paired CLI. Never infer a conversation from another process in the same cwd.
fn snapshot_channel_name(
    snapshot: &Snapshot,
) -> Option<(String, crate::model::ChannelTitleSource)> {
    snapshot
        .title
        .as_deref()
        .and_then(crate::workspace_model::channel_title)
        .map(|title| (title, crate::model::ChannelTitleSource::Provider))
        .or_else(|| {
            // A bounded recent window cannot establish the conversation's
            // first task. Keep its saved name until the actual head or a
            // supported provider title is available; never page just to name.
            if snapshot.has_earlier {
                return None;
            }
            snapshot
                .items
                .iter()
                .take(128)
                .find_map(|item| match (&item.role, &item.content) {
                    (chat::Role::User, ItemContent::Text { text, .. }) => {
                        crate::workspace_model::channel_title_from_prompt(text)
                            .map(|title| (title, crate::model::ChannelTitleSource::Prompt))
                    }
                    _ => None,
                })
        })
}

/// Prompt discovery is bounded and runs once per turn/history edge, rather
/// than scanning retained history for every streamed token. Provider names
/// remain cheap to observe and may improve throughout the same session.
#[derive(Default)]
struct ChannelNameObservation {
    session: Option<String>,
    scanned: Option<(u64, usize, Option<String>, bool)>,
    title: Option<(String, crate::model::ChannelTitleSource)>,
    pending: bool,
    last_view: Option<(crate::model::ChannelId, u64)>,
}
impl ChannelNameObservation {
    fn observe(
        &mut self,
        snapshot: &Snapshot,
    ) -> Option<(String, crate::model::ChannelTitleSource)> {
        if self.session != snapshot.session_id {
            *self = Self {
                session: snapshot.session_id.clone(),
                ..Self::default()
            };
        }
        let previous = self.title.clone();
        if let Some(title) = snapshot
            .title
            .as_deref()
            .and_then(crate::workspace_model::channel_title)
        {
            self.title = Some((title, crate::model::ChannelTitleSource::Provider));
        } else if self.title.is_none() {
            let stamp = (
                snapshot.turn_generation,
                snapshot.items.len(),
                snapshot.items.first().map(|item| item.id.clone()),
                snapshot.has_earlier,
            );
            if self.scanned.as_ref() != Some(&stamp) {
                self.scanned = Some(stamp);
                self.title = snapshot_channel_name(snapshot);
            }
        }
        self.pending |= self.title != previous;
        self.pending.then(|| self.title.clone()).flatten()
    }
}

/// A row of the composer's `+` menu.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum ComposerRow {
    Attach,
    Plan,
    Steering,
    Fork,
    Compact,
}

impl ComposerRow {
    /// The row's control id within its card.
    pub(super) fn id(self) -> &'static str {
        match self {
            Self::Attach => "chat-attach",
            Self::Plan => "chat-actions-plan",
            Self::Steering => "chat-actions-steering",
            Self::Fork => "chat-actions-fork",
            Self::Compact => "chat-actions-compact",
        }
    }

    /// The words the menu's search finds the row by, which include its
    /// label in each state it can show.
    fn keywords(self) -> &'static str {
        match self {
            Self::Attach => "attach files images add upload attachment",
            Self::Plan => "plan mode leave permissions explore",
            Self::Steering => "steering steer after turn tools interrupt",
            Self::Fork => "fork conversation branch",
            Self::Compact => "compact conversation summarize context",
        }
    }
}

/// One entry of the `+` menu: an action of the composer's own, or a command
/// or skill it names into the draft exactly as slash completion would.
enum MenuEntry<'a> {
    Row(ComposerRow),
    Named(completion::Candidate<'a>),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum HistoryNavigation {
    EarlierEdge,
    EarlierExplicit,
    NewerEdge,
    Latest,
    /// The reader moved into history outside the loaded window.
    Seek,
    /// The current request must finish before its next provider page.
    ContinueSeek,
}

impl HistoryNavigation {
    fn needs_viewport(self, edge: Option<scroll::Edge>) -> bool {
        matches!(self, Self::EarlierEdge | Self::NewerEdge)
            || (matches!(self, Self::Seek | Self::ContinueSeek)
                && edge != Some(scroll::Edge::Start))
    }
}

#[derive(Clone, Copy)]
// Deferring the history fetch must not resurrect a superseded reader snap.
enum LatestReader {
    Follow,
    Preserve,
}

/// The reader's message a command carries, if any.
enum Carrying {
    Nothing,
    /// What the composer holds, which leaves it now.
    Draft,
    /// The held follow-ups, by ID, as the one message they make.
    Followups(Vec<u64>, commands::Outgoing),
    /// A message whose outcome was never confirmed, sent again under its
    /// own key.
    Again(commands::Outgoing),
}

/// When and how the last turn ended, as the transcript's closing stamp says.
struct FinishedStamp {
    at: u64,
    /// When the turn finished, as it reads inside "Finished 5 min ago".
    when: String,
    full: String,
    /// Settled when the turn finishes, so a later notice or an unrelated
    /// local error does not rewrite how it ended.
    outcome: view::TurnOutcome,
}

impl FinishedStamp {
    /// How a turn that finished at `at` (Unix milliseconds) reads now: the
    /// phrase after "Finished", the full time, and when the phrase changes.
    fn read(
        at: u64,
        calendar: &crate::ui_controls::Calendar,
    ) -> Option<(String, String, Option<jiff::Timestamp>)> {
        let time = crate::ui_controls::timestamp_ms(at)?;
        let recent = calendar.recent(time);
        Some((recent.in_sentence(), calendar.full(time), recent.changes))
    }
}

/// [`Action::CommandsDue`] for `target`, once a turn has had time to begin.
fn is_stale_pagination_edge_error(page: Option<view::Page>, error: &str) -> bool {
    let trimmed = error.trim();
    match page {
        Some(view::Page::Newer) => trimmed == "No newer cached transcript is available",
        Some(view::Page::Earlier) => trimmed == "No earlier transcript is available",
        _ => false,
    }
}

fn commands_due(target: Target) -> Task<Message> {
    cosmic::task::future(async move {
        tokio::time::sleep(commands::TURN_PATIENCE).await;
        Message::ChatUi(Action::CommandsDue(target))
    })
}

/// Sends `dispatch` to the conversation `handle` reaches, off the UI
/// thread, and answers with its outcome. Without one, it is answered as not
/// sent. A message goes under its key, so that sending it again delivers it
/// at most once.
fn run_chat_command(
    target: Target,
    dispatch: commands::Dispatch,
    handle: Option<Arc<ClientHandle>>,
) -> Task<Message> {
    let commands::Dispatch {
        id,
        command,
        delivery,
    } = dispatch;
    cosmic::task::future(async move {
        let prompt = matches!(
            &command,
            Command::Prompt {
                mode: PromptMode::Send,
                ..
            }
        );
        let result = match handle {
            Some(handle) => tokio::task::spawn_blocking(move || match delivery {
                Some(key) => handle.send_once_with_receipt(command, key),
                None => handle.send(command).map_err(chat::StartFailure::from),
            })
            .await
            .map_err(|error| chat::StartFailure::from(error.to_string()))
            .and_then(|result| result),
            None => Err("The conversation disconnected before this was sent.".into()),
        };
        let action = if prompt
            && result.as_ref().err().is_some_and(|failure| {
                failure.recovery == chat::Recovery::NotAdmitted
                    && failure.message == chat::failure::PARKED_BEFORE_INPUT
            }) {
            Action::ProviderParkedBeforeSend(target, id)
        } else {
            Action::CommandFinished(target, id, result.map_err(|failure| failure.message))
        };
        Message::ChatUi(action)
    })
}

/// What a chat card's conversation runs through.
enum Connection {
    /// Nothing runs yet. A new conversation starts its CLI when its first
    /// message is sent, so until then the provider, model and account are
    /// choices that cost nothing to change, and an unused card leaves no
    /// process behind.
    Draft,
    /// A cached shared descriptor has not been admitted by the current view.
    AwaitingAdmission,
    /// Canonical admission has started an attachment, with no handle yet.
    Connecting,
    Live(Arc<ClientHandle>),
}

#[derive(Clone)]
pub enum QueueCopy {
    Initial(std::sync::Weak<prompt::LocalSource>),
    Provider(std::sync::Weak<prompt::QueuePreview>, String),
    Local(u64),
}

/// A draft's first message, held while its conversation starts.
///
/// A provider does not take commands the moment its connection opens:
/// Claude lists its models on initializing, Codex once its thread is attached
/// and OMP once its history has loaded. The message waits here until the
/// conversation takes it, and returns to the composer if it never does.
struct Queued {
    /// A Cancel from the automatic routing status may arrive as the first
    /// message moves from the saved composer to this queue.
    automatic_account: bool,
    /// Immutable local input; never a fabricated provider-history Item.
    prompt: prompt::LocalPrompt,
    /// Resolve draft skill choices before the provider replaces the draft
    /// catalog; two provider skills may share a name after startup.
    resolved_text: String,
    /// The model the draft chose, to be selected before the message is sent.
    /// `None` once it has been, or when the provider's default was chosen.
    model: Option<(String, Option<String>)>,
    expected_permission: Option<String>,
    device_draft_recipe: Option<LaunchRecipe>,
    /// The draft as its start was asked for, which the card goes back to if
    /// the conversation never takes the message.
    draft: chat::Session,
    /// The pane the host has yet to replace with the reserved allocation.
    shared_source: Option<CardKind>,
    /// The model and effort that draft showed, which it shows again then,
    /// rather than whatever another draft of its provider has chosen since.
    chosen: (Option<String>, Option<String>),
    /// When the provider was first seen ready, from which the wait for it to
    /// list the chosen model is bounded.
    since: Option<Instant>,
    /// Whether a look back once a wait is over is already scheduled.
    rechecking: bool,
    /// The start a first message waits to make until its channel or project
    /// has loaded into the shared workspace (see [`held_first_send`]).
    admission: Option<held_first_send::Hold>,
}

/// The restored composer waits to publish its draft until this start's
/// actor has been proved stopped.
struct FirstSendRollback {
    target: Target,
    composer: Target,
    draft: chat::Session,
    started: chat::Session,
    shared_source: CardKind,
}

#[derive(Clone)]
pub enum FirstSendWorkspace {
    View(uuid::Uuid, crate::workspace_model::delta::ViewChanges),
    Snapshot(Box<crate::workspace_model::WorkspaceModel>),
}

impl FirstSendWorkspace {
    fn read(
        card: CardId,
        scope: Option<crate::workspace_model::views::Scope>,
    ) -> Result<Self, String> {
        let mut client =
            super::workspace_model_sync::connect_observer(crate::device::registry().primary())
                .map_err(|error| error.to_string())?;
        if let Some(scope) = scope {
            let identity = client
                .workspace_registry_identity()
                .map_err(|error| error.to_string())?;
            let (view, sequence) = client
                .read_workspace_view(scope.clone())
                .map_err(|error| error.to_string())?;
            if view
                .as_ref()
                .is_some_and(|view| view.panes.iter().any(|pane| pane.id == card))
            {
                let changes = crate::workspace_model::delta::Mirror::default()
                    .install_at(scope, view, sequence);
                return Ok(Self::View(identity, changes));
            }
        }
        // The pane can move or close while its actor is being retired.
        client
            .read_workspace_model()
            .map(|model| Self::Snapshot(Box::new(model)))
            .map_err(|error| error.to_string())
    }

    fn registry(&self) -> uuid::Uuid {
        match self {
            Self::View(identity, _) => *identity,
            Self::Snapshot(model) => model.identity,
        }
    }
}

impl FirstSendRollback {
    fn owns(&self, session: &chat::Session) -> bool {
        if self.draft == *session || self.started == *session {
            return true;
        }
        if session.is_unstarted() && session.id == self.draft.id {
            // The host reserves the exact candidate before the restored
            // composer puts its model choice back on that draft.
            let mut reserved = self.draft.clone();
            reserved.launch.draft_model = None;
            return reserved == *session;
        }
        chat::is_confirmed_identity_update(&self.started, session)
    }
}

impl Queued {
    fn submission_text<'a>(&'a self, snapshot: &Snapshot) -> &'a str {
        // A provider command learned during startup takes precedence over a
        // draft skill with the same slash name.
        if slash_invocation(self.prompt.text(), snapshot).is_some() {
            self.prompt.text()
        } else {
            &self.resolved_text
        }
    }

    /// Brings the queue back to [`Cagents::dispatch_queued`] after `wait`,
    /// unless a look back is already scheduled.
    fn look_again(&mut self, target: Target, wait: Duration) -> Task<Message> {
        if std::mem::replace(&mut self.rechecking, true) {
            return Task::none();
        }
        cosmic::task::future(async move {
            tokio::time::sleep(wait).await;
            Message::ChatUi(Action::DispatchQueued(target))
        })
    }
}

/// A message held for the turn after the running one, by a chat whose
/// provider keeps no queue of its own.
///
/// Each stays its own entry so one can be revised or dropped without the
/// others; they are sent together, as one prompt, when the turn ends.
struct Followup {
    id: u64,
    text: String,
    preview: String,
    attachments: Vec<Attachment>,
    /// Where the conversation stood when it was written, or, for one an
    /// earlier window saved, where it stood when that window held it.
    anchor: Option<crate::model::HeldPromptAnchor>,
    /// For a prompt an earlier window saved for an update, whether this
    /// window has looked for it in the conversation.
    restored: Option<update_held::Restored>,
    /// Whether this is an update's message to resume the work it stopped.
    resumes_work: bool,
}

impl Followup {
    fn new(
        id: u64,
        text: String,
        attachments: Vec<Attachment>,
        anchor: Option<crate::model::HeldPromptAnchor>,
    ) -> Self {
        Self {
            id,
            preview: prompt::queue_preview(&text),
            text,
            attachments,
            anchor,
            restored: None,
            resumes_work: false,
        }
    }
}

/// Held follow-ups as the one prompt they are sent as: their text in order,
/// and each file once.
fn combine_followups<'a>(
    followups: impl Iterator<Item = &'a Followup>,
) -> (String, Vec<Attachment>) {
    let mut text = String::new();
    let mut attachments: Vec<Attachment> = Vec::new();
    for followup in followups {
        if !followup.text.trim().is_empty() {
            if !text.is_empty() {
                text.push('\n');
            }
            text.push_str(followup.text.trim_end());
        }
        for attachment in &followup.attachments {
            if !attachments
                .iter()
                .any(|old| match (&old.reference, &attachment.reference) {
                    (Some(a), Some(b)) => a.id == b.id && a.device == b.device,
                    (None, None) => old.path == attachment.path,
                    _ => false,
                })
            {
                attachments.push(attachment.clone());
            }
        }
    }
    (text, attachments)
}

struct HeldUpdateResume {
    text: String,
    point: Option<ResumePoint>,
}

struct ResumeGuard {
    id: u64,
    point: ResumePoint,
    /// The connection and turn that asked, and whether its read has returned.
    checked: Option<(Target, u64, bool)>,
}

/// A provider's queued message on its way back to the composer, or out of
/// the queue.
///
/// Removing a message races the agent starting on it, and the provider alone
/// knows which happened, so the text returns only on its answer.
struct Recall {
    message: chat::QueuedMessage,
    /// The answers about this message the provider had already given.
    answered: usize,
    /// Whether the text comes back to the composer, rather than only
    /// leaving the queue.
    returns: bool,
    /// The take-back of every waiting message it was asked back with, and
    /// its place among them, where it was.
    batch: Option<BatchMember>,
}

/// One message of a [`RecallBatch`]: the batch, and where it waited among
/// the messages the batch takes back.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct BatchMember {
    batch: u64,
    place: usize,
}

/// Every waiting message taken back at once, which go ahead of the draft in
/// the order they waited. Held follow-ups come back at once, but each of
/// the provider's comes back only once the provider lets go of it, and
/// those answers can come in any order, so each is placed after those of
/// the batch that waited ahead of it and are already back.
#[derive(Debug)]
struct RecallBatch {
    id: u64,
    /// The draft up to the end of the last of them back, and the files up
    /// to its last: while the draft still starts with these, an edit since
    /// (typing on after them, say) has not moved what `placed` points into.
    prefix: String,
    prefix_files: Vec<Attachment>,
    /// Each one back so far: its place in the queue, and where its text and
    /// files end in the draft.
    placed: Vec<Placed>,
    /// How the first of them back waited, which is how sending the draft
    /// again queues it.
    resend: Option<(usize, PromptMode)>,
}

#[derive(Debug, Clone, Copy)]
struct Placed {
    place: usize,
    bytes: usize,
    files: usize,
}

impl RecallBatch {
    fn new(id: u64) -> Self {
        Self {
            id,
            prefix: String::new(),
            prefix_files: Vec::new(),
            placed: Vec::new(),
            resend: None,
        }
    }
}

/// What separates messages taken back together from each other and from
/// the draft they go ahead of: a blank line, so each reads as its own.
const TAKEN_BACK_SEPARATOR: &str = "\n\n";

impl Recall {
    /// What the composer says when the provider didn't let go of this
    /// message: in its own words when it gave a reason (`detail`), and
    /// otherwise by whether it still lists the message (`listed`).
    fn refused(&self, label: &str, listed: bool, detail: Option<&str>) -> String {
        let asked = if self.returns {
            "take that message back"
        } else {
            "remove that message"
        };
        match detail {
            _ if !listed => format!(
                "{label} had already started on that message, so it couldn't be {}.",
                if self.returns {
                    "taken back"
                } else {
                    "removed"
                }
            ),
            Some(detail) => {
                let detail = detail.trim_end();
                let stop = if detail.ends_with(['.', '!', '?']) {
                    ""
                } else {
                    "."
                };
                format!("Couldn't {asked}: {detail}{stop}")
            }
            None => format!("{label} couldn't {asked}, so it will still be sent."),
        }
    }
}

/// Which step of sending a queued first message a command is.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum QueuedStep {
    Model,
    Prompt,
}

/// The messages a conversation's last provider was holding that the provider
/// it reconnected to does not account for, in their order.
///
/// Each message the provider lists accounts for one saved message: first one
/// with its id and words, then one with its words (some providers' ids only
/// name a place in the queue, so the same id may now hold another message),
/// then one with its id alone (a listing may carry only a preview). A saved
/// message is also accounted for when the provider's history shows a user
/// message delivered under its id.
fn unaccounted(
    snapshot: &chat::Snapshot,
    saved: Vec<chat::QueuedMessage>,
) -> Vec<chat::QueuedMessage> {
    fn same_words(a: &chat::QueuedMessage, b: &chat::QueuedMessage) -> bool {
        a.text == b.text && a.attachments == b.attachments
    }
    type Claim = fn(&chat::QueuedMessage, &chat::QueuedMessage) -> bool;
    let claims: [Claim; 3] = [
        |listed, saved| listed.id == saved.id && same_words(listed, saved),
        // A preview may contain only a caption. It cannot prove that an
        // independently identified, restorable message is still queued.
        |listed, saved| (!saved.editable || listed.editable) && same_words(listed, saved),
        |listed, saved| listed.id == saved.id,
    ];
    let mut listed: Vec<&chat::QueuedMessage> = snapshot.queued_messages.iter().collect();
    let mut remaining = saved;
    for claim in claims {
        remaining.retain(|message| {
            let Some(index) = listed.iter().position(|queued| claim(queued, message)) else {
                return true;
            };
            listed.swap_remove(index);
            false
        });
    }
    remaining.retain(|message| !queue_message_in_history(snapshot, message));
    remaining
}

fn queue_message_in_history(snapshot: &Snapshot, message: &chat::QueuedMessage) -> bool {
    snapshot.items.iter().any(|item| {
        item.role == chat::Role::User
            && item
                .id
                .strip_prefix(message.id.as_str())
                .is_some_and(|rest| rest.is_empty() || rest.starts_with(':'))
    })
}

/// The reader's messages `snapshot` shows, oldest first, with their item ids.
fn user_messages(snapshot: &Snapshot) -> impl DoubleEndedIterator<Item = (&str, &str)> {
    snapshot.items.iter().filter_map(|item| user_message(item))
}

fn user_message(item: &chat::Item) -> Option<(&str, &str)> {
    match &item.content {
        ItemContent::Text { text, .. } if item.role == chat::Role::User => Some((&item.id, text)),
        _ => None,
    }
}

fn complete_user_block(snapshot: &Snapshot, index: usize, text: &str) -> bool {
    snapshot
        .text_copy_sources
        .conversation
        .get(index)
        .and_then(Option::as_ref)
        .is_none_or(|source| source.bytes <= text.len() as u64)
}

/// The provider may split a user prompt into consecutive text and image
/// blocks. A matching block of a larger prompt is not an echo of this text.
fn standalone_user_block(provider: Provider, items: &[Arc<chat::Item>], index: usize) -> bool {
    let Some(key) = message_key(provider, &items[index].id) else {
        return true;
    };
    let previous = index.checked_sub(1).and_then(|index| items.get(index));
    [previous, items.get(index + 1)]
        .into_iter()
        .flatten()
        .all(|item| item.role != chat::Role::User || message_key(provider, &item.id) != Some(key))
}

/// What follows `message` in `text`, where `text` begins with it as a
/// message of its own: all of it, or its first lines.
fn leading<'a>(text: &'a str, message: &str) -> Option<&'a str> {
    let message = message.trim();
    if message.is_empty() {
        return None;
    }
    let rest = text.trim_start().strip_prefix(message)?;
    if rest.trim().is_empty() {
        return Some("");
    }
    rest.strip_prefix('\n')
}

/// What the reader had said last in `snapshot`'s conversation, as `sent`
/// goes to it.
fn sent_after(snapshot: &Snapshot, sent: &str) -> SentAfter {
    if snapshot.has_later {
        // The conversation's latest messages are not in view.
        return SentAfter::Unseen;
    }
    if snapshot
        .queued_messages
        .iter()
        .any(|queued| !queued.editable || queued.text.trim() == sent.trim())
    {
        // A message the provider still holds may arrive before this one,
        // and nothing shows where it will: one reading the same would pass
        // for this one. A preview may not be the whole message, so it may
        // read the same too.
        return SentAfter::Unseen;
    }
    match user_messages(snapshot).next_back() {
        Some((id, text)) if text.trim() == sent.trim() => SentAfter::Same(id.to_owned()),
        Some(_) => SentAfter::Different,
        None if snapshot.has_earlier => SentAfter::Unseen,
        None => SentAfter::Different,
    }
}

/// Which message of the conversation carried-over unsent text may repeat.
#[derive(Clone, Debug, PartialEq, Eq)]
enum DraftEcho {
    /// The first, which another window started the conversation with.
    First,
    /// A different prompt the previous runtime was still sending.
    Latest,
    /// A prompt that can only be identified by its position after an earlier copy.
    Repeat(ChatDraftDelivery),
}

/// Where the next confirmed receipt belongs in this unsent draft.
#[derive(Clone, Copy, Default)]
enum QueueDraftPosition {
    #[default]
    Beginning,
    AfterRecovered {
        revision: u64,
        bytes: usize,
        files: usize,
    },
    /// A restored draft keeps its contents but has no saved insertion point.
    End,
}

/// What came back to the composer from a provider queue that did not survive.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum RecoveredDelivery {
    Uncertain,
    Undelivered,
}

impl RecoveredDelivery {
    fn for_provider_exit(provider: Provider) -> Self {
        // ACP holds the input locally until the complete prompt frame is
        // written. Its exact exit receipt contains only unsent input.
        if provider.speaks_acp() {
            Self::Undelivered
        } else {
            Self::Uncertain
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct RestoredWaiting {
    count: usize,
    /// Whether every message came back whole; a provider lists only a
    /// preview of a long message or of input the composer cannot hold, and
    /// may list an attachment without a file it can name.
    whole: bool,
    delivery: RecoveredDelivery,
}

impl RestoredWaiting {
    fn collect<'a>(
        messages: impl IntoIterator<Item = &'a chat::QueuedMessage>,
        delivery: RecoveredDelivery,
    ) -> Option<(String, Vec<Attachment>, Self)> {
        let mut text = String::new();
        let mut attachments = Vec::new();
        let mut notice = Self {
            count: 0,
            whole: true,
            delivery,
        };
        for message in messages {
            notice.count += 1;
            notice.whole &= message.editable;
            if !message.editable {
                continue;
            }
            let body = message.text.trim_end();
            if !body.is_empty() {
                if !text.is_empty() {
                    text.push('\n');
                }
                text.push_str(body);
            }
            // A path the provider could not vouch for names no file here.
            for attachment in &message.attachments {
                if attachment.reference.is_none() && attachment.path.as_os_str().is_empty() {
                    notice.whole = false;
                } else if !attachments.contains(attachment) {
                    attachments.push(attachment.clone());
                }
            }
        }
        (notice.count != 0).then_some((text, attachments, notice))
    }

    fn including(self, previous: Option<Self>) -> Self {
        Self {
            count: self.count + previous.map_or(0, |notice| notice.count),
            whole: self.whole && previous.is_none_or(|notice| notice.whole),
            delivery: if previous
                .is_some_and(|notice| notice.delivery == RecoveredDelivery::Uncertain)
            {
                RecoveredDelivery::Uncertain
            } else {
                self.delivery
            },
        }
    }

    fn caption(self) -> String {
        let mut text = match (self.delivery, self.count) {
            (RecoveredDelivery::Undelivered, 1) =>
                "The agent didn’t receive a queued message. It’s back in your draft.".to_owned(),
            (RecoveredDelivery::Undelivered, count) =>
                format!("The agent didn’t receive {count} queued messages. They’re back in your draft."),
            (RecoveredDelivery::Uncertain, 1) =>
                "Back in your draft: a message that was still queued when this conversation stopped. It has not been resent; the agent may already have received it.".to_owned(),
            (RecoveredDelivery::Uncertain, count) =>
                format!("Back in your draft: {count} messages that were still queued when this conversation stopped. They have not been resent; the agent may already have received some of them."),
        };
        if !self.whole {
            text.push_str(
                " Only part of what was queued could be restored; check it before sending.",
            );
        }
        text
    }
}

const CAPACITY_GUIDANCE: &str =
    "Close a chat you have finished with, then retry. Your message and conversation are kept.";

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum IdleResumeAction {
    /// Submit the composer draft (prompt, slash command, or `/btw` side question).
    Submit { revision: u64, mode: PromptMode },
    /// Apply a permission mode chosen from the mode picker or `+` menu Plan toggle.
    PermissionMode { mode: String, remember: bool },
    /// Send a provider command once the resumed provider is live and ready.
    Command(Command),
}

fn command_wakes_parked_chat(command: &Command) -> bool {
    matches!(
        command,
        Command::Prompt { .. }
            | Command::Slash { .. }
            | Command::Compact
            | Command::Branch { .. }
            | Command::ListBranches
            | Command::SetModel { .. }
            | Command::SetFastMode { .. }
            | Command::SetPermissionMode { .. }
            | Command::RefreshPermissions
            | Command::UpdatePermissionSettings { .. }
            | Command::DismissPermissionDenial { .. }
            | Command::SetInterruptMode { .. }
    )
}

/// A plan waiting for the reader's answer: its Markdown, parsed once when it
/// arrives rather than on every frame, with the text it was parsed from, and
/// what the reader is writing should change.
pub(super) struct PendingPlan {
    text: String,
    pub(super) items: Arc<[cosmic::widget::markdown::Item]>,
    /// The plan's fences, highlighted when it was parsed.
    pub(super) fences: crate::code_fence::Fences,
    pub(super) feedback: text_editor::Content,
}

/// The open model picker. Each opening starts afresh: the query typed last
/// time and the provider browsed then are not what the reader looks for now.
#[derive(Debug, Default)]
pub(super) struct ModelPicker {
    /// The search. While it is empty the picker lists one provider's
    /// models; otherwise it searches every provider's.
    pub(super) query: String,
    /// The provider picked on the rail, or `None` for the conversation's own.
    /// Browsing another provider chooses nothing until one of its models is.
    pub(super) provider: Option<Provider>,
}

pub(super) struct Runtime {
    /// The permission mode this draft's launch recipe previews.
    draft_permission: DraftPermissionPreview,
    /// A chosen or restored model/effort makes even an empty draft worth keeping.
    draft_model_chosen: bool,
    preparation: preparation::State,
    find: Option<String>,
    /// The groups Find matched, in transcript order. Every turn asks whether
    /// it is among them on every frame, so membership is a lookup.
    find_matches: Revised<indexmap::IndexSet<String>>,
    find_disclosure: find::Disclosure,
    child_find_disclosure: HashMap<String, find::Disclosure>,
    find_index: usize,
    find_navigation: find_navigation::State,
    /// What the last copy said at the control it was made from.
    copy_feedback: Option<text_copy::CopyFeedback>,
    /// When a cancel that would also stop background subagents was pressed,
    /// until it is pressed again or lapses.
    pub(super) interrupt_armed: Option<Instant>,
    /// The turn in which the pinned plan last changed, as the snapshot's
    /// `turn_generation` counts turns: only that turn is at work on its step
    /// in hand, and a finished plan is put away once a later turn starts.
    pub(super) plan_turn: u64,
    drop_hover: bool,
    file_suggestions: file_suggestions::State,
    pub(super) target: Target,
    pub(super) session: chat::Session,
    connection: Connection,
    reopening: Option<pending_admission::ReopeningAttachment>,
    reopening_queue_source: Option<chat::Session>,
    /// Set only by exact shared-view retirement, independently of transport failure.
    closed_elsewhere: bool,
    /// The computer the pane was last found on, by the window's name for
    /// it, when that isn't the window's primary, whose files are the only
    /// ones this window reads. What was read or refused under the other
    /// answer is read again once it changes.
    pub(super) files_elsewhere: Option<String>,
    /// The usage limit stopping the conversation, as the daemon judges it.
    usage_limit: Option<crate::agent_execution::directory::UsageLimit>,
    pub(super) limit_refresh_pending: bool,
    visible_limit_episode: Option<failure::LimitEpisode>,
    /// How the provider addresses this conversation's subagents, as the
    /// daemon last said: what a message card resolves its recipient through.
    agent_addresses: crate::chat::client::AgentAddresses,
    /// Whether the pane's inspector lists this conversation's subagents
    /// beside its transcript, as it was when the transcript was last drawn:
    /// the transcript's closing line then leaves counting them to that list.
    agents_beside: std::cell::Cell<bool>,
    /// Whether each subagent status counts has a row in the transcript, for
    /// the snapshot and grouping it was read from.
    helper_rows: std::cell::RefCell<Option<(std::sync::Weak<Snapshot>, revised::Stamp, bool)>>,
    /// The user action awaiting an exact idle resume of a silently parked chat.
    idle_resume: Option<(Target, IdleResumeAction)>,
    /// The first message of a draft, while its conversation starts.
    queued: Option<Queued>,
    /// Messages held here for the next turn, oldest first.
    followups: Vec<Followup>,
    /// Whether a confirmed update holds this conversation's new turns, as
    /// the update's latest state said, so its queue says why it waits.
    pub(super) update_holds: bool,
    /// The outstanding check for whether this conversation has restored prompts.
    restored_wait: Option<update_held::RestoredWait>,
    resume_guards: Vec<ResumeGuard>,
    /// The place of the next thing the reader writes: a held follow-up's ID,
    /// or a message's, so that what comes back to the composer from both
    /// comes back in the order written.
    next_written: u64,
    /// Provider queue entries asked back, until the provider says whether it
    /// let go of each.
    recalling: Vec<Recall>,
    /// Provider queue entries already back in the composer, hidden until the
    /// provider's own listing drops them.
    taken_back: Vec<String>,
    /// Where the messages taken back together are going in the draft.
    recall_batch: Option<RecallBatch>,
    /// The last [`RecallBatch`] id given out.
    recall_batches: u64,
    /// Whether the queue docked on the composer is folded to its heading.
    queue_collapsed: bool,
    restored_queue: Option<RestoredQueue>,
    complete_exit_queue: bool,
    /// How the draft was queued before it was taken back, which is how
    /// sending it again queues it unless the reader chooses otherwise.
    resend: Option<PromptMode>,
    /// The messages a provider that did not come back was still holding when
    /// this conversation stopped, now returned to the composer unsent. Shown
    /// beside the draft until it is sent or the notice is dismissed.
    restored_waiting: Option<RestoredWaiting>,
    queue_draft_position: QueueDraftPosition,
    /// The provider queue a parked runtime last saved, by entry, as a parked
    /// runtime does not refresh the snapshot a live one compares against.
    parked_queue: Vec<String>,
    composer_actions: bool,
    /// The `+` menu's search, cleared each time the menu opens.
    composer_actions_query: String,
    /// Whether the `+` menu's search has the keyboard, so Enter there takes
    /// the menu's first row and that row shows the key.
    composer_search_focused: bool,
    /// The permission mode plan mode replaced, which leaving it restores.
    mode_before_plan: Option<String>,
    /// The mode chosen in the mode menu while the conversation takes it,
    /// which new conversations of its provider start in once it does.
    mode_to_remember: Option<String>,
    branch_picker: bool,
    /// The scheduled work the reader asked the agent to stop, each a job or
    /// the wakeup: its row says it is stopping while it is still scheduled
    /// and the turn that is to stop it has yet to end.
    schedule_stops: Vec<view::ScheduleStop>,
    /// The scheduled run whose details the inspector shows beneath its row.
    schedule_shown: Option<view::ScheduleStop>,
    changes: changes::State,
    /// Joins the parts of a long message back into one before presentation.
    logical_prose: logical_prose::State,
    fork_requested: bool,
    fork_seen: Option<String>,
    snapshot: Arc<Snapshot>,
    prose_layout: Arc<logical_prose::Layout>,
    provider_queue: std::cell::RefCell<prompt::ProviderQueue>,
    source_clock: Option<chat::client::SourceClock>,
    shared_source_clock: disclosure::SharedSourceClock,
    status: std::cell::RefCell<status::Memo>,
    finished_stamp: Option<FinishedStamp>,
    /// When the soonest relative time this conversation shows ("5 min ago",
    /// "Yesterday at 23:42") next reads differently, so a clock tick relabels
    /// them then and not before.
    stamps_change_at: Option<jiff::Timestamp>,
    cache: Revised<HashMap<String, CachedItem>>,
    /// Only the selected child uses this cache. Parent grouping continues to
    /// use its own cache, even when a child uses the same opaque item IDs.
    child_cache: HashMap<String, CachedItem>,
    child_cache_context: Option<String>,
    kept_children: VecDeque<KeptChild>,
    presentation_revision: u64,
    presentation_evicted: bool,
    /// Small tail identity survives body eviction so rehydrating an unchanged
    /// publication does not invent an unread message while scrolled back.
    last_presented_tail: Option<(String, ChangeToken)>,
    /// Only the latest explicitly requested preview is retained outside recency.
    preview_request: Option<RowTarget>,
    /// The rest of the requested preview's gallery, read with it so a tile
    /// in an older gallery loads the gallery rather than one tile at a time.
    preview_gallery: Vec<RowTarget>,
    /// The palette the cache's code blocks are highlighted in.
    syntax_theme: crate::settings::SyntaxTheme,
    /// How the conversation's pull request links read, from what the window
    /// already holds of the pull requests it mentions.
    pull_request_labels: Arc<pull_request_links::Labels>,
    /// Where the link cards of messages laid out with older labels read the
    /// current ones.
    pull_request_live: pull_request_links::Live,
    /// What the inspector last listed for this conversation.
    pull_request_inspected: pull_request_links::Inspected,
    /// The pull requests the conversation's tool calls named, which say what
    /// a bare `#N` means before the inspector lists the conversation.
    pull_request_tooled: pull_request_links::Tooled,
    /// What the labels were last built from.
    pull_request_labels_built_from: Option<LabelSources>,
    /// The snapshot's items grouped into stretches of work, rebuilt only when
    /// the snapshot changes rather than once per frame.
    turns: Revised<Vec<turn::Turn>>,
    /// The launches [`Self::turns`] folds a report into, by their IDs, each
    /// with its own index and its report's.
    reports: HashMap<String, (usize, usize)>,
    selected_subagent: Option<String>,
    scroll_aliases: std::cell::RefCell<Option<view::ScrollAliases>>,
    transcript_memo: std::cell::RefCell<view::TranscriptMemo>,
    dirty_transcript_items: std::cell::RefCell<view::DirtyTranscript>,
    snapshot_synced: std::cell::RefCell<std::sync::Weak<Snapshot>>,
    parent_item_ids_stamp: revised::Stamp,
    cache_synced_stamp: std::cell::Cell<Option<revised::Stamp>>,
    disclosure_synced_stamp: std::cell::Cell<
        Option<(
            revised::Stamp,
            revised::Stamp,
            revised::Stamp,
            revised::Stamp,
            revised::Stamp,
            revised::Stamp,
            revised::Stamp,
            revised::Stamp,
        )>,
    >,
    observed_scroll: scroll::Observations,
    scroll_memory: scroll::Memory,
    /// The images answers' Markdown shows, decoded as they come into view.
    figures: images::figure::Figures,
    /// The previews its page cards show, drawn as they come into view.
    page_previews: page_previews::PagePreviews,
    /// The image viewer over this conversation's transcript. It stays open
    /// as the conversation moves on, and closes only when the reader closes
    /// it, searches the transcript, or the pane goes.
    pub(super) image_viewer: Option<images::Gallery>,
    /// The subagents the inspector's Agents section listed, in order, when
    /// the pointer came over them, held until it leaves so no row slides
    /// under the pointer as subagents finish. See [`agents`].
    agents_hold: Option<agents::Hold>,
    /// Whether the Agents section lists its finished subagents in full
    /// rather than folding them behind their count.
    finished_agents_shown: bool,
    /// How many subagents the Agents section lists on each side of its
    /// fold before the rest wait behind a "Show more" row, so a conversation
    /// with a great many of them builds a bounded list each frame.
    agents_limit: usize,
    /// The Agents section's order and count for the publication shown.
    agents_memo: std::cell::RefCell<agents::Memo>,
    /// The agents and automations the conversation set going through
    /// cagents, while its inspector reads them; see
    /// [`crate::app::chat_activity`].
    activity: Arc<crate::app::chat_activity::Listing>,
    /// Whether the Scheduled section lists every related automation rather
    /// than the first few.
    automations_unfolded: bool,
    child_ordinals: agents::Ordinals,
    /// What each waiting agent waits on, named once per publication.
    agent_work: view::AgentWork,
    /// The ids of items the reader was asked something after.
    ///
    /// A question or an approval request is the agent handing control back, so
    /// it ends the stretch of work that asked and the answer starts a new one.
    /// Requests never enter the transcript and vanish the moment they are
    /// resolved, while the grouping is recomputed from the whole item list on
    /// every snapshot, so the boundary has to be remembered here or answering
    /// a question would merge the work before it into the work after.
    asked_after: HashSet<String>,
    /// The requests whose boundary has already been recorded.
    ///
    /// An optional question stays pending while the agent carries on working,
    /// so without this every refresh would record whatever item was newest
    /// and each item would become a stretch of work of its own. A resolved
    /// request is dropped from here, and a request id is never reused, so the
    /// set stays the size of what is actually pending.
    asked: HashSet<String>,
    /// Whether each group's step strip is open, keyed by the group.
    ///
    /// Explicit reader choices override the configured default and survive
    /// history-page eviction within a bounded disclosure budget.
    opened: Revised<HashMap<String, bool>>,
    /// The exchanges, by their group's key, whose edit cards the reader
    /// asked to see all of rather than the first few.
    edits_unfolded: Revised<HashSet<String>>,
    pub(super) tool_groups_expanded: bool,
    composer: text_editor::Content<cosmic::Renderer>,
    revision: u64,
    attachments: Vec<Attachment>,
    /// Images whose `[Image N]` reference an edit took out of the draft,
    /// which the edit that puts it back returns; see [`draft_images`].
    detached_attachments: Vec<draft_images::Detached>,
    /// Occurrences of inline image tokens in the current draft.
    reference_counts: Option<draft_images::ReferenceCounts>,
    /// Undo and redo for the composer's text, and with it the images its
    /// references hold and the tiles taken off the draft.
    composer_undo: draft_images::History,
    /// The tile whose image the composer's caret is on, which the tray shows
    /// as it shows a hovered one.
    caret_reference: Option<uuid::Uuid>,
    /// The outstanding preview request and the draft image it reads.
    opening_attachment: Option<(uuid::Uuid, Attachment)>,
    thumbnails: thumbnails::Cache,
    attachment_inserts: attachment_inserts::Pending,
    /// The composer revision at which carried-over unsent text may still
    /// repeat a message the conversation received, and which one. Cleared
    /// once the transcript settles it, or the reader edits the text.
    draft_echo: Option<(u64, DraftEcho)>,
    /// A refresh removed delivered text that may still be in the last save.
    draft_echo_settled: bool,
    expanded: Revised<HashSet<String>>,
    /// The rare duplicate IDs in the active window need independent widget
    /// keys and disclosure choices. The ordinary persisted keys remain opaque.
    colliding_row_ids: HashSet<String>,
    parent_cache_keys: HashMap<usize, String>,
    child_cache_keys: HashMap<usize, String>,
    row_owners: row_owners::Owners,
    row_expansions: Revised<Vec<(RowTarget, bool)>>,
    row_unfolded: Revised<HashSet<(RowTarget, String)>>,
    find_expanded_rows: Revised<HashSet<RowTarget>>,
    find_unfolded_rows: Revised<HashSet<(RowTarget, String)>>,
    /// Each child's own disclosures, stamped separately so pruning departed
    /// children never disturbs the selected child's.
    child_expanded: HashMap<String, Revised<HashSet<String>>>,
    child_unfolded: HashMap<String, HashSet<String>>,
    /// Coordination card parts shown in full, as `{item id}#{part}`.
    unfolded: Revised<HashSet<String>>,
    answers: view::Answers,
    /// Each pending plan, by its request.
    plans: HashMap<String, PendingPlan>,
    commands: commands::Commands,
    next_command: u64,
    disconnected: bool,
    /// How the window is putting this disconnected conversation back by
    /// itself (see `reattach`), as its pane says it.
    rejoin: reattach::Rejoin,
    /// A fingerprint of the models this conversation last listed to the
    /// catalog, which takes each list once rather than on every change.
    listed_models: u64,
    visible: AtomicBool,
    /// While hidden, the order this chat was hidden in if it keeps its
    /// presentation and its client's transcript; see [`warm`].
    warm: Option<u64>,
    /// What went wrong with the conversation itself: its provider or its
    /// connection. It is the conversation's state, so it is told as a
    /// failure and decides whether the turn finished with an error.
    error: Option<String>,
    /// Why something tried in this pane didn't happen, told at the
    /// composer rather than as a failure; see [`composer_note`].
    composer_notes: composer_note::Notes,
    /// A Send was turned away because another window started the
    /// conversation, which says so again once this composer gives way to it.
    /// Unlike the note, it outlives what changes the draft, such as a paste.
    declined_started: bool,
    /// The `/btw` card docked on the composer, while it is open.
    side_question: Option<side_question::Thread>,
    /// What dictation shows in this composer, and the download's progress
    /// when that is what it shows.
    dictation: Option<dictation::Pane>,
    dictation_progress: Option<(u64, u64)>,
    /// The message of a typed admission refusal, independent of
    /// provider/account failures. The pane is refused only while that
    /// message is still its error, so a later failure that replaces it is
    /// never guided as a refusal.
    capacity_refusal: Option<String>,
    /// A first message came back because the shared workspace refused to
    /// load this channel or project; Retry loads it and sends again.
    view_refused: Option<crate::workspace_model::views::Scope>,
    /// A Close the daemon refused, shown on the pane until it closes.
    close_refusal: Option<close_refusal::CloseRefusal>,
    /// Resuming this card's stopped provider failed; the reason stands in
    /// `error`, and retry is offered only while it can help.
    resume_failed: bool,
    /// A refused terminal handoff proved this provider stopped. Resume is
    /// available only as an explicit action on this pane.
    terminal_handoff_stopped: bool,
    /// The daemon says repeating this start cannot help, and when the
    /// conversation can come back.
    start_blocked: Option<blocked_recovery::Reopen>,
    /// What the daemon last said about its update restore, which a pane
    /// waiting on it explains.
    update_wait: UpdateWait,
    /// Resume may retire this actor before its replacement answers. Keep the
    /// source body until a successful attachment supplies its successor.
    resume_source_pinned: bool,
    /// Local send errors anchored to the exchange that produced them.
    failures: Vec<failure::Note>,
    /// Notices raised while an earlier page is shown. That page holds
    /// neither the latest prompt nor the latest work, so they are recorded
    /// when the latest page next arrives.
    unplaced_failures: Vec<String>,
    failure_ui: failure::State,
    permission_picker: bool,
    permissions_form: permissions::Form,
    /// Whether the account choice is open.
    account_picker: bool,
    /// What the open account choice's search holds, or `None` when it lists
    /// few enough accounts to show without one. Set as it opens.
    account_query: Option<String>,
    picker_focus: usize,
    picker_keyboard: bool,
    /// Where the open picker returns the keyboard on Escape, when that is
    /// not the picker's own control: the composer, for a picker opened from
    /// it by shortcut or command, or the blocked-permissions control.
    picker_opener: Option<widget::Id>,
    history: composer_history::PromptHistory,
    /// The most recent transcript viewport, used for history pagination.
    selection_bookmarks: std::cell::RefCell<
        HashMap<Option<String>, std::rc::Rc<std::cell::RefCell<selection::Bookmark>>>,
    >,
    selection_document: std::cell::RefCell<view::SelectionDocument>,
    /// Blocked calls' inputs as the permissions card reads them, by tool use
    /// id, so a view parses each input once rather than on every frame.
    denial_inputs: std::cell::RefCell<HashMap<String, Arc<str>>>,
    scroll: view::Scroll,
    /// The height each unloaded item of the main transcript is given.
    history_estimate: std::cell::Cell<view::HistoryEstimate>,
    /// The conversation index the window was last moved to, while the
    /// reader is still in the unloaded history around it.
    sought: Option<u64>,
    /// The conversation's window was last told to stay with the reader
    /// rather than follow its newest items: by a seek, which holds it, and
    /// until a refresh, which follows them again.
    window_held: bool,
    /// The reader left the live end before current layout or command admission.
    deferred_hold: bool,
    subagent_scroll: HashMap<String, view::Scroll>,
    page_request: Option<(view::Page, u64)>,
    deferred_page: Option<HistoryNavigation>,
    /// Pause automatic navigation into unfetched history until an explicit retry.
    earlier_page_failed: bool,
    unseen_activity: bool,
    /// The loaded transcript's height when a page of history was last asked
    /// for from that end, and `None` while the reader is not at that end.
    ///
    /// This is what makes the gesture ask once. A viewport signal arrives
    /// whenever the transcript moves or grows, and a reader parked at the top
    /// of a streaming conversation would otherwise ask for the same page
    /// again on each of them. Recording the height rather than a bare flag is
    /// what lets a pane taller than its own history keep paging: there, the
    /// reader never leaves the boundary, so the arrival of the page is the
    /// only thing that can arm the next one.
    earlier_asked: Option<f32>,
    later_asked: Option<f32>,
    /// The model picker while its popup is open, `None` when closed.
    model_picker: Option<ModelPicker>,
    /// The composer's completion list.
    completion: completion::State,
    completion_typing: Option<completion::Typing>,
    suggestion_dismissed: Option<(Option<String>, u64)>,
}
/// A recently left child's prepared rows. Its worker and preview interests
/// belong to the selected transcript and stop when the reader leaves.
struct KeptChild {
    id: String,
    cache: HashMap<String, CachedItem>,
    bytes: usize,
}

impl Drop for Runtime {
    fn drop(&mut self) {
        tracing::trace!(target: "cagents::memory", process_id = std::process::id(), owner = "chat_runtime", chat_id = %self.session.id,
            released = true, resident_bytes = 0usize, cache_entries = 0usize, exposed_presentation_bytes = 0usize);
    }
}

/// The name the composer accepts for compaction where the provider offers it
/// as a capability rather than as one of its listed commands.
/// The composer status line's pickers' own controls, by role.
pub(super) const ACCOUNT_PICKER_CONTROL: &str = "chat-account-picker";
/// The account choice's search field.
pub(super) const ACCOUNT_SEARCH_CONTROL: &str = "chat-account-search";
/// The scrolling list of accounts under the account choice's search.
pub(super) const ACCOUNT_LIST: &str = "chat-account-list";

/// The most accounts the account choice lists without a search field: a
/// handful reads at a glance, and more is quicker named than found.
pub(super) const ACCOUNTS_WITHOUT_SEARCH: usize = 3;

/// The accounts `query` finds, with each one's place in the full list, which
/// names its control: those whose name holds every word of it, in any case,
/// the ones whose name begins with it first. An empty query finds them all.
pub(super) fn matching_accounts<'a>(
    choices: crate::app::account_ui::AccountChoices<'a>,
    query: &str,
) -> Vec<(usize, crate::app::account_ui::ChatAccount<'a>)> {
    let query = query.trim().to_lowercase();
    let words: Vec<&str> = query.split_whitespace().collect();
    let mut found: Vec<(bool, usize, crate::app::account_ui::ChatAccount<'a>)> = choices
        .into_iter()
        .enumerate()
        .filter_map(|(index, choice)| {
            let name = choice.label.to_lowercase();
            words
                .iter()
                .all(|word| name.contains(word))
                .then(|| (!name.starts_with(query.as_str()), index, choice))
        })
        .collect();
    // Stable, so names alike keep the list's order.
    found.sort_by_key(|(later, _, _)| *later);
    found
        .into_iter()
        .map(|(_, index, choice)| (index, choice))
        .collect()
}
pub(super) const MODEL_PICKER_CONTROL: &str = "chat-model-picker";
pub(super) const PERMISSION_PICKER_CONTROL: &str = "chat-permission-picker";
/// The footer's control for permissions a conversation was refused.
pub(super) const PERMISSION_RESOLVE_CONTROL: &str = "chat-permission-resolve";
/// The `+` menu's search field.
pub(super) const COMPOSER_SEARCH: &str = "chat-actions-search";
/// The permission mode in which a provider plans before it changes anything.
pub(super) const PLAN_MODE: &str = chat::permission_mode::PLAN;
pub(super) use chat::compose::{COMPACT_COMMAND, PERMISSIONS_COMMAND, permissions_available};
use chat::compose::{SlashInvocation, slash_invocation};

/// The name the composer answers itself, by opening the conversation picker,
/// whatever command of that name the provider lists.
pub(super) const RESUME_COMMAND: &str = "resume";

/// What a draft reading `/resume [query]` searches for, or `None` for any
/// other draft.
fn resume_invocation(draft: &str) -> Option<String> {
    let rest = draft.trim().strip_prefix(completion::COMMAND_SIGIL)?;
    let end = rest.find(char::is_whitespace).unwrap_or(rest.len());
    rest[..end]
        .eq_ignore_ascii_case(RESUME_COMMAND)
        .then(|| rest[end..].trim().to_owned())
}

/// What the composer sends for `text`, or why it will not.
fn submission(
    text: &str,
    snapshot: &Snapshot,
    attachments: &[Attachment],
    mode: PromptMode,
) -> Result<Command, &'static str> {
    use chat::compose::Unsendable;
    chat::compose::submission(text, snapshot, attachments, mode).map_err(|refusal| match refusal {
        Unsendable::Permissions => "Permissions are managed in the native permissions panel.",
        Unsendable::PermissionsArguments => {
            "Use /permissions without arguments to open the permissions panel."
        }
        Unsendable::CommandWithAttachments => {
            "Send attachments with a message, not a slash command."
        }
        Unsendable::CompactWithAttachments => "Send attachments with a message, not a compaction.",
    })
}

/// Whether `current` only appends to `previous`. The client's wire lineage
/// proves it for provider items; a long message presented as one is a new
/// item on each publication, so its source's append-only revision proves it.
fn known_append(
    handle: Option<&Arc<ClientHandle>>,
    prose: &logical_prose::State,
    previous: &Arc<chat::Item>,
    current: &Arc<chat::Item>,
) -> bool {
    handle.is_some_and(|handle| handle.known_append(previous, current))
        || prose.proves(previous, current)
}

#[derive(Clone)]
struct Source(async_channel::Receiver<(Target, Wake)>);
impl PartialEq for Source {
    fn eq(&self, other: &Self) -> bool {
        self.0.same_channel(&other.0)
    }
}
impl Eq for Source {}
impl std::hash::Hash for Source {
    fn hash<H: std::hash::Hasher>(&self, state: &mut H) {
        std::any::TypeId::of::<Self>().hash(state);
    }
}
fn stream(source: &Source) -> Pin<Box<dyn iced::futures::Stream<Item = (Target, Wake)> + Send>> {
    Box::pin(iced::futures::stream::unfold(
        source.0.clone(),
        |receiver| async move { receiver.recv().await.ok().map(|wake| (wake, receiver)) },
    ))
}

fn observed_launch(session: &TerminalSession) -> Option<LaunchRecipe> {
    session
        .resume_hint
        .as_deref()
        .and_then(crate::model::agent_recovery::observed_launch_from_hint)
        .or_else(|| Provider::from_program(&session.launch.program).map(|_| session.launch.clone()))
}

/// Whether switching this chat to the native view must leave its source PTY running.
///
/// Codex native chat is the same thread as the CLI, including while a turn is
/// in progress. `ShutdownTerminal` kills that child. The session returned by
/// attach copies the daemon's stored terminal, whose continuity stays
/// `RelaunchAvailable` even while the process is live, so the decision cannot
/// consult `live_proof`. Claude and OMP stop the CLI before native resume, and
/// their source PTY is torn down with the surface.
pub(super) fn retains_source_pty(session: &chat::Session) -> bool {
    session.launch.provider == Provider::Codex
}

/// Whether `recipe` lets its agent act without asking. A new conversation
/// that carries this over from a terminal names it rather than apply it
/// quietly, since it is the one launch option that decides that.
fn bypasses_approvals(recipe: &LaunchRecipe) -> bool {
    let arguments = &recipe.arguments;
    arguments.iter().enumerate().any(|(index, argument)| {
        matches!(
            argument.as_str(),
            "--dangerously-bypass-approvals-and-sandbox"
                | "--yolo"
                | "--dangerously-skip-permissions"
                | "--permission-mode=bypassPermissions"
        ) || (argument == "--permission-mode"
            && arguments
                .get(index + 1)
                .is_some_and(|mode| mode == "bypassPermissions"))
    }) || recipe
        .environment
        .get("CLAUDE_CODE_PERMISSION_MODE")
        .is_some_and(|mode| mode == "bypassPermissions")
}

pub(super) fn conversion(session: &TerminalSession) -> Result<chat::Session, String> {
    let recipe = session
        .agent_resume_recipe()
        .or_else(|| observed_launch(session))
        .ok_or_else(|| {
            "No supported foreground agent is known. Focus the running agent terminal and retry."
                .to_owned()
        })?;
    let provider = Provider::from_program(&recipe.program)
        .ok_or("This terminal is not a supported agent session.")?;
    if !provider.has_native_chat() {
        return Err(provider.native_chat_refusal());
    }
    let identity_flag = provider.resume_flag();
    let session_id = session.agent_resume_recipe().and_then(|recipe| {
        recipe
            .arguments
            .windows(2)
            .find(|pair| pair[0] == identity_flag)
            .map(|pair| pair[1].clone())
    });
    Ok(chat::Session {
        native_continuity: Default::default(),
        owned_codex_listener: session.owned_codex_listener.clone(),
        id: session.id,
        launch: chat::Launch {
            provider,
            recipe,
            session_id,
            draft_model: None,
        },
        proof: None,
        terminal: Some(Box::new(session.clone())),
    })
}

/// The root a terminal replacing this chat names as its recovery origin: the
/// one the chat's own terminal descended from, or the chat itself.
fn succession_root(session: &chat::Session) -> TerminalId {
    session
        .terminal
        .as_ref()
        .and_then(|terminal| terminal.recovery_origin)
        .unwrap_or(session.id)
}

fn return_terminal(session: &chat::Session) -> Result<TerminalSession, String> {
    session.launch.session_id.as_ref().ok_or_else(|| "Waiting for the provider's exact conversation identity. Return is unavailable until it is known.".to_owned())?;
    if session.launch.provider == Provider::Codex
        && let Some(source) = &session.terminal
        && source.continuity.live_proof().is_some()
    {
        return Ok(TerminalSession::clone(source));
    }
    let recipe = session
        .launch
        .terminal_recipe()
        .ok_or_else(|| "Cannot form a safe exact-session terminal resume command.".to_owned())?;
    let id = TerminalId::new();
    let mut terminal = session
        .terminal
        .as_deref()
        .cloned()
        .unwrap_or_else(|| TerminalSession {
            owned_codex_listener: None,
            recovery_origin: None,
            predecessor: None,
            id,
            launch: recipe.clone(),
            continuity: TerminalContinuity::RelaunchAvailable {
                recipe: recipe.clone(),
                last_exit: None,
            },
            resume_hint: None,
            transcript_path: None,
        });
    terminal.id = id;
    terminal.launch = recipe.clone();
    terminal.resume_hint = crate::model::agent_recovery::hint_from_launch(&recipe);
    terminal.continuity = TerminalContinuity::RelaunchAvailable {
        recipe,
        last_exit: None,
    };
    Ok(terminal)
}

/// Gives up a conversation's daemon actor, whatever state its card last saw.
///
/// A live handle is asked first, because a connected client closes its own
/// actor, and the source terminal it was converted from, in one request.
/// Whatever that leaves in doubt - no handle, a disconnected one, a close that
/// failed - is settled against the daemon's inventory: a conversation the
/// daemon no longer lists is closed, and one it does list is attached and
/// closed by identity. `paired` extends that to the source terminal.
fn retire_conversation(
    endpoint: CloseEndpoint,
    handle: Option<Arc<ClientHandle>>,
    session: Option<chat::Session>,
) -> Result<(), String> {
    end_conversation(endpoint, handle, session, super::channel_ui::close_sessions)
}

/// Gives up a failed start the card replaced on its own, like
/// [`retire_conversation`], but never retires an open agent that runs as it:
/// the card's agent check can predate the agents the daemon reports.
fn give_up_failed_start(
    endpoint: CloseEndpoint,
    handle: Option<Arc<ClientHandle>>,
    session: Option<chat::Session>,
) -> Result<(), String> {
    end_conversation(
        endpoint,
        handle,
        session,
        super::channel_ui::close_sessions_sparing_agents,
    )
}

/// Closes a conversation the reader closed, like [`retire_conversation`],
/// and also retires the agent still bound to it after a daemon stop. Giving
/// up a failed start must not do that, so only an explicit Close comes here.
///
/// A reopened conversation that was given no work yet leaves its agent
/// stopped when its process closes, as a reopening its card gave up would; so
/// a live conversation's agent is retired by its session once it has closed.
fn close_conversation(
    endpoint: CloseEndpoint,
    handle: Option<Arc<ClientHandle>>,
    session: Option<chat::Session>,
) -> Result<(), String> {
    // Its agents are retired on its device's daemon once it closes, so it
    // isn't closed at all while that daemon can't be reached: the close
    // stays refused, to be tried again, rather than half done.
    let endpoint = endpoint?;
    let live = handle.is_some();
    end_conversation(
        Ok(endpoint),
        handle,
        session.clone(),
        super::channel_ui::close_sessions_retiring_agents,
    )?;
    match session {
        Some(session) if live => super::channel_ui::close_sessions_retiring_agents(
            endpoint,
            vec![CardKind::Chat(session)],
        ),
        _ => Ok(()),
    }
}

/// Fresh must retire the captured source, including its retained owner, without
/// following a newer conversation that happens to reuse the same native ID.
fn close_fresh_conversation(
    endpoint: CloseEndpoint,
    _handle: Option<Arc<ClientHandle>>,
    source: Option<chat::Session>,
) -> Result<(), String> {
    // Even abandoned Fresh cleanup must not follow an ID-only live handle.
    let source = source
        .ok_or_else(|| "The hosted chat does not match the exact saved conversation".to_owned())?;
    super::channel_ui::close_captured_chat(endpoint?, source)
}

/// Closes a conversation through its live `handle`, which reaches its own
/// device, or else by `close` on the daemon at `endpoint`, its pane's
/// device. A device that isn't connected refuses the close with its reason
/// rather than sending it to another device's daemon.
fn end_conversation(
    endpoint: CloseEndpoint,
    handle: Option<Arc<ClientHandle>>,
    session: Option<chat::Session>,
    close: fn(crate::device::DeviceEndpoint, Vec<CardKind>) -> Result<(), String>,
) -> Result<(), String> {
    let refused = match handle.map(|handle| handle.close()) {
        Some(Ok(())) => return Ok(()),
        Some(Err(error)) => Some(error),
        None => None,
    };
    let Some(session) = session else {
        return refused.map_or(Ok(()), Err);
    };
    // The daemon usually refuses both the same way; say it once.
    let closed = endpoint.and_then(|endpoint| close(endpoint, vec![CardKind::Chat(session)]));
    closed.map_err(|error| match refused {
        Some(refused) if refused != error => format!("{refused}; {error}"),
        _ => error,
    })
}

/// How a pane's conversation is given up: on the daemon at its pane's
/// endpoint, through its live handle when it has one.
type ConversationEnd =
    fn(CloseEndpoint, Option<Arc<ClientHandle>>, Option<chat::Session>) -> Result<(), String>;

/// Why a conversation doesn't start or resume in a pane on another device:
/// such a start is recorded under the window's registry, the primary's.
pub(super) const PANE_START_ELSEWHERE: &str =
    "A conversation can't start in a pane on another computer from this window yet.";

/// Why a pane on `on`, another computer than the window's primary, shows no
/// image: the window reads images only from the primary's files and store.
pub(super) fn images_elsewhere(on: &str) -> String {
    format!("This image is on {on}, so this window can't show it yet.")
}

/// Why a device window shows no image from a file of its own device: it
/// reads only managed images from there.
pub(super) const IMAGE_ON_DEVICE: &str =
    "This image is on another computer, so it can't be shown here.";

/// Why a pane on `on`, another computer than the window's primary, draws no
/// preview of a page it kept: the page is kept on that computer.
pub(super) fn page_elsewhere(on: &str) -> String {
    format!("This page is on {on}, so this window can't show its preview yet.")
}

/// Whether a conversation may start or resume in a pane on `endpoint`: only
/// on the primary. Anywhere else it is blocked, as a retry could only be
/// refused the same way until the window records starts per device.
fn pane_start_endpoint(endpoint: crate::device::DeviceEndpoint) -> Result<(), chat::StartFailure> {
    if endpoint == crate::device::registry().primary() {
        Ok(())
    } else {
        Err(pane_start_elsewhere())
    }
}

fn pane_start_elsewhere() -> chat::StartFailure {
    chat::StartFailure {
        message: PANE_START_ELSEWHERE.into(),
        recovery: chat::Recovery::Blocked,
    }
}

/// The CLI the daemon at `endpoint` still runs for a Codex thread, if any.
///
/// A Codex chat and its CLI are two views of one thread, and the daemon ends
/// the CLI together with the chat. Only the daemon's handoff can go back to
/// it: giving the chat up first would kill the very terminal being returned
/// to, along with any turn it is running.
fn live_codex_source(
    endpoint: super::device_keys::PaneEndpoint,
    chat: TerminalId,
) -> Result<Option<TerminalSession>, String> {
    // A device that isn't connected can't say; nothing else may answer
    // for it.
    let socket = endpoint
        .map_err(|unavailable| unavailable.to_string())?
        .socket_path()
        .map_err(|error| error.to_string())?;
    let mut client = match crate::control::ControlClient::connect(&socket) {
        Ok(client) => client,
        Err(crate::control::ControlError::Connect(error))
            if matches!(
                error.kind(),
                std::io::ErrorKind::NotFound | std::io::ErrorKind::ConnectionRefused
            ) =>
        {
            return Ok(None);
        }
        Err(error) => return Err(format!("Cannot reach the daemon: {error}")),
    };
    Ok(client
        .list()
        .map_err(|error| error.to_string())?
        .into_iter()
        .map(|terminal| terminal.session)
        .find(|terminal| terminal.id == chat && terminal.continuity.live_proof().is_some()))
}

/// What the terminal replacing a chat runs once its actor is gone.
///
/// A conversation the provider named resumes in its CLI, exactly as the
/// daemon's own return would start it. Before a conversation has an identity,
/// open the selected provider's interactive CLI with its account and policy.
fn local_return_launch(
    session: &chat::Session,
    mode: Option<&str>,
) -> Result<LaunchRecipe, String> {
    if session.launch.session_id.is_none() {
        let mut fresh = session.clone();
        fresh.reset_owned_codex_listener();
        let mut recipe = fresh.launch.recipe;
        recipe.environment.remove(REMEMBERED_DRAFT_PERMISSION);
        if session.launch.provider == Provider::Codex {
            // The native launch reserves a local server before one exists.
            // An interactive fresh CLI creates its own managed server.
            let mut arguments = recipe.arguments.iter();
            let mut interactive = Vec::with_capacity(recipe.arguments.len());
            while let Some(argument) = arguments.next() {
                if argument == "--remote"
                    && arguments
                        .clone()
                        .next()
                        .is_some_and(|value| value == "unix://")
                {
                    arguments.next();
                } else if argument != "--remote=unix://" {
                    interactive.push(argument.clone());
                }
            }
            recipe.arguments = interactive;
        }
        let mut recipe = crate::model::agent_recovery::fresh_recipe(&recipe)
            .ok_or_else(|| "Cannot form a safe provider CLI launch command.".to_owned())?;
        chat::apply_terminal_permission_mode(&mut recipe, session.launch.provider, mode)?;
        return Ok(recipe);
    }
    Ok(session.launch.terminal_recipe_with_permission_mode(mode)?)
}

/// A new conversation for `provider` on `account`.
///
/// An account is chosen by pointing the provider's CLI at its home
/// through the recipe's environment, which the daemon lays over its own and
/// which travels with the conversation: resuming or recovering it later
/// starts the CLI on the same home, never on whatever the default has become
/// since. Even the system home is recorded explicitly, because the daemon
/// may have inherited a different environment from the interface.
fn fresh_chat_session(
    provider: Provider,
    id: TerminalId,
    working_directory: PathBuf,
    account: &Account,
    automatic: bool,
) -> Result<chat::Session, String> {
    let mut session = chat::fresh_draft_session(provider, id, working_directory, account)?;
    if automatic {
        session
            .launch
            .recipe
            .environment
            .insert(account::routing::AUTOMATIC_MARKER.into(), "1".into());
    }
    Ok(session)
}

/// Replace the home and its credential policy while keeping the launch options.
fn bind_chat_account(recipe: &mut LaunchRecipe, account: &Account) -> Result<(), String> {
    let names = account::credential_overrides(account.provider);
    recipe
        .environment
        .retain(|name, _| !names.contains(&name.as_str()));
    recipe
        .unset_environment
        .retain(|name| !names.contains(&name.as_str()));
    recipe.unset_environment.extend(
        account
            .credential_overrides()
            .iter()
            .map(|name| (*name).to_owned()),
    );
    if crate::device::is_remote()
        && matches!(account.home, account::AccountHome::System)
        && let Some(variable) = account::home_variable(account.provider)
    {
        // The owning device resolves its system home when it hasn't reported it.
        recipe.environment.remove(variable);
        recipe.unset_environment.remove(variable);
        return Ok(());
    }
    account.bind_home(recipe)
}

/// What a draft for `provider` shows before anything runs: the models the
/// provider listed last, the one chosen among them, and the controls every
/// conversation of that provider offers.
fn draft_snapshot(
    provider: Provider,
    models: Vec<chat::Model>,
    selected_model: Option<String>,
    reasoning: Option<String>,
) -> Snapshot {
    Snapshot {
        capabilities: chat::Capabilities {
            // Codex reports model image support only after its conversation
            // starts. Let a draft stage an image; the first send checks the
            // provider's actual capability and restores the draft on refusal.
            attachments: true,
            model_selection: true,
            reasoning_selection: true,
            permission_modes: draft_permission_modes(provider),
            skill_reach: match provider {
                // As each provider's native chat reports once it starts.
                Provider::Codex | Provider::Antigravity => chat::SkillReach::Anywhere,
                Provider::Claude | Provider::Muse => chat::SkillReach::Leading,
                Provider::Omp => chat::SkillReach::First,
            },
            ..chat::Capabilities::default()
        },
        models,
        selected_model,
        reasoning,
        ..Snapshot::default()
    }
}

/// A catalog can arrive after the draft opened. Keep a remembered choice
/// while availability is unknown, and use the provider default if a list
/// arrives without that model. The phone's start offers the same.
fn supported_draft_preference<'a>(
    provider: Provider,
    catalog: Option<&CatalogObservation>,
    model: &'a str,
    reasoning: Option<&'a str>,
) -> (Option<&'a str>, Option<&'a str>) {
    crate::account::observations::supported_preference(provider, catalog, model, reasoning)
}

/// The permission modes a draft for `provider` offers before its
/// conversation lists its own, as the phone's start offers them.
fn draft_permission_modes(provider: Provider) -> Vec<String> {
    chat::permission_mode::draft_modes(provider)
}

/// A remembered preference belongs to the draft until the reader chooses a
/// mode or the first Send checkpoints its launch. The recipe carries it
/// across saved drafts and shared windows, without exporting it on launch.
const REMEMBERED_DRAFT_PERMISSION: &str = "CAGENTS_REMEMBERED_DRAFT_PERMISSION";

/// Sets the new draft `session` to start in `mode`, if a draft of its
/// provider offers it and the launch then reads as that mode, so the composer
/// shows what will run. Otherwise the provider's own default stays.
///
/// For Claude and Codex, managed-policy and provider-config checks run off the
/// UI thread via [`Cagents::read_draft_permission`] and
/// [`Cagents::check_local_draft_start`] rather than blocking draft creation.
fn start_in_permission_mode(session: &mut chat::Session, mode: Option<&str>) {
    let provider = session.launch.provider;
    let Some(mode) = mode.filter(|mode| {
        draft_permission_modes(provider)
            .iter()
            .any(|offered| offered == mode)
    }) else {
        return;
    };
    if matches!(provider, Provider::Claude | Provider::Codex) {
        session
            .launch
            .recipe
            .environment
            .insert(REMEMBERED_DRAFT_PERMISSION.into(), mode.into());
        clear_draft_permission_override(&mut session.launch.recipe, provider);
        return;
    }
    let mut recipe = session.launch.recipe.clone();
    set_draft_permission_mode(&mut recipe, provider, mode);
    if matches!(
        recipe_permission_mode(&recipe, provider),
        PermissionPreview::Known(Some(read)) if read == mode
    ) {
        session.launch.recipe = recipe;
    }
}

fn clear_draft_permission_override(recipe: &mut LaunchRecipe, provider: Provider) {
    match provider {
        Provider::Claude => chat::clear_claude_permission_mode(recipe),
        Provider::Codex => clear_codex_draft_permission_mode(recipe),
        Provider::Antigravity | Provider::Muse | Provider::Omp => {}
    }
}

#[cfg(test)]
std::thread_local! {
    static UI_DRAFT_PERMISSION_CONFIG_READS: std::cell::Cell<usize> =
        const { std::cell::Cell::new(0) };
}

#[cfg(test)]
fn record_draft_permission_config_read() {
    UI_DRAFT_PERMISSION_CONFIG_READS.with(|reads| reads.set(reads.get() + 1));
}

fn resolve_local_draft_permission(
    recipe: &LaunchRecipe,
    provider: Provider,
    requested: &str,
) -> LocalDraftPermissionResolution {
    #[cfg(test)]
    record_draft_permission_config_read();
    #[cfg(debug_assertions)]
    let started = Instant::now();
    let mut clean = recipe.clone();
    clear_draft_permission_override(&mut clean, provider);
    let apply_remembered = !chat::draft_permission::forbids_mode(&clean, provider, requested);
    let resolution = if apply_remembered {
        LocalDraftPermissionResolution {
            mode: Some(requested.to_owned()),
            apply_remembered: true,
            claude_configured_default: None,
        }
    } else {
        let claude_configured_default = (provider == Provider::Claude)
            .then(|| chat::claude_configured_default_mode(&clean))
            .flatten();
        if let Some(mode) = claude_configured_default.as_deref() {
            chat::apply_claude_permission_mode(&mut clean, mode);
        }
        let mode = draft_permission_mode(&clean, provider)
            .filter(|fallback| !chat::draft_permission::forbids_mode(&clean, provider, fallback));
        LocalDraftPermissionResolution {
            mode,
            apply_remembered: false,
            claude_configured_default,
        }
    };
    #[cfg(debug_assertions)]
    {
        let elapsed = started.elapsed();
        if elapsed >= Duration::from_millis(5) {
            tracing::debug!(
                ?provider,
                elapsed_ms = elapsed.as_millis(),
                "draft permission policy resolution finished"
            );
        }
    }
    resolution
}

fn draft_permission_preserves_authority(
    provider: Provider,
    preview: Option<&str>,
    effective: Option<&str>,
) -> bool {
    effective.is_some()
        && (effective == preview
            || matches!(
                (provider, preview),
                (Provider::Claude, Some("bypassPermissions")) | (Provider::Codex, Some("yolo"))
            ))
}

/// The recipe last considered for a preview, including a resolved absence.
#[derive(Default)]
struct DraftPermissionPreview {
    recipe: Option<(Provider, LaunchRecipe)>,
    pending: Option<u64>,
    mode: Option<String>,
    /// Whether the device checked the inherited choice and will accept it.
    device_allows_preference: Option<bool>,
    checking_start: Option<uuid::Uuid>,
}

#[derive(Clone, Debug)]
pub enum DraftPermissionReading {
    Preview(Option<String>),
    Device(cagents_conversation_history::wire::DraftPermissionResolution),
}

impl From<Option<String>> for DraftPermissionReading {
    fn from(mode: Option<String>) -> Self {
        Self::Preview(mode)
    }
}

impl DraftPermissionPreview {
    /// Supersede an older read before changing the mode displayed by the draft.
    fn select(&mut self, provider: Provider, recipe: &LaunchRecipe, mode: Option<String>) {
        self.recipe = Some((provider, recipe.clone()));
        self.pending = None;
        self.mode = mode;
        self.device_allows_preference = None;
        self.checking_start = None;
    }

    fn matches(&self, provider: Provider, recipe: &LaunchRecipe) -> bool {
        self.recipe
            .as_ref()
            .is_some_and(|(old_provider, old_recipe)| {
                *old_provider == provider && old_recipe == recipe
            })
    }
}

/// Where this window's conversations run, as a sentence names it: its
/// device, or this computer.
fn conversation_place() -> String {
    crate::device::selected()
        .map_or_else(|| "this computer".to_owned(), |device| device.name.clone())
}

fn unresolved_draft_permission(provider: Provider) -> Option<String> {
    (provider == Provider::Antigravity).then(|| ANTIGRAVITY_ASK.into())
}

fn draft_permission_mode(recipe: &LaunchRecipe, provider: Provider) -> Option<String> {
    match recipe_permission_mode(recipe, provider) {
        PermissionPreview::Known(mode) => mode,
        // What Antigravity's own settings start a conversation in; anything
        // they leave unsaid or unreadable asks.
        PermissionPreview::ReadConfig if provider == Provider::Antigravity => {
            #[cfg(test)]
            record_draft_permission_config_read();
            Some(
                if !crate::device::is_remote() && chat::antigravity_configured_bypass(recipe) {
                    chat::ANTIGRAVITY_BYPASS.into()
                } else {
                    ANTIGRAVITY_ASK.into()
                },
            )
        }
        PermissionPreview::ReadConfig => {
            #[cfg(test)]
            record_draft_permission_config_read();
            chat::draft_permission::configured(recipe, provider)
        }
    }
}

fn device_antigravity_draft_mode(
    account: &AccountId,
    reply: crate::device_service::Reply,
) -> &'static str {
    use crate::device_service::{AccountSnapshot, Reply};
    if let Reply::Accounts(value) = reply
        && serde_json::from_value::<AccountSnapshot>(value)
            .is_ok_and(|snapshot| snapshot.antigravity_bypass_accounts.contains(account))
    {
        return chat::ANTIGRAVITY_BYPASS;
    }
    ANTIGRAVITY_ASK
}

fn set_draft_permission_mode(recipe: &mut LaunchRecipe, provider: Provider, mode: &str) {
    if provider == Provider::Claude {
        chat::apply_claude_permission_mode(recipe, mode);
        return;
    }
    if chat::apply_native_permission_mode(recipe, provider, mode) {
        return;
    }
    if provider != Provider::Codex || !matches!(mode, "yolo" | "readOnly" | "workspaceWrite") {
        return;
    }
    clear_codex_draft_permission_mode(recipe);
    match mode {
        "yolo" => recipe.arguments.push("--yolo".into()),
        "readOnly" | "workspaceWrite" => recipe.arguments.extend([
            "--ask-for-approval".into(),
            "on-request".into(),
            "--sandbox".into(),
            if mode == "readOnly" {
                "read-only"
            } else {
                "workspace-write"
            }
            .into(),
        ]),
        _ => {}
    }
}

fn clear_codex_draft_permission_mode(recipe: &mut LaunchRecipe) {
    let mut arguments = Vec::with_capacity(recipe.arguments.len());
    let mut original = std::mem::take(&mut recipe.arguments).into_iter();
    while let Some(argument) = original.next() {
        match argument.as_str() {
            "-a" | "--ask-for-approval" | "-s" | "--sandbox" => {
                original.next();
            }
            "--yolo" | "--dangerously-bypass-approvals-and-sandbox" => {}
            value
                if value.starts_with("--ask-for-approval=") || value.starts_with("--sandbox=") => {}
            _ => arguments.push(argument),
        }
    }
    recipe.arguments = arguments;
}

/// The words a chat whose first message is still waiting to be sent refuses
/// to be left with.
const QUEUED_BLOCKER: &str = "Wait for the first message to be sent before leaving the chat.";

/// How long a queued first message waits, once its provider is ready, for
/// the conversation to list the model it was meant to be sent to, before
/// going to the provider's default instead.
const MODEL_PATIENCE: Duration = Duration::from_secs(10);

/// How many of its pane's ways back a conversation may take, one after
/// another, to send a message resuming stopped work: a reconnect that comes
/// back as saved history, and then the provider that history starts.
/// Bounded, so a way back that keeps failing is not taken without end.
const RESUME_RECOVERIES: u8 = 2;

/// What a chat's pull request labels were built from: the generations of
/// the window's pull request and worktree indexes, the conversation, and
/// whether the inspector held a current list of it.
pub(super) fn completed_queue_key(
    source: TerminalId,
    messages: &[chat::QueuedMessage],
) -> Option<ExitedQueueKey> {
    (!messages.is_empty() && messages.iter().all(|message| message.editable)).then(|| {
        (
            source,
            chat::exited_queue_fingerprint(messages.iter().map(|message| message.id.as_str())),
        )
    })
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct LabelSources {
    board: u64,
    worktrees: u64,
    conversation: TerminalId,
    watched: bool,
    /// The revision of what the chat's tool calls named.
    tooled: u64,
    /// The revision of what was remembered of the conversation's list,
    /// which may come after the chat first labels its links.
    remembered: u64,
}

/// A name belongs to the actor and provider conversation that supplied it.
/// An attached draft can learn its first provider ID before its saved pane.
pub(super) fn chat_can_name_pane(observed: &chat::Session, kind: &CardKind) -> bool {
    let CardKind::Chat(canonical) = kind else {
        return false;
    };
    observed.id == canonical.id
        && observed.launch.provider == canonical.launch.provider
        && observed.launch.recipe == canonical.launch.recipe
        && observed.proof == canonical.proof
        && (observed.launch.session_id == canonical.launch.session_id
            || (canonical.launch.session_id.is_none() && canonical.proof.is_some()))
}

impl Cagents {
    /// Keeps every chat's pull request labels current with what the window
    /// holds. Run after each update: unless the projects' pull requests, their
    /// repositories or the worktree rows changed, it compares a revision per
    /// project and a stamp per chat and does nothing else.
    pub(super) fn sync_pull_request_labels(&mut self) {
        use crate::ui_trace::{Phase, part};
        let board_part = part(Phase::Projection, "labels board refresh");
        let now = unix_ms();
        let pull_requests_lapse_at = self.hold_pull_requests(now);
        let github = &self.github_availability;
        let refresh = &self.refresh_ui;
        self.pull_request_board.refresh(
            &self.sidebar_model.projects,
            |project| {
                github
                    .get(&project)
                    .and_then(GitHubAvailability::repository_key)
            },
            |project| refresh.listed_at(project),
            now,
        );
        // Where each pull request is checked out, for the link cards; it
        // reads the sidebar again only when the projects changed.
        self.pull_request_board
            .observe_work(&self.sidebar_model.projects);
        let (board, worktrees) = (
            self.pull_request_board.generation(),
            self.worktree_paths.generation(),
        );
        // A conversation counts as watched once the shown inspector holds a
        // list taken since it last turned to it, not merely while it is shown:
        // until then what a chat took earlier may no longer be true.
        drop(board_part);
        let watched_part = part(Phase::Projection, "labels watched conversations");
        let watched = self.listed_watched_conversations();
        drop(watched_part);
        let stale_part = part(Phase::Projection, "labels stale chats");
        let memory = &self.pull_request_memory;
        let mut stale = Vec::new();
        let mut cards_lapse_at = None::<u64>;
        for (card, runtime) in &self.cards {
            let CardRuntime::Chat(runtime) = runtime else {
                continue;
            };
            let conversation = runtime.session.id;
            let built_from = LabelSources {
                board,
                worktrees,
                conversation,
                watched: watched.contains(&conversation),
                tooled: runtime.pull_request_tooled.revision(),
                remembered: memory.revision(conversation),
            };
            let inspected_lapse_at = runtime.pull_request_inspected.lapses_at();
            let lapsed = inspected_lapse_at.is_some_and(|at| at <= now);
            if lapsed || runtime.pull_request_labels_built_from != Some(built_from) {
                stale.push((*card, built_from));
            } else if let Some(at) = inspected_lapse_at {
                cards_lapse_at = Some(cards_lapse_at.map_or(at, |soonest| soonest.min(at)));
            }
        }
        drop(stale_part);
        let relabeled = !stale.is_empty();
        for (card, built_from) in stale {
            self.relabel_chat(card, built_from, now);
        }
        if relabeled {
            cards_lapse_at = self
                .cards
                .values()
                .filter_map(|runtime| match runtime {
                    CardRuntime::Chat(runtime) => runtime.pull_request_inspected.lapses_at(),
                    _ => None,
                })
                .min();
        }
        self.refresh_ui.labels_lapse_at = cards_lapse_at
            .into_iter()
            .chain(self.pull_request_board.lapses_at())
            .chain(pull_requests_lapse_at)
            .min();
    }

    /// Stamps each project's pull requests, wherever the sidebar, Projects
    /// and Work show them, with what its last successful read of GitHub
    /// still vouches for at `now`, by the rule the chat's links follow, and
    /// returns when time alone next changes any of them. A project whose
    /// rows already carry their stamp is not borrowed mutably, so an update
    /// that changes no stamp leaves the projects' revision alone.
    fn hold_pull_requests(&mut self, now: u64) -> Option<u64> {
        use crate::ui_controls::Holds;
        let refresh = &self.refresh_ui;
        let mut lapse_at = None::<u64>;
        let mut stale = Vec::new();
        for (index, project) in self.sidebar_model.projects.iter().enumerate() {
            let listed_at = refresh.listed_at(project.id);
            if let Some(at) = Holds::next_lapse(now, listed_at) {
                lapse_at = Some(lapse_at.map_or(at, |soonest| soonest.min(at)));
            }
            let holds = Holds::at(now, listed_at);
            if !project.pull_requests_held_as(holds) {
                stale.push((index, holds));
            }
        }
        // Only the projects whose holds changed are borrowed mutably, since
        // that marks the whole list revised. The views that copy the
        // projects' rows have already been projected for this update, so
        // they take them again.
        if !stale.is_empty() {
            let projects = &mut *self.sidebar_model.projects;
            for (index, holds) in stale {
                projects[index].hold_pull_requests(holds);
            }
            self.refresh_worktrees_pane();
            self.refresh_candidates_pane();
        }
        let inspected_lapse_at = self.pull_request_inspector.hold_pull_requests(now);
        self.work_ui
            .hold_pull_requests(now)
            .into_iter()
            .chain(lapse_at)
            .chain(inspected_lapse_at)
            .min()
    }

    /// Builds one chat's labels from the window's index and what the
    /// inspector listed for its conversation.
    fn relabel_chat(&mut self, card: CardId, built_from: LabelSources, now: u64) {
        let _part =
            crate::ui_trace::part(crate::ui_trace::Phase::Projection, "labels relabel chat");
        // The project whose repository the chat works in, whatever channel it
        // is filed under: the sidebar's channel filing is not where it works.
        let project = self.card_state(card).and_then(|state| {
            let directory = self.unchanneled_card_worktree_indexed(state, &&self.worktree_paths)?;
            self.worktree_paths.project_of(directory)
        });
        let Some(CardRuntime::Chat(runtime)) = self.cards.get_mut(&card) else {
            return;
        };
        // What was listed for a conversation the chat has since left says
        // nothing of the one it is in.
        if runtime
            .pull_request_inspected
            .conversation()
            .is_some_and(|listed| listed != runtime.session.id)
        {
            runtime.pull_request_inspected = pull_request_links::Inspected::default();
        }
        // A list the inspector took before this runtime existed, or while it
        // was parked, is still the latest for its conversation; otherwise
        // what was listed for it last, before a restart perhaps.
        let conversation = runtime.session.id;
        if let Some(list) = pull_request_ui::labelling_list(
            self.pull_request_inspector.conversation_list(conversation),
            &runtime.pull_request_inspected,
            conversation,
            self.pull_request_memory.list(conversation, now),
        ) {
            runtime
                .pull_request_inspected
                .accept(conversation, &list, now);
        }
        runtime.pull_request_inspected.lapse(now);
        let labels = self
            .pull_request_board
            .labels(
                project,
                &runtime.pull_request_inspected,
                &runtime.pull_request_tooled,
                built_from.watched,
            )
            .live_in(&runtime.pull_request_live);
        runtime.pull_request_labels_built_from = Some(built_from);
        runtime.set_pull_request_labels(Arc::new(labels));
    }

    /// Labels `conversation`'s chats from the list the inspector now holds for
    /// it, so they never watch the conversation themselves.
    pub(super) fn label_chat_pull_request_links(&mut self, conversation: TerminalId) {
        let Some(listed) = self
            .pull_request_inspector
            .conversation_list(conversation)
            .cloned()
        else {
            return;
        };
        let (board, worktrees) = (
            self.pull_request_board.generation(),
            self.worktree_paths.generation(),
        );
        let watched = self.inspector_watches(conversation);
        let now = unix_ms();
        let memory = &self.pull_request_memory;
        let remembered = memory.list(conversation, now);
        let changed = self
            .cards
            .iter_mut()
            .filter_map(|(card, runtime)| match runtime {
                CardRuntime::Chat(runtime) if runtime.session.id == conversation => {
                    pull_request_ui::labelling_list(
                        Some(&listed),
                        &runtime.pull_request_inspected,
                        conversation,
                        remembered,
                    )
                    .filter(|list| {
                        runtime
                            .pull_request_inspected
                            .accept(conversation, list, now)
                    })
                    .map(|_| {
                        (
                            *card,
                            LabelSources {
                                board,
                                worktrees,
                                conversation,
                                watched,
                                tooled: runtime.pull_request_tooled.revision(),
                                remembered: memory.revision(conversation),
                            },
                        )
                    })
                }
                _ => None,
            })
            .collect::<Vec<_>>();
        for (card, built_from) in changed {
            self.relabel_chat(card, built_from, now);
        }
    }
}

impl Cagents {
    /// Whether the focused chat has a menu or picker open; see
    /// [`Runtime::has_open_menu`]. Only the focused pane counts: a menu is
    /// opened from the pane that has focus, and one left flagged open in a
    /// pane no longer shown, a hidden channel's for example, is not drawn
    /// and must not hold the pointer's focus everywhere.
    pub(super) fn chat_menu_open(&self) -> bool {
        self.workspace
            .focused()
            .and_then(|card| self.cards.get(&card))
            .is_some_and(
                |runtime| matches!(runtime, CardRuntime::Chat(runtime) if runtime.has_open_menu()),
            )
    }

    /// Whether `card` is a chat whose message input, or the picker search
    /// standing in for it, is in the widget tree: it has a runtime that is
    /// neither starting, changing session nor waiting for admission.
    pub(super) fn chat_input_drawn(&self, card: CardId) -> bool {
        matches!(
            self.cards.get(&card),
            Some(CardRuntime::Chat(runtime)) if !runtime.awaiting_admission()
        ) && !self.chat_ui.phases.contains_key(&card)
    }

    fn chat_settings_unavailable(&self, card: CardId) -> Option<&'static str> {
        if self.chat_closed_elsewhere(card) {
            return Some(
                "This conversation was closed in another window, so its settings can't change here.",
            );
        }
        match self.chat_ui.phases.get(&card) {
            Some(Phase::Returning { .. }) => Some(
                "This conversation is going back to its terminal, so its settings can't change here.",
            ),
            Some(Phase::Closing { .. }) => {
                Some("This conversation is closing, so its settings can't change.")
            }
            _ if self.chat_start_pending(card) => {
                Some("This conversation's settings can change once it is ready. Try again then.")
            }
            _ => None,
        }
    }

    /// Keyboard and palette commands use the same pickers as the composer.
    /// Respect the control's availability before capturing a selection gesture.
    pub(super) fn open_chat_control(
        &mut self,
        command: crate::workspace_widget::GlobalShortcut,
    ) -> Task<Message> {
        use crate::workspace_widget::GlobalShortcut;
        let Some(card) = self.workspace.focused() else {
            return Task::none();
        };
        if self.pane_content_inputs_blocked(card) {
            return Task::none();
        }
        let Some(CardRuntime::Chat(runtime)) = self.cards.get(&card) else {
            return Task::none();
        };
        if runtime.awaiting_admission() {
            return Task::none();
        }
        let target = runtime.target;
        // A shortcut for a picker the pane can't open says why there, as a
        // press on it would.
        if let Some(note) = self.chat_settings_unavailable(card) {
            self.say_in_chat(card, note);
            return Task::none();
        }
        let provider = runtime.session.launch.provider.label();
        let action = match command {
            GlobalShortcut::ChatAccount
                if runtime.choosing()
                    && self
                        .chat_accounts(
                            runtime.session.launch.provider,
                            &runtime.session.launch.recipe,
                        )
                        .is_some_and(|accounts| accounts.choosable) =>
            {
                Action::AccountPicker(target, !runtime.account_picker)
            }
            GlobalShortcut::ChatModel
                if runtime.is_draft()
                    || (runtime.snapshot.capabilities.model_selection
                        && !runtime.snapshot.models.is_empty()) =>
            {
                Action::ModelPicker(target, runtime.model_picker.is_none())
            }
            GlobalShortcut::ChatPermissions
                if !runtime.snapshot.capabilities.permission_modes.is_empty()
                    && !runtime.permission_change_waits_for_turn() =>
            {
                Action::PermissionPicker(target, !runtime.permission_picker)
            }
            GlobalShortcut::ChatAccount => {
                let note = runtime
                    .draft_choice_refusal("the account")
                    .unwrap_or_else(|| {
                        if runtime.is_draft() {
                            format!("There is no other {provider} account to choose.")
                        } else {
                            "This conversation's account can't be changed from here.".into()
                        }
                    });
                self.say_in_chat(card, note);
                return Task::none();
            }
            GlobalShortcut::ChatModel => {
                let note = if runtime.snapshot.capabilities.model_selection {
                    format!("{provider} hasn't listed its models yet.")
                } else {
                    format!("{provider} can't change this conversation's model.")
                };
                self.say_in_chat(card, note);
                return Task::none();
            }
            GlobalShortcut::ChatPermissions => {
                let note = if runtime.snapshot.capabilities.permission_modes.is_empty() {
                    format!("{provider} offers no permission modes here.")
                } else {
                    runtime.permission_change_turn_refusal()
                };
                self.say_in_chat(card, note);
                return Task::none();
            }
            _ => return Task::none(),
        };
        // The shortcut that opened a picker closes it as Escape does.
        if matches!(
            action,
            Action::AccountPicker(_, false)
                | Action::ModelPicker(_, false)
                | Action::PermissionPicker(_, false)
        ) && let Some(opener) = runtime.open_picker_opener()
        {
            return self.handle_chat_ui(Action::DismissPicker(target, opener));
        }
        let permission_controls = runtime.permission_controls(
            !runtime.disconnected
                && (!runtime.snapshot.exited || runtime.silently_parked())
                && runtime.queued.is_none(),
        );
        let opening_accounts = matches!(action, Action::AccountPicker(_, true));
        let mut focus = match &action {
            Action::PermissionPicker(_, true) => runtime
                .snapshot
                .permission_mode
                .as_ref()
                .map(|mode| card_control_id(card, &format!("chat-permission-mode-{mode}")))
                .filter(|id| permission_controls.contains(id))
                .or_else(|| permission_controls.first().cloned()),
            _ => None,
        };
        // The picker takes the place of a status bar popover.
        self.chrome_ui.close_popup(chrome_ui::Popup::Device);
        self.chrome_ui.close_popup(chrome_ui::Popup::Phone);
        let keyboard = self.card_keyboard_focus(card);
        let task = self.handle_chat_ui(action);
        if let Some(runtime) = self.chat_runtime_mut(target) {
            if opening_accounts {
                // Opening decided whether the list is long enough to search.
                // Focusing a control it does not draw would blur the pane.
                focus = runtime.account_picker.then(|| {
                    card_control_id(
                        card,
                        if runtime.account_query.is_some() {
                            ACCOUNT_SEARCH_CONTROL
                        } else {
                            "chat-account-choice-0"
                        },
                    )
                });
            }
            // A shortcut opens the picker from wherever the keyboard is in
            // the pane, usually its composer: Escape returns there.
            runtime.picker_opener = Some(keyboard);
            runtime.picker_keyboard = focus.is_some();
            runtime.picker_focus = focus
                .as_ref()
                .and_then(|id| permission_controls.iter().position(|control| control == id))
                .filter(|_| command == GlobalShortcut::ChatPermissions)
                .unwrap_or(0);
        }
        match focus {
            Some(id) => Task::batch([
                task,
                iced::widget::operation::focus(id).map(cosmic::Action::App),
            ]),
            None => task,
        }
    }

    pub(super) fn chat_picker_owns_keyboard(&self) -> bool {
        self.workspace
            .focused()
            .filter(|card| !self.pane_content_inputs_blocked(*card))
            .and_then(|card| self.cards.get(&card))
            .is_some_and(|card| {
                matches!(card, CardRuntime::Chat(runtime)
                if runtime.picker_keyboard
                    && (runtime.account_picker || (runtime.permission_picker
                        && runtime.permissions_form.page == permissions::Page::Blocked)))
            })
    }

    pub(super) fn chat_picker_key(&mut self, event: &keyboard::Event) -> Option<Task<Message>> {
        if !self.chat_picker_owns_keyboard() {
            return None;
        }
        let card = self.workspace.focused()?;
        if self.pane_content_inputs_blocked(card) {
            return None;
        }
        let CardRuntime::Chat(runtime) = self.cards.get(&card)? else {
            return None;
        };
        let backwards = super::is_tab_press(event).or_else(|| match event {
            keyboard::Event::KeyPressed {
                key: keyboard::Key::Named(key),
                modifiers,
                ..
            } if modifiers.is_empty() => match key {
                keyboard::key::Named::ArrowUp => Some(true),
                keyboard::key::Named::ArrowDown => Some(false),
                _ => None,
            },
            _ => None,
        })?;
        let ring: Vec<_> = if runtime.account_picker {
            let accounts = self
                .chat_accounts(
                    runtime.session.launch.provider,
                    &runtime.session.launch.recipe,
                )
                .filter(|accounts| accounts.choosable)?;
            // The search leads, as it does on screen, then the accounts it
            // finds.
            let query = runtime.account_query.as_deref();
            query
                .map(|_| card_control_id(card, ACCOUNT_SEARCH_CONTROL))
                .into_iter()
                .chain(
                    matching_accounts(accounts.choices, query.unwrap_or_default())
                        .into_iter()
                        .map(|(index, _)| {
                            card_control_id(card, &format!("chat-account-choice-{index}"))
                        }),
                )
                .chain(std::iter::once(card_control_id(
                    card,
                    "chat-manage-accounts",
                )))
                .collect()
        } else {
            runtime.permission_controls(
                !self.chat_start_pending(card)
                    && !runtime.disconnected
                    && (!runtime.snapshot.exited || runtime.silently_parked())
                    && runtime.queued.is_none(),
            )
        };
        if ring.is_empty() {
            return None;
        }
        let target = runtime.target;
        let current = runtime.picker_focus.min(ring.len() - 1);
        let next = if backwards {
            (current + ring.len() - 1) % ring.len()
        } else {
            (current + 1) % ring.len()
        };
        self.chat_runtime_mut(target)?.picker_focus = next;
        let runtime = self.chat_runtime_mut(target)?;
        let task = if runtime.permission_picker {
            iced::advanced::widget::operate(iced::advanced::widget::operation::scoped(
                card_control_id(card, "chat-permissions-surface"),
                iced::advanced::widget::operation::focusable::focus(ring[next].clone()),
            ))
        } else if runtime.account_query.is_some() {
            // A long list scrolls, and the keyboard's row comes into view.
            crate::ui_controls::focus_and_reveal(
                ring[next].clone(),
                card_control_id(card, ACCOUNT_LIST),
            )
        } else {
            iced::widget::operation::focus(ring[next].clone())
        };
        Some(task.map(cosmic::Action::App))
    }

    pub(super) fn open_chat_find(&mut self) -> Option<Task<Message>> {
        let card = self.workspace.focused()?;
        let Some(CardRuntime::Chat(runtime)) = self.cards.get_mut(&card) else {
            return None;
        };
        runtime.find.get_or_insert_with(String::new);
        // Find shows its matches in the transcript the viewer covers.
        runtime.dismiss_image_viewer();
        Some(
            iced::widget::operation::focus(card_control_id(card, "chat-find"))
                .map(cosmic::Action::App),
        )
    }

    fn chat_find_next(&mut self, target: Target, forward: bool) -> Task<Message> {
        if let Some(runtime) = self.chat_runtime_mut(target) {
            runtime.refresh_find();
        }
        self.chat_find_step(target, forward)
    }

    /// Moves to the next or previous of the matches Find last refreshed.
    fn chat_find_step(&mut self, target: Target, forward: bool) -> Task<Message> {
        let Some(runtime) = self.chat_runtime_mut(target) else {
            return Task::none();
        };
        if runtime.find_matches.is_empty() {
            if runtime.find.as_ref().is_some_and(|query| !query.is_empty()) {
                return self.begin_find_navigation(target, None);
            }
            runtime.find_navigation.cancel();
            return Task::none();
        }
        runtime.find_index = if forward {
            (runtime.find_index + 1) % runtime.find_matches.len()
        } else {
            (runtime.find_index + runtime.find_matches.len() - 1) % runtime.find_matches.len()
        };
        let key = runtime.find_matches[runtime.find_index].clone();
        runtime.reveal_child_find_match(&key);
        self.begin_find_navigation(target, Some(key))
    }
    fn refresh_file_suggestions(
        &mut self,
        target: Target,
        previous_word: Option<(usize, usize)>,
    ) -> Task<Message> {
        // Another device's checkout is listed by that device's Git, which
        // this window doesn't ask yet; the primary's would be the wrong one.
        let elsewhere = self
            .card_elsewhere_device(target.card)
            .map(super::device_refusals::computer_name);
        let Some(runtime) = self.chat_runtime_mut(target) else {
            return Task::none();
        };
        if !runtime.is_visible() {
            return Task::none();
        }
        let Some(word) = runtime.file_completion_word() else {
            return Task::none();
        };
        let checkout = &runtime.session.launch.recipe.working_directory;
        let opened = previous_word != Some(word);
        if let Some(on) = elsewhere {
            runtime.file_suggestions.refuse_elsewhere(checkout, on);
            return Task::none();
        }
        let Some(request) = runtime
            .file_suggestions
            .begin(checkout, Instant::now(), opened)
        else {
            return Task::none();
        };
        let previous = runtime.file_suggestions.paths(checkout);
        cosmic::task::future(async move {
            let result = request.read(previous).await;
            Message::ChatUi(Action::Files(target, request, result))
        })
    }
    /// Points a draft at `model` of `provider`, or at that provider's
    /// default where `model` is `None`.
    ///
    /// Nothing runs yet, so nothing is closed or started: a move to another
    /// provider only records, on that provider's default account, what the
    /// first message will start.
    fn choose_draft_model(
        &mut self,
        target: Target,
        provider: Provider,
        model: Option<String>,
    ) -> Task<Message> {
        // A first Send is saving this draft's identity; its receipt decides
        // what storage holds, so the draft's source is fixed until it answers.
        if self.chat_start_pending(target.card) {
            return Task::none();
        }
        let Some(runtime) = self.chat_runtime_mut(target) else {
            return Task::none();
        };
        runtime.model_picker = None;
        let refusal = if runtime.is_draft() {
            runtime.draft_choice_refusal("the model")
        } else {
            Some("This conversation has started. Choose from the models it offers now.".into())
        };
        if let Some(refusal) = refusal {
            runtime.note_attempt(refusal);
            return Task::none();
        }
        let directory = runtime.session.launch.recipe.working_directory.clone();
        let models = self
            .account_ui
            .catalog(provider)
            .map(|catalog| catalog.models.clone())
            .unwrap_or_default();
        let account = self.default_account_for_directory(provider, &directory);
        let automatic = self.automatic_accounts_for_directory(provider, &directory);
        let remembered_mode = self
            .settings
            .chat_permission_mode(provider)
            .map(str::to_owned);
        let Some(runtime) = self.chat_runtime_mut(target) else {
            return Task::none();
        };
        // Re-picking the current choice names the same refused launch.
        let changed =
            runtime.session.launch.provider != provider || runtime.snapshot.selected_model != model;
        let moved = if runtime.session.launch.provider == provider {
            None
        } else {
            match fresh_chat_session(
                provider,
                runtime.session.id,
                runtime.session.launch.recipe.working_directory.clone(),
                &account,
                automatic,
            ) {
                // A draft moved to another provider starts as a new one of
                // that provider would.
                Ok(mut session) => {
                    start_in_permission_mode(&mut session, remembered_mode.as_deref());
                    Some(session)
                }
                Err(error) => {
                    runtime.error = Some(error);
                    return Task::none();
                }
            }
        };
        // An effort carries over to a model that offers it, which is what a
        // reader moving between two models of one family expects.
        let reasoning = runtime.snapshot.reasoning.clone().filter(|reasoning| {
            models.iter().any(|candidate| {
                Some(&candidate.id) == model.as_ref() && candidate.reasoning.contains(reasoning)
            })
        });
        let mut snapshot = draft_snapshot(provider, models, model.clone(), reasoning.clone());
        if moved.is_none() {
            snapshot.skills.clone_from(&runtime.snapshot.skills);
            snapshot
                .permission_mode
                .clone_from(&runtime.snapshot.permission_mode);
        }
        runtime.draft_model_chosen = true;
        runtime.snapshot = Arc::new(snapshot);
        runtime.completion.restart(true);
        if let Some(session) = &moved {
            runtime.session = session.clone();
            runtime.error = None;
        }
        // The choice is the draft's, so every window showing it shows it.
        draft_choice::set(&mut runtime.session, &(model.clone(), reasoning.clone()));
        let session = runtime.session.clone();
        if changed {
            // The composer's note, such as an attachment refusal, answered
            // the previous model's rules.
            runtime.drop_attempt_note();
            // The refusal answered the previous launch; this one was never tried.
            runtime.release_start_block();
        }
        let remember = self.remember_chat_model(provider, model, reasoning);
        if moved.is_some() {
            self.clear_chat_account_recovery(target.card);
        }
        self.replace_chat_conversation(target.card, session);
        let skills = if moved.is_some() {
            self.load_draft_details(target)
        } else {
            Task::none()
        };
        Task::batch([
            remember,
            skills,
            self.save_snapshot_soon(),
            iced::widget::operation::focus(card_control_id(target.card, "chat-composer"))
                .map(cosmic::Action::App),
        ])
    }

    /// Starts the next conversation of `provider` on `model` at `reasoning`,
    /// or on the provider's default where no model is named.
    fn remember_chat_model(
        &mut self,
        provider: Provider,
        model: Option<String>,
        reasoning: Option<String>,
    ) -> Task<Message> {
        self.chat_ui.rejected_draft_models.remove(&provider);
        self.settings
            .set_chat_model_preference(provider, model, reasoning);
        self.save_chat_preference(crate::settings::ChatPreference::Model(provider))
    }

    pub(super) fn observe_chat_model_preferences(&mut self, settings: &AppSettings) {
        self.chat_ui.rejected_draft_models.retain(|provider, _| {
            self.settings.chat_model_preference(*provider)
                == settings.chat_model_preference(*provider)
        });
    }

    /// Starts new conversations of `provider` in `mode`, which the reader
    /// chose for one of its conversations. Plan mode is a stance taken for
    /// one task, and leaving it returns to the mode it replaced, so a new
    /// conversation never starts in it. Nor does an approval and sandbox
    /// pair a Codex thread was already running in, which a draft doesn't
    /// offer, so the mode remembered before stays.
    fn remember_chat_permission_mode(&mut self, provider: Provider, mode: &str) -> Task<Message> {
        if mode == PLAN_MODE
            || provider == Provider::Codex
                && !draft_permission_modes(provider)
                    .iter()
                    .any(|offered| offered == mode)
        {
            return Task::none();
        }
        self.settings.set_chat_permission_mode(provider, mode);
        self.save_chat_preference(crate::settings::ChatPreference::PermissionMode(provider))
    }

    /// Puts the new, unconfigured draft `session` in the permission mode last
    /// chosen for its provider. A mode its provider no longer offers, or its
    /// launch cannot take, leaves the provider's own default.
    fn start_in_remembered_permission_mode(&self, session: &mut chat::Session) {
        let mode = self.settings.chat_permission_mode(session.launch.provider);
        start_in_permission_mode(session, mode);
    }

    /// What a new draft of `provider` shows: the models it listed last, and
    /// the one last chosen among them.
    fn chat_draft_snapshot(&self, provider: Provider) -> Snapshot {
        let catalog = self.account_ui.catalog_observation(provider);
        let models = catalog
            .map(|catalog| catalog.models.clone())
            .unwrap_or_default();
        let (model, reasoning) = self
            .settings
            .chat_model_preference(provider)
            .filter(|(model, _)| {
                self.chat_ui
                    .rejected_draft_models
                    .get(&provider)
                    .is_none_or(|rejected| rejected.as_str() != *model)
            })
            .map_or((None, None), |(model, reasoning)| {
                supported_draft_preference(provider, catalog, model, reasoning)
            });
        draft_snapshot(
            provider,
            models,
            model.map(str::to_owned),
            reasoning.map(str::to_owned),
        )
    }

    /// A specific launch can refuse a model its provider offers elsewhere.
    /// Suppress it here without clearing the person's shared preference.
    fn reject_draft_model(&mut self, provider: Provider, model: &str) {
        if self
            .settings
            .chat_model_preference(provider)
            .is_some_and(|(remembered, _)| remembered == model)
        {
            self.chat_ui
                .rejected_draft_models
                .insert(provider, model.to_owned());
        }
    }

    /// Points a draft at account `id` of its own provider.
    fn choose_chat_account(&mut self, target: Target, id: AccountId) -> Task<Message> {
        let account = self.known_account(&id);
        let Some(runtime) = self.chat_runtime_mut(target) else {
            return Task::none();
        };
        let refusal = if !runtime.is_draft() {
            Some("This conversation's account can't be changed from here.".into())
        } else if account
            .as_ref()
            .is_none_or(|account| account.provider != runtime.session.launch.provider)
        {
            Some("That account is no longer available for this conversation.".into())
        } else {
            runtime.draft_choice_refusal("the account")
        };
        if let Some(refusal) = refusal {
            runtime.close_account_picker();
            runtime.note_attempt(refusal);
            return Task::none();
        }
        let Some(account) = account else {
            return Task::none();
        };
        match self.select_chat_draft_account(target, &account, false) {
            Ok(task) => task,
            Err((reason, note)) => {
                let note = match reason {
                    SendRefusal::Starting => {
                        "This conversation is already starting, so its account can't be changed now. Your draft is kept.".into()
                    }
                    SendRefusal::StaleComposer => {
                        "This draft changed before the account could be changed. Check it and choose the account again.".into()
                    }
                    _ => note,
                };
                if let Some(runtime) = self.chat_runtime_mut(target) {
                    runtime.note_attempt(note);
                }
                Task::none()
            }
        }
    }

    /// Rebind an unstarted draft while keeping its permission mode and other
    /// launch options. A failed rebind leaves the draft in place.
    fn select_chat_draft_account(
        &mut self,
        target: Target,
        account: &Account,
        automatic: bool,
    ) -> Result<Task<Message>, (SendRefusal, String)> {
        if self.chat_start_pending(target.card) {
            return Err((SendRefusal::Starting, STARTING_REFUSAL.into()));
        }
        let recovering = self.chat_ui.removed_accounts.contains(&target.card)
            || self.chat_ui.restorable_accounts.contains_key(&target.card);
        let runtime = self
            .chat_runtime_mut(target)
            .ok_or_else(|| (SendRefusal::StaleComposer, STALE_COMPOSER.into()))?;
        runtime.close_account_picker();
        let session = Self::prepare_chat_draft_account(runtime, account, automatic)?;
        let changed_home = chat_account_home(&session) != chat_account_home(&runtime.session);
        if session == runtime.session {
            return Ok(Task::none());
        }
        if account.provider == Provider::Antigravity
            || runtime.inherits_remembered_draft_permission()
        {
            runtime.cancel_deferred_send();
        }
        runtime.session = session.clone();
        runtime.release_start_block();
        runtime.drop_attempt_note();
        Arc::make_mut(&mut runtime.snapshot).skills.clear();
        runtime.completion.restart(true);
        if changed_home && recovering {
            runtime.error = None;
            self.clear_chat_account_recovery(target.card);
        }
        self.replace_chat_conversation(target.card, session);
        Ok(self.load_draft_details(target))
    }

    fn prepare_chat_draft_account(
        runtime: &Runtime,
        account: &Account,
        automatic: bool,
    ) -> Result<chat::Session, (SendRefusal, String)> {
        if let Some((reason, note)) = runtime.draft_start_refusal() {
            return Err((reason, note.into()));
        }
        if !runtime.session.is_unstarted() {
            return Err((SendRefusal::DraftAlreadyStarted, ALREADY_STARTED.into()));
        }
        if account.provider != runtime.session.launch.provider {
            return Err((
                SendRefusal::AccountProviderMismatch,
                "That account belongs to a different provider. Choose an account for this draft’s provider and try again.".into(),
            ));
        }
        let mut session = runtime.session.clone();
        let recipe = &mut session.launch.recipe;
        if let Err(error) = bind_chat_account(recipe, account) {
            return Err((
                SendRefusal::AccountLaunchSettings,
                format!(
                    "Couldn’t change accounts while keeping this draft’s launch settings.{} {error}",
                    if automatic {
                        " Your message wasn’t sent."
                    } else {
                        ""
                    }
                ),
            ));
        }
        // The picker is a pin even when it names the account already in use.
        if automatic {
            recipe
                .environment
                .insert(account::routing::AUTOMATIC_MARKER.into(), "1".into());
        } else {
            recipe
                .environment
                .remove(account::routing::AUTOMATIC_MARKER);
        }
        let changed_home = chat_account_home(&session) != chat_account_home(&runtime.session);
        if automatic && !changed_home {
            return Err((
                SendRefusal::AccountUnchanged,
                "Couldn’t switch to another account. Review the draft’s account and try again."
                    .into(),
            ));
        }
        if automatic && account.provider == Provider::Antigravity {
            // Routing is part of this Send. Carry its existing mode to the
            // new account rather than re-deriving it from that account's settings.
            let mode = runtime.chosen_permission_mode().unwrap_or(ANTIGRAVITY_ASK);
            if !chat::apply_native_permission_mode(
                &mut session.launch.recipe,
                account.provider,
                mode,
            ) {
                return Err((
                    SendRefusal::PermissionModeChanged,
                    "Review the draft’s permission mode, then try again.".into(),
                ));
            }
        }
        if changed_home
            && let Some(mode) = session
                .launch
                .recipe
                .environment
                .get(REMEMBERED_DRAFT_PERMISSION)
                .cloned()
        {
            // Keep the remembered preference marker and clear any previous
            // account's override. Both local and remote drafts resolve the
            // new account's policy off the UI thread.
            clear_draft_permission_override(&mut session.launch.recipe, account.provider);
            session
                .launch
                .recipe
                .environment
                .insert(REMEMBERED_DRAFT_PERMISSION.into(), mode);
        }
        Ok(session)
    }

    fn clear_chat_account_recovery(&mut self, card: CardId) {
        self.chat_ui.removed_accounts.remove(&card);
        self.chat_ui.restorable_accounts.remove(&card);
    }

    /// Match the daemon's restore offer to the home the refused launch used.
    fn restorable_chat_account(
        session: &chat::Session,
        removed: Option<RemovedAccount>,
    ) -> Option<RemovedAccount> {
        let removed = removed?;
        if !removed.restorable_home || removed.provider != session.launch.provider {
            return None;
        }
        let path = Path::new(chat_account_home(session)?);
        let root = path.parent()?.parent()?;
        (account::managed_home_identity(root, path) == Some((removed.provider, removed.key)))
            .then_some(removed)
    }

    /// Offers to restore `own`'s account after the daemon refused `card`
    /// because its account list does not name it, and asks for that at once.
    ///
    /// The refused start requests restoration of the conversation's account.
    /// Unless `again`, a later refusal for the same account keeps its reason
    /// on screen and leaves retrying, or another account, to the reader. A
    /// draft's message is sent once the account is restored.
    fn offer_chat_account_restore(
        &mut self,
        card: CardId,
        own: &chat::Session,
        removed: Option<RemovedAccount>,
        again: bool,
    ) -> Task<Message> {
        let Some(RemovedAccount { provider, key, .. }) =
            Self::restorable_chat_account(own, removed)
        else {
            self.chat_ui.restorable_accounts.remove(&card);
            return Task::none();
        };
        let resend = match self.cards.get(&card) {
            Some(CardRuntime::Chat(runtime)) => Resend::of(runtime),
            _ => None,
        };
        let offered = self
            .chat_ui
            .restorable_accounts
            .get(&card)
            .filter(|offered| (offered.provider, offered.key) == (provider, key));
        if offered.is_some() && !again {
            return Task::none();
        }
        let request = offered.and_then(|offered| offered.request);
        self.chat_ui.restorable_accounts.insert(
            card,
            RestorableAccount {
                provider,
                key,
                request,
                failure: None,
                resend,
            },
        );
        self.restore_chat_account(card)
    }

    /// Lists the conversation's own account again, on the device that keeps
    /// its home, so the conversation continues where its history is.
    fn restore_chat_account(&mut self, card: CardId) -> Task<Message> {
        if self.chat_retry_blocked(card) || self.chat_start_pending(card) {
            return Task::none();
        }
        let Some(restorable) = self.chat_ui.restorable_accounts.get_mut(&card) else {
            return Task::none();
        };
        if restorable.request.is_some() {
            return Task::none();
        }
        let request = uuid::Uuid::new_v4();
        restorable.request = Some(request);
        restorable.failure = None;
        let operation = account::remote::Operation::Restore {
            provider: restorable.provider,
            key: restorable.key,
        };
        // A draft has no recovery controls; its refusal says what is under way.
        if let Some(CardRuntime::Chat(runtime)) = self.cards.get_mut(&card)
            && runtime.is_draft()
        {
            runtime.error = Some(
                "This account isn't in the account list, but its files were kept. Checking its sign-in to restore it…"
                    .into(),
            );
        }
        cosmic::task::future(async move {
            let result =
                tokio::task::spawn_blocking(
                    move || match crate::device_service::request_for_reader(
                        crate::device_service::Operation::AccountLifecycle { operation },
                    )? {
                        crate::device_service::Reply::AccountLifecycle(value) => {
                            serde_json::from_value(value).map_err(|error| error.to_string())
                        }
                        _ => Err("The device did not restore the account".into()),
                    },
                )
                .await
                .map_err(|error| error.to_string())
                .and_then(|result| result);
            Message::ChatUi(Action::AccountRestored(card, request, result.map(Box::new)))
        })
    }

    fn chat_account_restored(
        &mut self,
        card: CardId,
        request: uuid::Uuid,
        result: Result<account::remote::RestoredHome, String>,
    ) -> Task<Message> {
        let can_resume = !self.chat_retry_blocked(card) && !self.chat_start_pending(card);
        let mut restorable = self
            .chat_ui
            .restorable_accounts
            .get_mut(&card)
            .filter(|offer| offer.request == Some(request));
        if let Some(offer) = &mut restorable {
            offer.request = None;
        }
        let Some(restorable) = restorable.filter(|_| can_resume) else {
            // A late success can have changed the registry. Read its
            // current contents instead of adopting the earlier snapshot.
            return if result.is_ok() {
                self.reload_registry()
            } else {
                Task::none()
            };
        };
        let restored = match result {
            Ok(restored) => restored,
            Err(error) => {
                // The card shows why, in place of the promise that the account
                // could be restored: a draft in place of the conversation it
                // has not started, where sending again asks again.
                if let Some(CardRuntime::Chat(runtime)) = self.cards.get_mut(&card)
                    && runtime.is_draft()
                {
                    runtime.error = Some(format!("{error} Choose another account, or send again."));
                }
                restorable.failure = Some(error);
                return Task::none();
            }
        };
        let restorable = self
            .chat_ui
            .restorable_accounts
            .remove(&card)
            .expect("checked above");
        self.chat_ui.removed_accounts.remove(&card);
        let email = restored
            .registry
            .find(restorable.key)
            .and_then(|account| account.email.as_deref())
            .map(|email| self.account_ui.display_address(email).into_owned());
        self.account_ui.set_registry(restored.registry);
        let Some(CardKind::Chat(source)) = self.card_state(card).map(|state| &state.kind) else {
            return Task::none();
        };
        let session = source.clone();
        let name =
            email.unwrap_or_else(|| format!("The {} account", session.launch.provider.label()));
        let notice = match restored.restored {
            account::registry::Restored::Archived { .. } => format!(
                "{name} was restored and archived, because another account uses the same login."
            ),
            _ => format!("{name} was restored."),
        };
        self.status = Some(TransientNotice::success(notice).with_key(NoticeKey::ChatAttach(card)));
        if self.workspace_holds_chat_start(card) {
            // Restoring account files is independent. A new provider needs a
            // separate explicit Send or Retry once the writer returns.
            if let Some(CardRuntime::Chat(runtime)) = self.cards.get_mut(&card)
                && runtime.is_draft()
            {
                runtime.error = None;
            }
            return Task::none();
        }
        // A draft has no conversation to reopen: the refusal answered its
        // first send, whose message is back in the composer. Sending it again
        // finishes what the reader asked for - if it is still what they
        // asked, on the account that was restored.
        if session.launch.session_id.is_none() {
            let Some(CardRuntime::Chat(runtime)) = self.cards.get_mut(&card) else {
                return Task::none();
            };
            if !runtime.is_draft() {
                return Task::none();
            }
            runtime.error = None;
            if restorable.resend.is_none() || restorable.resend != Resend::of(runtime) {
                return Task::none();
            }
            let target = runtime.target;
            return self.handle_chat_ui(Action::Submit(target, PromptMode::Send));
        }
        let intent = self.chat_retry_intent(card, &session);
        self.start_chat(card, session, intent, None, false)
    }

    fn recover_chat_account(&mut self, card: CardId, id: AccountId) -> Task<Message> {
        self.change_chat_account(card, id, None, None)
    }

    // For an existing Antigravity chat this finds the account a new chat
    // could use. Antigravity cannot move the existing conversation there.
    fn automatic_chat_source(
        &self,
        target: Target,
        mode: PromptMode,
    ) -> Option<(Account, &Runtime)> {
        if mode != PromptMode::Send || self.chat_start_pending(target.card) {
            return None;
        }
        let Some(CardRuntime::Chat(runtime)) = self.cards.get(&target.card) else {
            return None;
        };
        if runtime.target != target
            || runtime.is_draft() && !runtime.choosing()
            || runtime.choosing_attachments()
            || runtime.attachment_inserts.count() > 0
            || runtime.composer.text().trim().is_empty() && runtime.attachments.is_empty()
            || !runtime.automatic_account_enabled()
            || slash_invocation(&runtime.composer.text(), &runtime.snapshot).is_some()
            || resume_invocation(&runtime.composer.text()).is_some()
        {
            return None;
        }
        if !runtime.is_draft()
            && (!runtime.snapshot.ready
                || runtime.snapshot.busy
                || runtime.snapshot.waiting
                || !runtime.snapshot.requests.is_empty()
                || !runtime.snapshot.queued_messages.is_empty()
                || !runtime.commands.is_idle()
                || runtime.turn_under_way()
                || !runtime.followups.is_empty()
                || runtime.disconnected
                || runtime.snapshot.exited)
        {
            return None;
        }
        let id = self.chat_account(
            runtime.session.launch.provider,
            &runtime.session.launch.recipe,
        )?;
        let current = self.known_account(&id)?;
        (runtime.reported_account_limit() || self.routing_account_blocked(&current))
            .then_some((current, runtime))
    }

    fn refresh_alternates_for_limit(&mut self, target: Target) -> Task<Message> {
        let Some(runtime) = self.chat_runtime(target) else {
            return Task::none();
        };
        if !runtime.automatic_account_enabled() || !runtime.reported_account_limit() {
            return Task::none();
        }
        let launch = &runtime.session.launch;
        let Some(current) = self
            .chat_account(launch.provider, &launch.recipe)
            .and_then(|id| self.known_account(&id))
        else {
            return Task::none();
        };
        if self.available_routing_account(&current).is_some() {
            return Task::none();
        }
        self.refresh_routing_accounts(&current).1
    }

    fn automatic_chat_account(
        &self,
        target: Target,
        mode: PromptMode,
    ) -> Option<(Account, Option<u64>, u64)> {
        let (current, runtime) = self.automatic_chat_source(target, mode)?;
        let alternate = self.available_routing_account(&current)?;
        Some((
            alternate,
            (!runtime.is_draft()).then_some(runtime.snapshot.generation),
            runtime.revision,
        ))
    }

    fn wait_for_routing_usage(
        &mut self,
        target: Target,
        mode: PromptMode,
    ) -> Option<Task<Message>> {
        if self.chat_ui.routing_sends.contains_key(&target) {
            return Some(Task::none());
        }
        let (current, runtime) = self.automatic_chat_source(target, mode)?;
        if self.available_routing_account(&current).is_some() {
            return None;
        }
        let mut waiting = RoutingSend {
            receipt: Arc::new(()),
            remaining: BTreeSet::new(),
            confirmed: BTreeSet::new(),
            deadline: Instant::now() + account::probe::ROUTING_TIMEOUT,
            priority_deadline: None,
            source: current.clone(),
            revision: runtime.revision,
            turn_generation: runtime.snapshot.turn_generation,
            launch: runtime.session.launch.clone(),
            settings: SendSettings::shown(runtime),
        };
        let (remaining, refresh) = self.refresh_routing_accounts(&current);
        if remaining.is_empty() {
            return None;
        }
        waiting.remaining = remaining;
        let receipt = waiting.receipt.clone();
        let deadline = waiting.deadline;
        self.chat_ui.routing_sends.insert(target, waiting);
        Some(Task::batch([
            refresh,
            cosmic::task::future(async move {
                tokio::time::sleep_until(deadline.into()).await;
                Message::ChatUi(Action::RoutingUsageTimedOut(target, receipt))
            }),
        ]))
    }

    pub(super) fn routing_probe_finished(&mut self, account: &AccountId) -> Task<Message> {
        if self.chat_ui.routing_sends.is_empty() {
            return Task::none();
        }
        // Account state has been updated, but the timeout can run before
        // RoutingUsageReady. Record which answers made the deadline here.
        let now = Instant::now();
        let available = self
            .known_account(account)
            .is_some_and(|candidate| self.routing_account_available(&candidate));
        Task::batch(
            self.chat_ui
                .routing_sends
                .iter_mut()
                .filter_map(|(target, send)| {
                    send.remaining.remove(account).then(|| {
                        if now < send.deadline && available {
                            send.confirmed.insert(account.clone());
                        }
                        cosmic::task::message(Message::ChatUi(Action::RoutingUsageReady(
                            *target,
                            send.receipt.clone(),
                        )))
                    })
                }),
        )
    }

    fn finish_routing_usage(
        &mut self,
        target: Target,
        receipt: Arc<()>,
        timed_out: bool,
    ) -> Task<Message> {
        let Some(send) = self.chat_ui.routing_sends.get(&target) else {
            return Task::none();
        };
        if !Arc::ptr_eq(&receipt, &send.receipt) {
            return Task::none();
        }
        let now = Instant::now();
        let expired = timed_out || now >= send.deadline;
        let alternate = self.routing_alternate_in_order(
            &send.source,
            &send.remaining,
            expired.then_some(&send.confirmed),
        );
        let source_refilled = self.routing_account_available(&send.source)
            && self
                .chat_runtime(target)
                .is_some_and(|runtime| !runtime.reported_account_limit());
        if !expired && !send.remaining.is_empty() && !source_refilled {
            let Some((_, earlier_pending)) = &alternate else {
                return Task::none();
            };
            if *earlier_pending {
                // The grace is shared across replies. A second healthy
                // reply cannot give an earlier, stalled probe more time.
                if let Some(deadline) = send.priority_deadline {
                    if now < deadline {
                        return Task::none();
                    }
                } else {
                    let deadline = (now + ROUTING_PRIORITY_GRACE).min(send.deadline);
                    self.chat_ui
                        .routing_sends
                        .get_mut(&target)
                        .expect("matching send")
                        .priority_deadline = Some(deadline);
                    return cosmic::task::future(async move {
                        tokio::time::sleep_until(deadline.into()).await;
                        Message::ChatUi(Action::RoutingUsageReady(target, receipt))
                    });
                }
            }
        }
        let timed_out = expired && alternate.is_none() && !source_refilled;
        let send = self
            .chat_ui
            .routing_sends
            .remove(&target)
            .expect("matching send");
        // Only this generation of the visible chat surface can send. A
        // device switch opens another window process with its own target.
        let Some(CardRuntime::Chat(runtime)) = self.cards.get(&target.card) else {
            return Task::none();
        };
        if runtime.target != target
            || runtime.revision != send.revision
            || runtime.snapshot.turn_generation != send.turn_generation
        {
            return Task::none();
        }
        if runtime.chosen_permission_mode() != send.settings.permission_mode.as_deref() {
            return self.decline_send(
                target,
                SendRefusal::PermissionModeChanged,
                "The permission mode changed while checking usage. Review it and send again.",
            );
        }
        let model = runtime.chosen_model();
        if runtime.session.launch != send.launch
            || model.id != send.settings.model.as_deref()
            || model.reasoning != send.settings.reasoning.as_deref()
        {
            return self.decline_send(
                target,
                SendRefusal::StaleComposer,
                "The launch settings changed while checking usage. Review them and send again.",
            );
        }
        if timed_out {
            return self.decline_send(
                target,
                SendRefusal::AccountUnavailable,
                "The usage check timed out. Your message is kept.",
            );
        }
        if self.update_prepared {
            return self.decline_send(
                target,
                SendRefusal::UpdatePrepared,
                "An update is being prepared. Your message is kept; send it again afterwards.",
            );
        }
        if self.modal_is_open() {
            return self.decline_send(target, SendRefusal::DialogOpen, DIALOG_OPEN_REFUSAL);
        }
        let mode = PromptMode::Send;
        if self.chat_submit_blocked(&Action::Submit(target, mode)) || self.refuse_send(target) {
            return Task::none();
        }
        if self.shared_views.reopening.is_some() || self.chat_has_reopening_attachment(target.card)
        {
            return self.decline_send(target, SendRefusal::WorkspaceReopening, WORKSPACE_REFUSAL);
        }
        let Some((_, runtime)) = self
            .automatic_chat_source(target, mode)
            .filter(|(current, _)| *current == send.source)
        else {
            return self.decline_send(
                target,
                SendRefusal::AccountUnavailable,
                if source_refilled {
                    "The original account has usage available again. Your message is kept. Press Send to use that account."
                } else {
                    "The conversation can no longer switch accounts. Your message is kept. Review the account and press Send again."
                },
            );
        };
        let Some((account, _)) = alternate else {
            return self.decline_send(
                target,
                SendRefusal::AccountUnavailable,
                "No other account has confirmed usage available. Your message is kept.",
            );
        };
        let generation = (!runtime.is_draft()).then_some(runtime.snapshot.generation);
        self.send_on_automatic_account(target, account, generation, runtime.revision, mode)
    }

    fn send_on_automatic_account(
        &mut self,
        target: Target,
        account: Account,
        generation: Option<u64>,
        revision: u64,
        mode: PromptMode,
    ) -> Task<Message> {
        if generation.is_none() {
            let held_for_update = self.chat_held_for_update(target);
            if let Some(runtime) = self.chat_card_runtime_mut(target) {
                runtime.update_holds = held_for_update;
            }
            return self.start_chat_draft_for_account(target, Some(account));
        }
        if account.provider == Provider::Antigravity {
            return self.decline_send(
                target,
                SendRefusal::AccountUnavailable,
                ANTIGRAVITY_NEW_CHAT_NOTE,
            );
        }
        // The daemon closes the source before switching. A finished turn can
        // still own a subagent that would make that close unsafe.
        let Some(runtime) = self.chat_card_runtime_mut(target) else {
            return Task::none();
        };
        if let Some(refusal) = account_switch_hold(&runtime.snapshot) {
            return self.decline_send(target, SendRefusal::AccountUnavailable, refusal);
        }
        let send = AutomaticSend {
            revision,
            mode,
            settings: SendSettings::shown(runtime),
            cancel: SwitchCancel::default(),
            cancelled: None,
        };
        self.change_chat_account(target.card, account.id(), generation, Some(send))
    }

    fn new_chat_on_available_account(&mut self, target: Target) -> Task<Message> {
        if (self.pane_is_shared(target.card) || self.draft_start_scope(target.card).is_some())
            && self.workspace_write_held()
        {
            self.say_in_chat(
                target.card,
                "A new conversation can start once the shared workspace is ready. Try again then.",
            );
            return Task::none();
        }
        if !self.chat_provider_available(Provider::Antigravity) {
            return Task::none();
        }
        let Some(CardRuntime::Chat(runtime)) = self.cards.get(&target.card) else {
            return Task::none();
        };
        if runtime.target != target || runtime.composer_note() != Some(ANTIGRAVITY_NEW_CHAT_NOTE) {
            return Task::none();
        }
        let Some((account, Some(_), _)) = self.automatic_chat_account(target, PromptMode::Send)
        else {
            if let Some(runtime) = self.chat_card_runtime_mut(target) {
                runtime.note_attempt(
                    "Another Antigravity account isn’t available for this draft right now. Your message is still here.",
                );
            }
            return Task::none();
        };
        if account.provider != Provider::Antigravity {
            return Task::none();
        }
        let directory = runtime.session.launch.recipe.working_directory.clone();
        let draft = runtime.composer.text();
        let attachments = runtime.attachments.clone();
        let model = (
            runtime.snapshot.selected_model.clone(),
            runtime.snapshot.reasoning.clone(),
        );
        let permission_mode = runtime
            .chosen_permission_mode()
            .map(str::to_owned)
            .or_else(|| {
                match recipe_permission_mode(&runtime.session.launch.recipe, account.provider) {
                    PermissionPreview::Known(mode) => mode,
                    PermissionPreview::ReadConfig => None,
                }
            })
            .unwrap_or_else(|| ANTIGRAVITY_ASK.into());
        if let Some(reason) = self.deleting_worktree_reason(&directory) {
            self.say_in_chat(
                target.card,
                format!("{reason} A new conversation can't start there."),
            );
            return Task::none();
        }
        let mut session = match fresh_chat_session(
            account.provider,
            TerminalId::new(),
            directory,
            &account,
            false,
        ) {
            Ok(session) => session,
            Err(error) => {
                self.say_in_chat(target.card, error);
                return Task::none();
            }
        };
        if !chat::apply_native_permission_mode(
            &mut session.launch.recipe,
            account.provider,
            &permission_mode,
        ) {
            if let Some(runtime) = self.chat_card_runtime_mut(target) {
                runtime.note_attempt(
                    "The permission mode can’t be kept on the other account. Your draft is still here.",
                );
            }
            return Task::none();
        }
        draft_choice::set(&mut session, &model);
        let (card, task) =
            self.insert_chat_card_as(session, Some(target.card), false, None, None, None, false);
        if let Some(CardRuntime::Chat(runtime)) = self.cards.get_mut(&card) {
            runtime.replace_draft(text_editor::Content::with_text(&draft));
            runtime.replace_attachments(attachments);
        }
        self.persist();
        task
    }

    fn change_chat_account(
        &mut self,
        card: CardId,
        id: AccountId,
        generation: Option<u64>,
        submit: Option<AutomaticSend>,
    ) -> Task<Message> {
        if self.chat_retry_blocked(card)
            || (generation.is_none() && !self.chat_ui.removed_accounts.contains(&card))
            || self.chat_start_pending(card)
            || self
                .chat_ui
                .restorable_accounts
                .get(&card)
                .is_some_and(|restorable| restorable.request.is_some())
        {
            return Task::none();
        }
        let Some(CardKind::Chat(source)) = self.card_state(card).map(|state| &state.kind) else {
            return Task::none();
        };
        if source.launch.provider == Provider::Antigravity {
            return Task::none();
        }
        let Some(account) = self
            .known_account(&id)
            .filter(|account| account.provider == source.launch.provider)
        else {
            return Task::none();
        };
        let source = source.clone();
        let mut replacement = source.clone();
        replacement.native_continuity = chat::NativeContinuity::ReconnectOnly;
        replacement.reset_owned_codex_listener();
        replacement.id = TerminalId::new();
        replacement.proof = None;
        replacement.terminal = None;
        if let Err(error) = bind_chat_account(&mut replacement.launch.recipe, &account) {
            self.say_in_chat(
                card,
                format!("Couldn’t move this conversation to that account. {error}"),
            );
            return Task::none();
        }
        if !chat::is_account_recovery(&source, &replacement) {
            self.say_in_chat(
                card,
                "This conversation can’t move to that account while keeping its launch settings.",
            );
            return Task::none();
        }
        // What answered an earlier send, such as a refused switch, no longer
        // describes this attempt, which may take as long to answer.
        if let Some(CardRuntime::Chat(runtime)) = self.cards.get_mut(&card)
            && runtime
                .error
                .as_deref()
                .is_some_and(chat::failure::answers_one_send)
        {
            runtime.error = None;
        }
        let target = self.chat_ui.next_target(card);
        let automatic = generation.zip(submit.as_ref().map(|send| send.cancel.clone()));
        self.chat_ui.phases.insert(
            card,
            Phase::Starting(Box::new(Attempt {
                target,
                intent: chat::Intent::Restore,
                session: replacement.clone(),
                disconnect: None,
                upgrade_committed: false,
                resume_committed: false,
                shared_attachment: None,
                reopening_admission: None,
                recovery: Some(AccountRecovery {
                    source: source.clone(),
                    committed: false,
                    submit,
                }),
            })),
        );
        let sender = self.chat_ui.sender.clone();
        let endpoint = self.card_endpoint(card);
        cosmic::task::future(async move {
            let result = tokio::task::spawn_blocking(move || {
                Self::started_chat(std::panic::catch_unwind(std::panic::AssertUnwindSafe(
                    || {
                        let wake = move |wake| {
                            let _ = sender.try_send((target, wake));
                        };
                        match automatic {
                            Some((generation, cancel)) => ClientHandle::switch_account(
                                endpoint?,
                                source,
                                replacement,
                                generation,
                                cancel,
                                wake,
                            ),
                            None => {
                                ClientHandle::recover_account(endpoint?, source, replacement, wake)
                            }
                        }
                        .map(Arc::new)
                    },
                )))
            })
            .await
            .map_err(|error| chat::StartFailure::retry(error.to_string()))
            .and_then(|result| result);
            Message::ChatUi(Action::Ready(
                target,
                Ready(Arc::new(Mutex::new(Some(result)))),
            ))
        })
    }

    fn automatic_send_after_switch(
        &mut self,
        target: Target,
        send: AutomaticSend,
    ) -> Option<PromptMode> {
        let runtime = self.chat_card_runtime_mut(target)?;
        if runtime.revision != send.revision {
            return None;
        }
        let snapshot = runtime.handle()?.snapshot();
        // The backup can report different effective settings even when
        // account recovery preserved the launch recipe.
        let changed = |shown: Option<String>, current: Option<&str>| {
            shown.is_some_and(|shown| Some(shown.as_str()) != current)
        };
        if changed(
            send.settings.permission_mode,
            snapshot.permission_mode.as_deref(),
        ) {
            runtime.note_attempt(
                "Review the permission mode on the new account, then press Send again.",
            );
        } else if changed(send.settings.model, snapshot.selected_model.as_deref())
            || changed(send.settings.reasoning, snapshot.reasoning.as_deref())
        {
            runtime.note_attempt(
                "Review the model and reasoning effort on the new account, then press Send again.",
            );
        } else {
            return Some(send.mode);
        }
        None
    }

    /// Leaves a conversation whose automatic account switch was never
    /// admitted exactly as it was: still on its own account, with the
    /// message that asked for the switch in its composer. The candidate
    /// never started, so there is nothing to retire and no account to
    /// restore. While still connected, it says why the send did nothing when
    /// the daemon `refused` it; one that lost its connection during the wait
    /// keeps that reason and its own reconnect instead of advice to send
    /// again.
    fn keep_unswitched_conversation(&mut self, card: CardId, refused: Option<&chat::StartFailure>) {
        let Some(CardRuntime::Chat(runtime)) = self.cards.get_mut(&card) else {
            return;
        };
        // Wakes for the original connection go unread while a switch is
        // pending, so what happened to it during the wait is read from the
        // connection itself.
        if let Some(handle) = runtime.handle().cloned() {
            runtime.refresh();
            if !handle.is_connected() {
                runtime.set_disconnected(true);
            }
        }
        if let Some(failure) = refused
            && !runtime.disconnected
            && !runtime.snapshot.exited
        {
            runtime.error = Some(match failure.recovery {
                chat::Recovery::Busy => chat::failure::delivery::ACCOUNT_SWITCH_BUSY.to_owned(),
                chat::Recovery::Unresponsive => {
                    chat::failure::delivery::ACCOUNT_SWITCH_UNANSWERED.to_owned()
                }
                chat::Recovery::NotAdmitted => chat::failure::account_switch_refused(
                    if failure.message == crate::workspace_model::WORKSPACE_WRITER_UNAVAILABLE {
                        SWITCH_WAITED_FOR_WORKSPACE
                    } else {
                        &failure.message
                    },
                ),
                _ => chat::failure::delivery::ACCOUNT_SWITCH_UNREACHED.to_owned(),
            });
        }
        // As a wake read now would have left it.
        let session = runtime.session.clone();
        self.commit_chat_session(card, session);
        self.observe_agent_activity_for_card(card, None);
    }

    /// Whether `card`'s conversation is moving to another account.
    pub(super) fn chat_account_move_pending(&self, card: CardId) -> bool {
        matches!(self.chat_ui.phases.get(&card),
            Some(Phase::Starting(attempt)) if attempt.recovery.is_some())
    }

    /// The person takes back the message whose send is waiting for an
    /// automatic account switch. A switch not yet asked of the daemon ends
    /// here, with the conversation and its draft as they were; one the
    /// daemon was asked for ends with its answer, which either withdraws it
    /// or, if it had already gone ahead, keeps the conversation where it
    /// moved without sending.
    fn cancel_automatic_send(&mut self, card: CardId) -> Task<Message> {
        self.forget_routing_send(card);
        if let Some(CardRuntime::Chat(runtime)) = self.cards.get_mut(&card) {
            runtime.draft_permission.checking_start = None;
        }
        if self
            .chat_ui
            .draft_checkpoints
            .get(&card)
            .is_some_and(|pending| pending.automatic_account)
            && matches!(
                self.chat_ui.phases.get(&card),
                Some(Phase::SavingDraft { .. })
            )
        {
            self.chat_ui.phases.remove(&card);
            self.release_draft_start_capture(card);
            return Task::none();
        }
        if let Some(CardRuntime::Chat(runtime)) = self.cards.get(&card)
            && runtime
                .queued
                .as_ref()
                .is_some_and(|queued| queued.automatic_account)
        {
            return self.cancel_queued(runtime.target);
        }
        let Some(Phase::Starting(attempt)) = self.chat_ui.phases.get_mut(&card) else {
            return Task::none();
        };
        let target = attempt.target;
        let Some(send) = attempt
            .recovery
            .as_mut()
            .and_then(|recovery| recovery.submit.as_mut())
            .filter(|send| send.cancelled.is_none())
        else {
            return Task::none();
        };
        let cancelled = send.cancel.cancel();
        send.cancelled = Some(cancelled);
        tracing::info!(%card, ?cancelled, "the person cancelled a send waiting for an account switch");
        if cancelled != Cancelled::BeforeAsking {
            return Task::none();
        }
        // Nothing was asked, so nothing will answer that matters: the
        // switch's thread finds the cancel before writing its request.
        self.materialize_replica_snapshot();
        self.chat_ui
            .finish(target, |phase| matches!(phase, Phase::Starting(_)));
        self.keep_unswitched_conversation(card, None);
        Task::none()
    }

    fn forget_routing_send(&mut self, card: CardId) {
        self.chat_ui
            .routing_sends
            .retain(|target, _| target.card != card);
    }

    /// Why Enter or Send can't send what this composer holds now, or `None`
    /// when it can go.
    pub(super) fn chat_send_refusal(&self, target: Target) -> Option<(SendRefusal, String)> {
        let runtime = self.chat_runtime(target)?;
        if self.chat_closed_elsewhere(target.card) {
            return Some((
                SendRefusal::PaneClosed,
                stopped::CLOSED_ELSEWHERE_REFUSAL.into(),
            ));
        }
        let provider = runtime.session.launch.provider.label();
        let opening = || {
            if self.chat_awaiting_admission(target.card) {
                Some(SendRefusal::AwaitingAdmission)
            } else if self.chat_start_pending(target.card) {
                Some(SendRefusal::Starting)
            } else {
                None
            }
        };
        if let Some(refusal) = self.chat_transition_refusal(target.card, runtime) {
            return Some(refusal);
        }
        if let Some(note) = self.account_home_refusal(target.card) {
            return Some((SendRefusal::AccountRecoveryRequired, note));
        }
        if runtime.workspace_holds_submission(self.workspace_holds_chat_start(target.card)) {
            let reason = if self.shared_views.reopening.is_some() {
                SendRefusal::WorkspaceReopening
            } else {
                SendRefusal::WaitingForWorkspace
            };
            return Some((reason, WORKSPACE_REFUSAL.into()));
        }
        runtime
            .send_refusal(self.chat_offers_fresh_conversation(target.card))
            .or_else(|| {
                opening().map(|reason| {
                    (
                        reason,
                        format!(
                            "{provider} is still starting. Try sending in a moment; your message is kept."
                        ),
                    )
                })
            })
    }

    /// What Enter or Send says while a removed Antigravity account holds a
    /// conversation back, naming what its pane shows for it (see
    /// `account_recovery_controls`). A blocked start says its own reason.
    fn account_home_refusal(&self, card: CardId) -> Option<String> {
        if !self.antigravity_account_recovery_required(card) || self.chat_retry_blocked(card) {
            return None;
        }
        Some(self.account_home_recovery_note(card))
    }

    fn account_home_recovery_note(&self, card: CardId) -> String {
        let home = self.antigravity_recovery_home(card);
        let restorable = self
            .chat_ui
            .restorable_accounts
            .get(&card)
            .filter(|restorable| home.is_none() || restorable.failure.is_none());
        match restorable {
            Some(restorable) if restorable.request.is_some() => {
                "The account's sign-in is being checked. Try sending in a moment; your message is kept."
                    .into()
            }
            Some(_) => stopped::kept_until(RESTORE_ACCOUNT),
            None => stopped::kept_until(RELINK_HOME),
        }
    }

    /// The chat runtime `target` names, on screen or parked.
    fn chat_runtime(&self, target: Target) -> Option<&Runtime> {
        match self.cards.get(&target.card) {
            Some(CardRuntime::Chat(runtime)) if runtime.target == target => Some(runtime),
            _ => self
                .chat_ui
                .parked
                .get(&target.card)
                .filter(|runtime| runtime.target == target)
                .map(Box::as_ref),
        }
    }

    /// What Enter or Send would say instead of sending the composer's draft
    /// now, in the order `handle_chat_action` asks: a `/btw` draft says why
    /// it can't be asked, once the conversation can take anything here.
    pub(super) fn composer_send_refusal(&self, target: Target) -> Option<String> {
        let runtime = self.chat_runtime(target)?;
        let opening = self.chat_closed_elsewhere(target.card)
            || self.chat_awaiting_admission(target.card)
            || self.chat_start_pending(target.card);
        if !opening && runtime.choosing_attachments() {
            return Some(CHOOSING_REFUSAL.into());
        }
        // Only a draft that starts with a command can be one; the rest is
        // left unread.
        let command = runtime
            .composer
            .lines()
            .find(|line| !line.text.trim().is_empty())
            .is_some_and(|line| {
                line.text
                    .trim_start()
                    .starts_with(completion::COMMAND_SIGIL)
            });
        if !opening && command {
            let draft = runtime.composer.text();
            if let Some(question) = side_question::invocation(&draft) {
                return runtime.side_question_refusal(
                    question,
                    self.chat_offers_fresh_conversation(target.card),
                );
            }
        }
        self.chat_send_refusal(target).map(|(_, note)| note)
    }

    /// Whether this composer's draft can't be sent now. Where it holds one,
    /// the composer says why, where Enter or Send was pressed; an empty one
    /// has nothing to explain, so the refusal is only recorded.
    fn refuse_send(&mut self, target: Target) -> bool {
        let Some((reason, note)) = self.chat_send_refusal(target) else {
            return false;
        };
        if self
            .chat_runtime(target)
            .is_some_and(Runtime::composer_has_draft)
        {
            let _ = self.decline_send(target, reason, note);
        } else {
            reason.record(target.card, target.generation);
        }
        true
    }

    /// The Antigravity home refused at start still needs to be linked before
    /// retrying this launch.
    pub(super) fn antigravity_recovery_home(&self, card: CardId) -> Option<&str> {
        if !self.chat_ui.removed_accounts.contains(&card) {
            return None;
        }
        let CardKind::Chat(source) = &self.card_state(card)?.kind else {
            return None;
        };
        if source.launch.provider != Provider::Antigravity
            || (source.launch.session_id.is_none() && !source.is_unstarted())
        {
            return None;
        }
        if self.chat_account_is_listed(Provider::Antigravity, &source.launch.recipe) {
            return None;
        }
        chat_account_home(source)
    }

    fn antigravity_account_recovery_required(&self, card: CardId) -> bool {
        self.antigravity_recovery_home(card).is_some()
            || self
                .chat_ui
                .restorable_accounts
                .get(&card)
                .is_some_and(|offer| {
                    offer.provider == Provider::Antigravity && offer.request.is_some()
                })
    }

    pub(super) fn account_recovery_controls(&self, card: CardId) -> Option<Element<'_, Message>> {
        if self.chat_retry_blocked(card) || !self.chat_ui.removed_accounts.contains(&card) {
            return None;
        }
        let Some(CardKind::Chat(source)) = self.card_state(card).map(|state| &state.kind) else {
            return None;
        };
        let pending = self.chat_start_pending(card);
        let restorable = self.chat_ui.restorable_accounts.get(&card);
        let antigravity = source.launch.provider == Provider::Antigravity;
        let home = self.antigravity_recovery_home(card);
        let draft = source.is_unstarted();
        if source.launch.session_id.is_none()
            && !(draft && antigravity && (home.is_some() || restorable.is_some()))
        {
            return None;
        }
        if antigravity && home.is_none() && restorable.is_none() {
            // The account is listed again. Retry starts this same chat.
            return None;
        }
        let restoring = restorable.map(|restorable| restorable.request.is_some());
        // Choosing another account while the conversation's own is being
        // restored would start it twice.
        let busy = pending || restoring == Some(true);
        let mut content: Vec<Element<'_, Message>> = Vec::new();
        if let Some(restorable) =
            restorable.filter(|restorable| home.is_none() || restorable.failure.is_none())
        {
            // The conversation's own account is the one that holds its
            // history, so getting it back comes before moving elsewhere.
            content.push(
                design::caption(match (&restorable.failure, restorable.request.is_some()) {
                    (_, true) => "Checking the account's sign-in…".into(),
                    (Some(failure), false) => failure.clone(),
                    (None, false) => {
                        "Restore the account to continue this conversation where its history is."
                            .to_owned()
                    }
                })
                .into(),
            );
            // Once a restore has failed, asking again is one way forward
            // among the other accounts, not the obvious next step.
            let restore = Message::ChatUi(Action::RestoreAccount(card));
            content.push(if restorable.failure.is_some() {
                crate::ui_controls::button::secondary("Try again")
                    .on_press_maybe((!busy).then_some(restore))
                    .into()
            } else {
                crate::ui_controls::button::primary(RESTORE_ACCOUNT)
                    .on_press_maybe((!busy).then_some(restore))
                    .into()
            });
        }
        if antigravity {
            if content.is_empty() {
                let home = home?;
                content.extend([
                    design::caption(if draft {
                        RELINK_DRAFT_NOTE
                    } else {
                        "Relink the original account home, then retry this conversation."
                    })
                    .into(),
                    widget::selectable_text(self.account_ui.display_home_path(home))
                        .wrapping(iced::widget::text::Wrapping::WordOrGlyph)
                        .into(),
                    crate::ui_controls::button::primary(RELINK_HOME)
                        .on_press_maybe((!pending).then(|| {
                            Message::AccountUi(account_ui::Action::RelinkAntigravityHome(
                                home.to_owned(),
                            ))
                        }))
                        .into(),
                ]);
            }
        } else {
            let choices = self
                .chat_accounts(source.launch.provider, &source.launch.recipe)
                .into_iter()
                .flat_map(|accounts| accounts.choices)
                .filter(|choice| !choice.selected)
                .collect::<Vec<_>>();
            let waiting_for_workspace = self.workspace_holds_chat_start(card);
            content.push(
                design::caption(if pending {
                    "Checking the saved conversation on the selected account…"
                } else if waiting_for_workspace && !choices.is_empty() {
                    WAITING_FOR_WORKSPACE
                } else if restoring.is_some() {
                    "Or continue on another account. The conversation's identity stays unchanged until the provider confirms it."
                } else {
                    "Continue this saved conversation on another account. Its identity stays unchanged until the provider confirms it."
                })
                .into(),
            );
            if choices.is_empty() && !pending && restoring.is_none() {
                content.push(
                    design::caption("Add or sign in to another account in Accounts to continue.")
                        .into(),
                );
            }
            for choice in choices.into_iter().filter(|_| !waiting_for_workspace) {
                content.push(
                    crate::ui_controls::button::secondary(format!(
                        "{}{}",
                        choice.label,
                        if choice.detail.is_empty() {
                            String::new()
                        } else {
                            format!(" · {}", choice.detail)
                        }
                    ))
                    .on_press_maybe((!busy).then_some(Message::ChatUi(Action::RecoverAccount(
                        card,
                        choice.id.clone(),
                    ))))
                    .into(),
                );
            }
            content.push(
                crate::ui_controls::button::secondary("Open Accounts")
                    .on_press(Message::AccountUi(account_ui::Action::OpenPane))
                    .into(),
            );
        }
        Some(
            widget::container(crate::interaction::overflow_fade_y(
                widget::scrollable(
                    widget::column::with_children(content)
                        .spacing(6)
                        .padding(space::S),
                )
                .height(Length::Shrink),
                design::base,
            ))
            .max_height(180)
            .into(),
        )
    }

    fn load_draft_details(&mut self, target: Target) -> Task<Message> {
        Task::batch([
            self.load_draft_permission(target),
            self.load_draft_skills(target),
        ])
    }

    fn load_draft_permission(&mut self, target: Target) -> Task<Message> {
        self.read_draft_permission(target, false)
    }

    fn read_draft_permission(&mut self, target: Target, refresh: bool) -> Task<Message> {
        let Some(runtime) = self
            .chat_card_runtime_mut(target)
            .filter(|runtime| runtime.is_draft())
        else {
            return Task::none();
        };
        let provider = runtime.session.launch.provider;
        let recipe = &runtime.session.launch.recipe;
        let device = crate::device::is_remote();
        let inherited = matches!(provider, Provider::Claude | Provider::Codex)
            .then(|| recipe.environment.get(REMEMBERED_DRAFT_PERMISSION))
            .flatten()
            .cloned();
        let preview = &mut runtime.draft_permission;
        let same_recipe = preview.matches(provider, recipe);
        if same_recipe && (!refresh || preview.pending.is_some()) {
            // A model choice can replace the draft snapshot without changing its recipe.
            Arc::make_mut(&mut runtime.snapshot)
                .permission_mode
                .clone_from(&preview.mode);
            return Task::none();
        }
        match recipe_permission_mode(recipe, provider) {
            PermissionPreview::Known(mode) if inherited.is_none() => {
                Arc::make_mut(&mut runtime.snapshot)
                    .permission_mode
                    .clone_from(&mode);
                preview.select(provider, recipe, mode);
                return Task::none();
            }
            _ if !same_recipe => {
                let mode = unresolved_draft_permission(provider);
                Arc::make_mut(&mut runtime.snapshot)
                    .permission_mode
                    .clone_from(&mode);
                preview.select(provider, recipe, mode);
            }
            _ => {}
        }
        static NEXT_READ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        let read = NEXT_READ.fetch_add(1, Ordering::Relaxed);
        preview.pending = Some(read);
        let mut launch = runtime.session.launch.clone();
        if inherited.is_some() {
            clear_draft_permission_override(&mut launch.recipe, provider);
        }
        let recipe = launch.recipe.clone();
        let remote = provider == Provider::Antigravity && device;
        let account = if remote {
            self.chat_account(provider, &recipe)
        } else {
            None
        };
        cosmic::task::future(async move {
            let mode = tokio::task::spawn_blocking(move || {
                if let Some(inherited) = inherited {
                    if device {
                        return match cagents_conversation_history::remote::remembered_draft_permission(
                            launch,
                            inherited,
                        ) {
                            Ok(resolution) => DraftPermissionReading::Device(resolution),
                            Err(error) => {
                                tracing::warn!(%error, "the device's remembered draft permission could not be checked");
                                DraftPermissionReading::Preview(None)
                            }
                        };
                    }
                    let resolved =
                        resolve_local_draft_permission(&launch.recipe, provider, &inherited);
                    return DraftPermissionReading::Device(
                        cagents_conversation_history::wire::DraftPermissionResolution {
                            mode: resolved.mode,
                            apply_remembered: resolved.apply_remembered,
                        },
                    );
                }
                if device && matches!(provider, Provider::Claude | Provider::Codex) {
                    // The provider's configuration is the device's, which its
                    // daemon reads. A device that can't say shows no mode
                    // rather than one it may not start in.
                    return cagents_conversation_history::remote::draft_permission(launch)
                        .unwrap_or_else(|error| {
                            tracing::warn!(%error, "the device's draft permission mode could not be read");
                            None
                        })
                        .into();
                }
                if remote {
                    use crate::device_service::{Operation, request};
                    let mode = account
                        .and_then(|account| {
                            request(Operation::AccountsRead)
                                .ok()
                                .map(|reply| device_antigravity_draft_mode(&account, reply))
                        })
                        .unwrap_or(ANTIGRAVITY_ASK);
                    return Some(mode.into()).into();
                }
                draft_permission_mode(&recipe, provider).into()
            })
            .await
            .unwrap_or_else(|_| unresolved_draft_permission(provider).into());
            action(Action::DraftPermissionResolved(target, read, mode))
        })
    }

    fn refresh_draft_permissions(&mut self) -> Task<Message> {
        let targets: Vec<_> = self
            .cards
            .values()
            .filter_map(|card| match card {
                CardRuntime::Chat(runtime)
                    if runtime.visible.load(Ordering::Relaxed)
                        && runtime.inherits_antigravity_permissions()
                        && !self.chat_start_pending(runtime.target.card) =>
                {
                    Some(runtime.target)
                }
                _ => None,
            })
            .collect();
        Task::batch(
            targets
                .into_iter()
                .map(|target| self.read_draft_permission(target, true)),
        )
    }

    /// Read authored skills on the blocking pool. No daemon or provider is
    /// involved, and a late result cannot replace a different account's list
    /// or the authoritative catalog of a conversation that has started.
    fn load_draft_skills(&mut self, target: Target) -> Task<Message> {
        let Some(runtime) = self.chat_card_runtime_mut(target) else {
            return Task::none();
        };
        if !runtime.is_draft() {
            return Task::none();
        }
        let launch = runtime.session.launch.clone();
        cosmic::task::future(async move {
            let source = launch.clone();
            let skills = tokio::task::spawn_blocking(move || {
                if crate::device::is_remote() {
                    match crate::device_service::request(crate::device_service::Operation::Skills {
                        launch: source,
                    }) {
                        Ok(crate::device_service::Reply::Skills(skills)) => Some(skills),
                        // An unanswered request says nothing of the device's
                        // skills: the list keeps those it has, and the next
                        // change to the draft asks again.
                        Ok(_) => {
                            tracing::warn!(
                                "a device answered a skills request with something else"
                            );
                            None
                        }
                        Err(error) => {
                            tracing::warn!(%error, "the device's skills could not be read");
                            None
                        }
                    }
                } else {
                    Some(chat::skills::discover(&source))
                }
            })
            .await
            .ok()
            .flatten();
            Message::ChatUi(Action::DraftSkills(target, launch, skills))
        })
    }

    /// Brings the models every draft offers up to date with the catalog.
    pub(super) fn refresh_chat_drafts(&mut self) {
        let catalogs = &self.account_ui;
        let checkpoints = &self.chat_ui.draft_checkpoints;
        for card in self.cards.values_mut() {
            let CardRuntime::Chat(runtime) = card else {
                continue;
            };
            if !runtime.is_draft() {
                continue;
            }
            let provider = runtime.session.launch.provider;
            let Some(catalog) = catalogs.catalog_observation(provider) else {
                continue;
            };
            let current = (
                runtime.snapshot.selected_model.as_deref(),
                runtime.snapshot.reasoning.as_deref(),
            );
            // A submitted draft already captured what it will send. New
            // catalog metadata can arrive while its identity saves.
            let available = match current {
                (Some(model), reasoning)
                    if !runtime.draft_model_chosen
                        && runtime.queued.is_none()
                        && !checkpoints.contains_key(&runtime.target.card) =>
                {
                    supported_draft_preference(provider, Some(catalog), model, reasoning)
                }
                _ => current,
            };
            if available != current {
                let (model, reasoning) = (
                    available.0.map(str::to_owned),
                    available.1.map(str::to_owned),
                );
                let snapshot = Arc::make_mut(&mut runtime.snapshot);
                snapshot.selected_model = model;
                snapshot.reasoning = reasoning;
            }
            if runtime.snapshot.models != catalog.models {
                Arc::make_mut(&mut runtime.snapshot)
                    .models
                    .clone_from(&catalog.models);
            }
        }
    }

    /// Shows and launches in draft `card` the launch options another window
    /// chose for it, which the shared view brought here.
    ///
    /// The shared pane keeps the draft's conversation, so its runtime stays
    /// attached, but the runtime still holds the options this window had: it
    /// would show them, start the conversation on them, and build any later
    /// choice of its own from them, dropping the other window's. A draft
    /// already sending its first message keeps the launch it is sending.
    pub(super) fn adopt_shared_draft_session(
        &mut self,
        card: CardId,
        session: &chat::Session,
    ) -> Task<Message> {
        // A conversation another window started is not a launch option; it
        // is attached, or recovered, as the conversation it is. An operation
        // already under way on the card keeps the launch it began with.
        if !session.is_unstarted() || self.chat_start_pending(card) {
            return Task::none();
        }
        let Some(CardRuntime::Chat(runtime)) = self.cards.get(&card) else {
            return Task::none();
        };
        if !runtime.choosing() || runtime.session.id != session.id || runtime.session == *session {
            return Task::none();
        }
        let provider = session.launch.provider;
        let moved = runtime.session.launch.provider != provider;
        let fresh = moved.then(|| self.chat_draft_snapshot(provider));
        let Some(CardRuntime::Chat(runtime)) = self.cards.get_mut(&card) else {
            return Task::none();
        };
        let previous = std::mem::replace(&mut runtime.session, session.clone());
        let account_changed = moved || chat_account_home(&previous) != chat_account_home(session);
        if (provider == Provider::Antigravity
            || previous.launch.provider == Provider::Antigravity
            || runtime.inherits_remembered_draft_permission()
            || (matches!(previous.launch.provider, Provider::Claude | Provider::Codex)
                && previous
                    .launch
                    .recipe
                    .environment
                    .contains_key(REMEMBERED_DRAFT_PERMISSION)))
            && previous.launch.recipe != session.launch.recipe
        {
            runtime.cancel_deferred_send();
        }
        // Which skills exist depends on the provider's home and directory, so
        // a list found for others is wrong until discovery answers again.
        let rehomed = moved
            || previous.launch.recipe.environment != session.launch.recipe.environment
            || previous.launch.recipe.working_directory != session.launch.recipe.working_directory;
        if let Some(fresh) = fresh {
            // Pickers listed the earlier provider's choices, and this window
            // picked none of the new provider's.
            runtime.draft_model_chosen = false;
            runtime.model_picker = None;
            runtime.close_account_picker();
            runtime.permission_picker = false;
            runtime.snapshot = Arc::new(fresh);
        } else if rehomed {
            Arc::make_mut(&mut runtime.snapshot).skills.clear();
        }
        // The model and effort another window chose for the draft. A draft
        // no window chose them for keeps following this window's preference.
        if let Some((model, reasoning)) = draft_choice::get(session) {
            if runtime.snapshot.selected_model != model || runtime.snapshot.reasoning != reasoning {
                runtime.model_picker = None;
                // The note and refusal answered the previous choice.
                runtime.drop_attempt_note();
                runtime.release_start_block();
                let snapshot = Arc::make_mut(&mut runtime.snapshot);
                snapshot.selected_model = model;
                snapshot.reasoning = reasoning;
            }
            runtime.draft_model_chosen = true;
        }
        if rehomed {
            // A failed start's reason belongs to the account it failed on,
            // and the composer's note to the launch that refused it.
            runtime.error = None;
            runtime.drop_attempt_note();
            runtime.completion.restart(true);
        }
        let target = runtime.target;
        if account_changed {
            self.clear_chat_account_recovery(card);
        }
        if rehomed {
            self.load_draft_details(target)
        } else {
            // The skills still match this provider's home and directory.
            self.load_draft_permission(target)
        }
    }

    /// Takes the draft out of `card` when another window has started the
    /// conversation it shows, under the draft's identity or the new one a
    /// first send saves, so the card can attach to it.
    ///
    /// The draft runtime cannot attach in place: its start attempt would be
    /// taken for this window's own first send, and a failure would retire the
    /// other window's running conversation. A window with a start of its own
    /// under way keeps it, whatever the shared view says. So does a file choice
    /// or paste under way, whose result the draft runtime has to receive;
    /// `adopt_stored_draft_session` catches the card up once each has ended.
    pub(super) fn release_draft_started_elsewhere(
        &mut self,
        card: CardId,
        session: &chat::Session,
    ) -> bool {
        if session.is_unstarted() || self.chat_start_pending(card) {
            return false;
        }
        let draft_of_session = matches!(
            self.cards.get(&card),
            Some(CardRuntime::Chat(runtime))
                if runtime.is_draft()
                    && runtime.session.is_unstarted()
                    && !runtime.choosing_attachments()
                    && runtime.attachment_inserts.count() == 0
        );
        if !draft_of_session {
            return false;
        }
        // A first message whose start was given up is unsent writing again.
        let mut declined = false;
        if let Some(CardRuntime::Chat(runtime)) = self.cards.get_mut(&card) {
            runtime.unqueue();
            declined = runtime.declined_started;
        }
        // Attaching replaces the composer a turned away Send's reason is
        // beside, and lets its message be sent after all.
        if declined {
            self.status = Some(TransientNotice::warning(
                "Another window already started this conversation. Your message is kept in its composer and was not sent.",
            ));
        }
        self.carry_unsent_chat_to_shared(card, session);
        self.clear_chat_account_recovery(card);
        self.cards.remove(&card);
        self.lifecycle.remove(card);
        self.shared_views.attached.insert(card);
        self.chat_ui.peer_started.insert(card, session.id);
        true
    }

    /// Takes down what `card` attached to when the window that started its
    /// conversation has given the start up, so the card can show the draft
    /// that window is back on. The attachment is dropped, not retired: the
    /// conversation is the other window's to end.
    pub(super) fn release_chat_returned_to_draft(
        &mut self,
        card: CardId,
        session: &chat::Session,
    ) -> bool {
        if !session.is_unstarted()
            || self.chat_ui.peer_started.get(&card) != Some(&session.id)
            || self.chat_is_draft(card)
        {
            return false;
        }
        self.chat_ui.phases.remove(&card);
        self.carry_unsent_chat(card, false);
        self.chat_ui.peer_started.remove(&card);
        self.cards.remove(&card);
        self.lifecycle.remove(card);
        self.resolve_notice(NoticeKey::ChatAttach(card));
        self.observe_agent_activity_for_card(card, None);
        true
    }

    pub(super) fn forget_peer_started(&mut self, card: CardId) {
        self.chat_ui.peer_started.remove(&card);
    }

    /// Whether draft `card` is choosing or loading files, whose result its
    /// draft runtime has to receive before the card can follow a
    /// conversation another window started from it.
    pub(super) fn chat_draft_inserting(&self, card: CardId) -> bool {
        !self.chat_start_pending(card)
            && matches!(self.cards.get(&card), Some(CardRuntime::Chat(runtime))
                if runtime.is_draft()
                    && runtime.session.is_unstarted()
                    && (runtime.choosing_attachments() || runtime.attachment_inserts.count() != 0))
    }

    /// The conversation this window's own first send from draft `card` has
    /// already queued for storage, while that send is still saving.
    pub(super) fn draft_start_candidate(&self, card: CardId) -> Option<&chat::Session> {
        self.chat_ui
            .draft_checkpoints
            .get(&card)
            .map(|pending| &pending.candidate)
    }

    pub(super) fn shared_first_send_source(&self, card: &CardState) -> Option<&CardKind> {
        if let Some(rollback) = self.chat_ui.first_send_rollbacks.get(&card.id)
            && matches!(&card.kind, CardKind::Chat(session) if session.id == rollback.draft.id)
        {
            return Some(&rollback.shared_source);
        }
        let (CardKind::Chat(saved), Some(CardRuntime::Chat(runtime))) =
            (&card.kind, self.cards.get(&card.id))
        else {
            return None;
        };
        let queued = runtime
            .queued
            .as_ref()
            .filter(|queued| saved == &queued.draft)?;
        queued.shared_source.as_ref()
    }

    pub(super) fn first_send_rollback_covers(&self, card: CardId, session: &chat::Session) -> bool {
        self.chat_ui.first_send_rollbacks.get(&card).is_some_and(|rollback| {
            rollback.owns(session)
                || (session.is_unstarted()
                    && matches!(&rollback.shared_source, CardKind::Chat(source) if source.id == session.id))
        })
    }

    pub(in crate::app) fn chat_is_draft(&self, card: CardId) -> bool {
        matches!(self.cards.get(&card), Some(CardRuntime::Chat(runtime)) if runtime.is_draft())
    }

    /// Catches draft `card` up, once it can choose again, with what another
    /// window did while it could not: launch options chosen, or the
    /// conversation started, while its file chooser was open, a paste was
    /// under way or its first message was on the way.
    fn adopt_stored_draft_session(&mut self, card: CardId) -> Task<Message> {
        let Some(CardKind::Chat(session)) = self.card_state(card).map(|state| state.kind.clone())
        else {
            return Task::none();
        };
        if !session.is_unstarted() {
            return self.attach_draft_started_elsewhere(card, &session);
        }
        self.adopt_shared_draft_session(card, &session)
    }

    pub(super) fn chat_scroll_key(&mut self, event: &keyboard::Event) -> Option<Task<Message>> {
        let keyboard::Event::KeyPressed {
            key: keyboard::Key::Named(key),
            modifiers,
            ..
        } = event
        else {
            return None;
        };
        if modifiers.alt() || modifiers.shift() || modifiers.logo() {
            return None;
        }
        let card = self.workspace.focused()?;
        if self.pane_content_inputs_blocked(card) {
            return None;
        }
        let Some(CardRuntime::Chat(runtime)) = self.cards.get_mut(&card) else {
            return None;
        };
        // An image viewer covers the transcript: it would scroll unseen.
        if runtime.image_viewer.is_some() {
            return None;
        }
        use keyboard::key::Named;
        let id = card_control_id(card, "chat-transcript");
        let task = match key {
            Named::PageUp | Named::PageDown if !modifiers.control() => {
                iced::widget::scrollable::scroll_by(
                    id,
                    iced::widget::scrollable::AbsoluteOffset {
                        x: 0.0,
                        y: runtime.active_scroll().page_height()
                            * if *key == Named::PageUp { 1.0 } else { -1.0 },
                    },
                )
            }
            // End of a window that is not the conversation's newest is not
            // the end: it is the newest history the reader wants.
            Named::End if runtime.selected_subagent.is_none() && runtime.snapshot.has_later => {
                let target = runtime.target;
                return Some(self.handle_chat_action(Action::Latest(target)));
            }
            Named::Home | Named::End => {
                if *key == Named::End && runtime.selected_subagent.is_none() {
                    runtime.deferred_hold = false;
                }
                let edge = if *key == Named::Home {
                    scroll::Edge::Start
                } else {
                    scroll::Edge::End
                };
                runtime.find_navigation.cancel();
                runtime
                    .scroll_memory
                    .request_edge(runtime.selected_subagent.as_deref(), edge);
                let snap = scroll::snap_to_edge(
                    runtime.target,
                    edge,
                    runtime.find_navigation.guard(),
                    runtime.find_navigation.document_epoch(),
                )
                .map(cosmic::Action::App);
                // The conversation's start is outside the window: move the
                // window there, and the reader to its first item.
                if edge == scroll::Edge::Start
                    && runtime.selected_subagent.is_none()
                    && runtime.snapshot.history.earlier() > 0
                {
                    let target = runtime.target;
                    let start = runtime.history_start();
                    return Some(Task::batch([snap, self.follow_into_history(target, start)]));
                }
                return Some(snap);
            }
            _ => return None,
        };
        runtime.find_navigation.cancel();
        Some(task.map(cosmic::Action::App))
    }

    pub(super) fn new_native_thread(&mut self) -> Task<Message> {
        self.new_native_chat(self.preferred_chat_provider(), None)
    }

    /// Row actions preserve their selected directory even if a focused shell
    /// last reported a different cwd. Provider/account choices use the newly
    /// selected workspace, through the ordinary configured draft constructor.
    pub(super) fn new_native_thread_at(&mut self, directory: PathBuf) -> Task<Message> {
        self.new_native_chat(self.preferred_chat_provider(), Some(directory))
    }

    fn preferred_chat_provider(&self) -> Provider {
        self.available_chat_provider().unwrap_or(Provider::Codex)
    }

    /// The provider a new conversation starts on: the focused or latest open
    /// conversation's, else Codex, else the first other provider with native
    /// chat. Each must be turned on, and not known to lack its CLI where this
    /// window's conversations run, as Accounts reports: a device window
    /// skips a provider its device doesn't have. `None` when none qualifies.
    pub(super) fn available_chat_provider(&self) -> Option<Provider> {
        let available = |provider| self.chat_provider_available(provider);
        self.workspace
            .focused()
            .and_then(|card| self.card_state(card))
            .into_iter()
            .chain(
                self.durable
                    .cards
                    .iter()
                    .rev()
                    .filter(|card| card.existence.is_open()),
            )
            .find_map(|card| match &card.kind {
                CardKind::Chat(session) if available(session.launch.provider) => {
                    Some(session.launch.provider)
                }
                _ => None,
            })
            .or_else(|| self.default_chat_provider())
    }

    /// Whether `provider` is turned on and not known to lack its CLI where
    /// this window's conversations run.
    fn chat_provider_available(&self, provider: Provider) -> bool {
        self.account_ui.uses(provider) && !self.account_ui.cli_missing(provider)
    }

    /// The provider a new conversation starts on when no open conversation
    /// names one: Codex, else the first other available provider with native
    /// chat. It depends only on Accounts, so every window of a device agrees.
    fn default_chat_provider(&self) -> Option<Provider> {
        std::iter::once(Provider::Codex)
            .chain(crate::account::Account::REPORTED)
            .find(|provider| provider.has_native_chat() && self.chat_provider_available(*provider))
    }

    /// Moves untouched private drafts off providers Accounts now finds missing.
    /// Shared drafts keep their provider because another window may have
    /// unsent work. Their composers offer a model change instead (#4507).
    pub(super) fn move_drafts_off_missing_providers(&mut self) -> Task<Message> {
        let drafts = self
            .cards
            .iter()
            .filter_map(|(card, runtime)| match runtime {
                CardRuntime::Chat(runtime) if runtime.is_draft() => Some(*card),
                _ => None,
            })
            .collect::<Vec<_>>();
        Task::batch(
            drafts
                .into_iter()
                .map(|card| self.move_draft_off_missing_provider(card)),
        )
    }

    /// Moves a private draft whose CLI is missing if the window can establish
    /// that it has no text, attachments, explicit options, or pending start.
    fn move_draft_off_missing_provider(&mut self, card: CardId) -> Task<Message> {
        let Some(CardRuntime::Chat(runtime)) = self.cards.get(&card) else {
            return Task::none();
        };
        let provider = runtime.session.launch.provider;
        if !runtime.is_draft()
            || draft_choice::get(&runtime.session).is_some()
            || !self.account_ui.cli_missing(provider)
            || !self.chat_is_unused(card)
            || self.pane_is_shared(card)
        {
            return Task::none();
        }
        match self.default_chat_provider() {
            Some(replacement) if replacement != provider => {
                self.move_untouched_draft(card, replacement)
            }
            _ => Task::none(),
        }
    }

    /// What a draft's composer says while its provider isn't installed where
    /// this window's conversations run, before anything is sent. It follows
    /// Accounts rather than being stored, so typing doesn't put it away and
    /// it goes once the provider is found or another is chosen.
    pub(super) fn draft_provider_note(&self, card: CardId) -> Option<String> {
        let Some(CardRuntime::Chat(runtime)) = self.cards.get(&card) else {
            return None;
        };
        let provider = runtime.session.launch.provider;
        // A failed start's error already says so, above the composer.
        (runtime.is_draft()
            && runtime.error.is_none()
            && !self.chat_start_pending(card)
            && self.account_ui.cli_missing(provider))
        .then(|| self.missing_provider_note(provider, true, false))
    }

    /// Points the untouched draft `card` at `provider`'s default, as a new
    /// draft of it would start, leaving no model picked for it.
    fn move_untouched_draft(&mut self, card: CardId, provider: Provider) -> Task<Message> {
        let Some(CardRuntime::Chat(runtime)) = self.cards.get(&card) else {
            return Task::none();
        };
        let id = runtime.session.id;
        let directory = runtime.session.launch.recipe.working_directory.clone();
        let account = self.default_account_for_directory(provider, &directory);
        let automatic = self.automatic_accounts_for_directory(provider, &directory);
        let mut session = match fresh_chat_session(provider, id, directory, &account, automatic) {
            Ok(session) => session,
            Err(error) => {
                tracing::debug!(%card, %error, "kept a draft on a missing provider");
                return Task::none();
            }
        };
        self.start_in_remembered_permission_mode(&mut session);
        let snapshot = self.chat_draft_snapshot(provider);
        let Some(CardRuntime::Chat(runtime)) = self.cards.get_mut(&card) else {
            return Task::none();
        };
        tracing::info!(
            %card,
            from = runtime.session.launch.provider.label(),
            to = provider.label(),
            "moved an untouched draft off a provider that isn't installed"
        );
        runtime.snapshot = Arc::new(snapshot);
        runtime.session = session.clone();
        runtime.model_picker = None;
        runtime.close_account_picker();
        runtime.permission_picker = false;
        runtime.error = None;
        runtime.drop_attempt_note();
        runtime.release_start_block();
        runtime.completion.restart(true);
        let target = runtime.target;
        self.clear_chat_account_recovery(card);
        self.replace_chat_conversation(card, session);
        Task::batch([self.load_draft_details(target), self.save_snapshot_soon()])
    }

    /// What the start page says when no provider can start a conversation:
    /// each one is turned off or, as Accounts found, missing on this
    /// window's device.
    pub(super) fn no_chat_provider_note(&self) -> Option<String> {
        if self.available_chat_provider().is_some() {
            return None;
        }
        if !Provider::ALL
            .into_iter()
            .any(|provider| provider.has_native_chat() && self.account_ui.uses(provider))
        {
            return Some(
                "Every agent is turned off. Turn one on in Settings to start a conversation."
                    .into(),
            );
        }
        Some(format!(
            "No agent you use is installed on {}. Install one there, such as Claude Code or Codex, then open Accounts to check again.",
            conversation_place()
        ))
    }

    /// A start the daemon refused because its provider isn't installed, in
    /// the reader's words: the device it is missing on, and for a draft the
    /// provider the model menu can start instead. Where Accounts found the
    /// CLI, the daemon's report follows, since it names what differs: the
    /// PATH agents start with.
    fn explain_missing_provider(
        &self,
        card: CardId,
        mut failure: chat::StartFailure,
    ) -> chat::StartFailure {
        let Some(provider) = chat::failure::not_installed_provider(&failure.message) else {
            return failure;
        };
        if self.account_ui.cli_installed(provider) == Some(true) {
            return failure;
        }
        let draft = matches!(
            self.cards.get(&card),
            Some(CardRuntime::Chat(runtime)) if runtime.is_draft()
        );
        failure.message = self.missing_provider_note(provider, draft, true);
        failure
    }

    /// That `provider` isn't installed where this window's conversations
    /// run, naming for a draft the provider the model menu can start instead.
    /// `tried` when a start has just failed for it.
    fn missing_provider_note(&self, provider: Provider, draft: bool, tried: bool) -> String {
        let name = provider.label();
        let place = conversation_place();
        let instead = draft
            .then(|| {
                view::MODEL_FAMILIES.into_iter().find(|other| {
                    *other != provider && other.has_native_chat() && self.account_ui.offers(*other)
                })
            })
            .flatten();
        match instead {
            Some(other) => format!(
                "{name} isn't installed on {place}. Choose a model under {} in the model menu, or install {name} there.",
                view::family_label(other)
            ),
            None if tried => {
                format!("{name} isn't installed on {place}. Install it there, then try again.")
            }
            None => format!(
                "{name} isn't installed on {place}. Install it there to start this conversation."
            ),
        }
    }

    pub(super) fn add_default_pane(
        &mut self,
        directory: PathBuf,
        pane: settings::DefaultPane,
        intent: TerminalStartIntent,
    ) -> Task<Message> {
        match pane {
            settings::DefaultPane::Terminal => {
                if self.shared_registry_connecting()
                    && self.worktree_view_scope(&directory).is_some()
                {
                    if let Some(scope) = self.default_pane_scope(&directory) {
                        self.defer_default_pane(scope, directory, intent);
                    }
                    return Task::none();
                }
                self.shared_views.creating_default = (self.workspace_model.identity
                    != crate::workspace_model::NO_REGISTRY)
                    .then_some(intent);
                let task = self.add_terminal(directory);
                self.shared_views.creating_default = None;
                task
            }
            settings::DefaultPane::NativeChat => self.new_native_chat_with_lifetime(
                self.preferred_chat_provider(),
                Some(directory),
                true,
            ),
        }
    }

    pub(super) fn ensure_default_pane(&mut self) -> Task<Message> {
        self.ensure_default_pane_after_loading(true, TerminalStartIntent::Background)
    }

    /// A channel created by this window is known to be empty. Opening an
    /// existing channel instead waits for its shared panes before offering an
    /// automatic composer that could receive typing intended for those panes.
    pub(super) fn ensure_new_channel_default_pane(
        &mut self,
        intent: TerminalStartIntent,
    ) -> Task<Message> {
        self.ensure_default_pane_after_loading(false, intent)
    }

    /// Offers the automatic pane a loading scope deferred, once that scope
    /// is still the one shown. Its shared panes, if any, are on the strip by
    /// now, so the pane appears only when the scope proved to be empty.
    pub(super) fn run_deferred_default_pane(&mut self) -> Task<Message> {
        // The workspace starts no default pane (see
        // `ensure_default_pane_after_loading`); the deferral waits for the
        // window to leave it and show that scope again.
        if self.shared_views.reopening.is_some() || self.slots_installed {
            return Task::none();
        }
        let Some(deferred) = self.shared_views.deferred_default.take() else {
            return Task::none();
        };
        if self.active_workspace.as_ref() != Some(&deferred.directory)
            || self.default_pane_scope(&deferred.directory).as_ref() != Some(&deferred.scope)
        {
            return Task::none();
        }
        self.ensure_default_pane_after_loading(true, deferred.intent)
    }

    pub(super) fn default_pane_scope(
        &self,
        directory: &std::path::Path,
    ) -> Option<crate::workspace_model::views::Scope> {
        self.durable
            .active_channel
            .map(crate::workspace_model::views::Scope::Channel)
            .or_else(|| self.worktree_view_scope(directory))
    }

    fn defer_default_pane(
        &mut self,
        scope: crate::workspace_model::views::Scope,
        directory: PathBuf,
        intent: TerminalStartIntent,
    ) {
        self.shared_views.deferred_default = Some(shared_views::DeferredDefaultPane {
            scope,
            directory,
            intent,
        });
    }

    fn ensure_default_pane_after_loading(
        &mut self,
        wait_for_shared: bool,
        intent: TerminalStartIntent,
    ) -> Task<Message> {
        let Some(directory) = self.active_workspace.clone() else {
            return Task::none();
        };
        // The workspace view shows its slots, not the scope's panes: an
        // existing channel or checkout opened there with none open says so
        // rather than starting one in the marked slot. A channel just
        // created there still starts its first pane.
        if self.slots_installed && wait_for_shared {
            return Task::none();
        }
        if self.workspace.order().any(|card| {
            self.card_state(card).is_some_and(|state| {
                state.existence.is_open()
                    && matches!(state.kind, CardKind::Terminal(_) | CardKind::Chat(_))
            })
        }) {
            return Task::none();
        }
        // A daemon without a shared model never admits the scope, so its
        // windows keep offering the pane at once, as before.
        let scope = self.default_pane_scope(&directory);
        let deferred = self
            .shared_views
            .deferred_default
            .as_ref()
            .filter(|held| Some(&held.scope) == scope.as_ref() && held.directory == directory);
        let intent = if deferred.is_some_and(|held| held.intent == TerminalStartIntent::Open) {
            TerminalStartIntent::Open
        } else {
            intent
        };
        if let Some(scope) = scope
            && (self.shared_views.reopening.is_some()
                || wait_for_shared
                    && (self.shared_registry_connecting()
                        || (self.workspace_model.identity != crate::workspace_model::NO_REGISTRY
                            && !self.shared_views.scope_settled(&scope))))
        {
            self.defer_default_pane(scope, directory, intent);
            return Task::none();
        }
        if deferred.is_some() {
            self.shared_views.deferred_default = None;
        }
        let pane = if self.durable.active_channel.is_some() {
            self.settings.default_channel_pane
        } else {
            self.settings.default_worktree_pane
        };
        self.add_default_pane(directory, pane, intent)
    }

    pub(super) fn unused_default_chats(&self) -> impl Iterator<Item = CardId> + '_ {
        self.chat_ui
            .default_chats
            .iter()
            .copied()
            .filter(|&card| self.chat_is_unused(card))
    }

    pub(super) fn chat_is_unused_default(&self, card: CardId) -> bool {
        self.chat_ui.default_chats.contains(&card) && self.chat_is_unused(card)
    }

    /// An empty draft that has not been made this card's own: nothing typed
    /// or attached, and no model, effort or Muse approval mode picked for it.
    pub(super) fn chat_is_unused(&self, card: CardId) -> bool {
        self.chat_draft_is_empty(card)
            && matches!(self.cards.get(&card), Some(CardRuntime::Chat(runtime))
                if !runtime.draft_model_chosen
                    && !runtime.session.launch.has_explicit_muse_approval_mode())
    }

    /// A draft with nothing to send yet. A model or effort pick alone is a
    /// click to redo, so it does not stop the pane giving way to another.
    pub(super) fn chat_draft_is_empty(&self, card: CardId) -> bool {
        matches!(self.cards.get(&card), Some(CardRuntime::Chat(runtime))
            if runtime.session.is_unstarted()
                && runtime.choosing()
                && runtime.composer.is_empty()
                && runtime.attachments.is_empty()
                && runtime.commands.is_idle())
            && !self.chat_start_pending(card)
    }

    /// The workspace as storage is to hold it: every snapshot handed to the
    /// session writer is taken here, so what storage requires of one is
    /// established here.
    ///
    /// Placeholders never reach storage. Once a pane contains work, promote
    /// it before saving so later snapshots cannot silently drop a saved card.
    pub(super) fn persistent_workspace(&mut self) -> Arc<WorkspaceState> {
        self.checkpoint_recovered_prompts();
        self.capture_workspace_history();
        self.settle_focus();
        let used = self
            .chat_ui
            .default_chats
            .iter()
            .copied()
            .filter(|card| !self.chat_is_unused(*card))
            .collect::<Vec<_>>();
        for card in used {
            self.chat_ui.default_chats.remove(&card);
        }
        // A pane still reopening holds a conversation nobody knows the
        // identity of yet; it is saved once it starts.
        let defaults = self
            .chat_ui
            .default_chats
            .iter()
            .copied()
            .chain(self.shared_views.defaults.keys().copied())
            .chain(self.resume_ui.reopening.keys().copied())
            .collect::<HashSet<_>>();
        let open_cards = self
            .durable
            .cards
            .iter()
            .filter(|card| card.existence.is_open() && !defaults.contains(&card.id))
            .map(|card| card.id)
            .collect::<std::collections::HashSet<_>>();
        let mut chat_drafts: HashMap<CardId, String> = self
            .chat_ui
            .drafts
            .iter()
            .filter(|(card, draft)| open_cards.contains(card) && !draft.is_empty())
            .map(|(card, draft)| (*card, draft.clone()))
            .collect();
        // Pending admission has no draft snapshot yet. Its saved choice stays
        // authoritative until open_chat_draft restores it, including if a save
        // happens while the shared scope is still loading.
        let mut chat_draft_models = self
            .chat_ui
            .draft_models
            .iter()
            .filter(|(card, model)| {
                open_cards.contains(card)
                    && self.card_state(**card).is_some_and(|state| {
                        matches!(&state.kind, CardKind::Chat(session) if model.applies_to(session))
                    })
            })
            .map(|(card, model)| (*card, model.clone()))
            .collect::<HashMap<_, _>>();
        let mut chat_draft_attachments = self
            .chat_ui
            .draft_attachments
            .iter()
            .filter(|(card, attachments)| open_cards.contains(card) && !attachments.is_empty())
            .map(|(card, attachments)| (*card, attachments.clone()))
            .collect::<HashMap<_, _>>();
        let mut chat_draft_deliveries = self
            .chat_ui
            .draft_deliveries
            .iter()
            .filter(|(card, _)| open_cards.contains(card))
            .map(|(card, delivery)| (*card, delivery.clone()))
            .collect::<HashMap<_, _>>();
        // What an earlier window saved and no chat has taken yet stays saved.
        let mut chat_update_held = self
            .chat_ui
            .held_for_update
            .iter()
            .filter(|(card, _)| open_cards.contains(card))
            .map(|(card, held)| (*card, held.clone()))
            .collect::<HashMap<_, _>>();
        let open_chat_runtimes = self
            .cards
            .iter()
            .filter_map(|(card, runtime)| match runtime {
                CardRuntime::Chat(runtime) => Some((card, runtime)),
                _ => None,
            });
        for (card, runtime) in self.chat_ui.parked.iter().chain(open_chat_runtimes) {
            if !open_cards.contains(card) {
                continue;
            }
            if let Some(model) = runtime.draft_model() {
                chat_draft_models.insert(*card, model);
            } else if !runtime.session.is_unstarted() {
                chat_draft_models.remove(card);
            }
            // Prompts a confirmed update holds are saved to send on their
            // own once the conversation reopens, not folded into its draft,
            // as are those an earlier window saved, until they are sent.
            let holds = self.update_holds_turns(runtime.session.id);
            let held = runtime.update_held_prompts(holds);
            if !held.is_empty() {
                chat_update_held.entry(*card).or_default().extend(held);
            }
            let (draft, attachments) = runtime.persistent_draft_without_update_held(holds);
            if let Some(delivery) = runtime.pending_draft_delivery(&draft, &attachments) {
                chat_draft_deliveries.insert(*card, delivery.clone());
            } else {
                chat_draft_deliveries.remove(card);
            }
            if attachments.is_empty() {
                chat_draft_attachments.remove(card);
            } else {
                chat_draft_attachments.insert(*card, attachments);
            }
            if draft.is_empty() {
                chat_drafts.remove(card);
            } else {
                chat_drafts.insert(*card, draft);
            }
        }
        // A message to resume stopped work, held until the conversation
        // attaches, is kept like a held follow-up: ahead of the draft, and
        // never sent automatically once restored.
        for (card, held) in &self.chat_ui.held_for_start {
            if open_cards.contains(card) {
                chat_draft_deliveries.remove(card);
                let draft = chat_drafts.entry(*card).or_default();
                *draft = if draft.is_empty() {
                    held.text.clone()
                } else {
                    format!("{}\n{draft}", held.text)
                };
            }
        }
        let chat_waiting_messages = self
            .durable
            .cards
            .iter()
            .filter(|state| {
                open_cards.contains(&state.id) && matches!(state.kind, CardKind::Chat(_))
            })
            .filter_map(|state| {
                let waiting = self.chat_waiting_to_save(state.id);
                (!waiting.is_empty()).then_some((state.id, waiting))
            })
            .collect::<HashMap<_, _>>();
        let editors = self
            .durable
            .cards
            .iter()
            .filter(|state| {
                open_cards.contains(&state.id) && matches!(state.kind, CardKind::Repository(_))
            })
            .map(|state| state.id)
            .collect::<HashSet<_>>();
        let mut repository_navigation = self.durable.repository_navigation.clone();
        repository_navigation.retain(|card, _| editors.contains(card));
        for (card, runtime) in &self.cards {
            if let CardRuntime::Repository(runtime) = runtime
                && open_cards.contains(card)
            {
                if let Some(navigation) = runtime.navigation() {
                    repository_navigation.insert(*card, navigation);
                } else {
                    repository_navigation.remove(card);
                }
            }
        }
        // Unread state belongs to the saved workspace, not its visible strip.
        // Update durable before the unchanged-snapshot fast path so reads also
        // persist when no draft or editor navigation changed.
        let mut agent_updates = self.sidebar_state.unread_updates().clone();
        agent_updates.retain(|card, _| open_cards.contains(card));
        if agent_updates != self.durable.agent_updates {
            Arc::make_mut(&mut self.durable).agent_updates = agent_updates;
        }
        // Durable holds what was last saved of these too, as it does unread
        // state: a draft written once would otherwise differ from durable at
        // every later save, each of which then copied the whole workspace.
        if chat_drafts != self.durable.chat_drafts {
            Arc::make_mut(&mut self.durable).chat_drafts = chat_drafts;
        }
        if chat_draft_models != self.durable.chat_draft_models {
            Arc::make_mut(&mut self.durable).chat_draft_models = chat_draft_models;
        }
        if chat_draft_attachments != self.durable.chat_draft_attachments {
            Arc::make_mut(&mut self.durable).chat_draft_attachments = chat_draft_attachments;
        }
        if chat_draft_deliveries != self.durable.chat_draft_deliveries {
            Arc::make_mut(&mut self.durable).chat_draft_deliveries = chat_draft_deliveries;
        }
        if chat_waiting_messages != self.durable.chat_waiting_messages {
            Arc::make_mut(&mut self.durable).chat_waiting_messages = chat_waiting_messages;
        }
        if chat_update_held != self.durable.chat_update_held {
            Arc::make_mut(&mut self.durable).chat_update_held = chat_update_held;
        }
        if repository_navigation != self.durable.repository_navigation {
            let durable = Arc::make_mut(&mut self.durable);
            let previous =
                std::mem::replace(&mut durable.repository_navigation, repository_navigation);
            for (card, navigation) in previous {
                if !durable.repository_navigation.contains_key(&card) {
                    self.released_repository_navigation.insert(card, navigation);
                }
            }
        }
        let mut admission_sources = self
            .chat_ui
            .phases
            .iter()
            .filter_map(|(card, phase)| match phase {
                Phase::Starting(attempt) if attempt.shared_attachment.is_some() => {
                    Some((*card, (&attempt.session, true)))
                }
                _ => None,
            })
            .collect::<HashMap<_, _>>();
        for (card, runtime) in self.reopening_chats() {
            if let Some(source) = runtime.reopening_save_source()
                && self.card_state(card).is_some_and(|state| {
                    state.existence.is_open()
                        && matches!(&state.kind, CardKind::Chat(projected) if projected == &runtime.session)
                })
            {
                admission_sources.insert(
                    card,
                    (source, self.durable.pending_chat_admissions.get(&card) == Some(source)),
                );
            }
        }
        admission_sources.extend(self.reopening_write_sources().map(|(card, source)| {
            (
                card,
                (
                    source,
                    self.durable.pending_chat_admissions.get(&card) == Some(source),
                ),
            )
        }));
        let writer_identity = self
            .session
            .as_ref()
            .map(|writer| Arc::downgrade(&writer.operation_store()));
        let draft_starts = self
            .chat_ui
            .draft_checkpoints
            .iter()
            .filter(|(card, pending)| {
                let same_writer = writer_identity
                    .as_ref()
                    .is_some_and(|writer| writer.ptr_eq(&pending.writer));
                same_writer
                    && self.card_state(**card).is_some_and(|state| {
                        matches!(&state.kind, CardKind::Chat(source) if source == &pending.source)
                    })
            })
            .map(|(card, pending)| (*card, &pending.candidate))
            .collect::<HashMap<_, _>>();
        // Workspace home keeps no channel or worktree record of its own: the
        // window's saved focus is what it comes back to after a restart, so
        // that is the pane the person was in, not one the pointer crossed.
        let home_focus = (self.durable.active_channel.is_none() && self.active_workspace.is_none())
            .then(|| self.remembered_focus())
            .flatten()
            .filter(|focus| Some(*focus) != self.durable.focused);
        if defaults.is_empty()
            && draft_starts.is_empty()
            && admission_sources.is_empty()
            && home_focus.is_none()
        {
            return Arc::clone(&self.durable);
        }
        let mut saved = (*self.durable).clone();
        if let Some(focus) = home_focus {
            saved.focused = Some(focus);
        }
        for card in &mut saved.cards {
            if let Some(pending) = draft_starts.get(&card.id) {
                // Only the writer sees B before its receipt. Autosaves of A
                // must not race the explicit A -> B checkpoint back to A.
                card.kind = CardKind::Chat((*pending).clone());
            }
            if let Some(&(source, pending)) = admission_sources.get(&card.id) {
                // The canonical view permits an attachment, not a speculative
                // snapshot rewrite of ownership before the writer's receipt.
                card.kind = CardKind::Chat(source.clone());
                if pending {
                    saved
                        .pending_chat_admissions
                        .insert(card.id, source.clone());
                }
            }
        }
        if defaults.is_empty() {
            return Arc::new(saved);
        }
        saved.cards.retain(|card| !defaults.contains(&card.id));
        saved.card_scopes.retain(|card, _| !defaults.contains(card));
        saved
            .worktree_focus
            .retain(|_, card| !defaults.contains(card));
        saved.focused = saved.focused.filter(|card| !defaults.contains(card));
        for channel in &mut saved.channels {
            channel.cards.retain(|card| !defaults.contains(card));
            channel.focused = channel.focused.filter(|card| !defaults.contains(card));
        }
        Arc::new(saved)
    }

    /// Remove only automatic placeholders in the scope being left. This is
    /// synchronous: a delayed close message would target the replacement strip
    /// and could delete the channel rather than just its unused placeholder.
    ///
    /// Returns whether a placeholder someone had started using became an
    /// ordinary pane, which the caller saves now. An unused placeholder was
    /// never saved or shared (see [`Self::persistent_workspace`]), so removing
    /// it changes nothing a save writes, and it is saved with the navigation.
    ///
    /// In the workspace, the strip shows slots rather than that scope: the
    /// scope's placeholders are those of its channel that no slot shows.
    pub(super) fn discard_unused_default_chats(&mut self) -> bool {
        let defaults = if self.slots_shown() {
            self.durable
                .active_channel
                .and_then(|id| {
                    self.durable
                        .channels
                        .iter()
                        .find(|channel| channel.id == id)
                })
                .map(|channel| {
                    channel
                        .cards
                        .iter()
                        .copied()
                        .filter(|card| {
                            self.chat_ui.default_chats.contains(card)
                                && !self.is_workspace_slot(*card)
                        })
                        .collect::<Vec<_>>()
                })
                .unwrap_or_default()
        } else {
            self.workspace
                .order()
                .filter(|card| self.chat_ui.default_chats.contains(card))
                .collect::<Vec<_>>()
        };
        let mut promoted = false;
        for card in defaults {
            self.chat_ui.default_chats.remove(&card);
            let unused = self.chat_is_unused(card);
            if !unused {
                promoted = true;
                continue;
            }
            self.chat_discard(card);
            self.cards.remove(&card);
            self.card_chrome.remove(&card);
            self.lifecycle.remove(card);
            self.worktree_owners.remove(&card);
            self.worktree_focus.retain(|_, focused| *focused != card);
            let durable = Arc::make_mut(&mut self.durable);
            durable.card_scopes.remove(&card);
            durable.worktree_focus.retain(|_, focused| *focused != card);
            if durable.focused == Some(card) {
                durable.focused = None;
            }
            // These cards were excluded from every saved snapshot, so there
            // is no durable identity needing a tombstone or daemon retirement.
            durable.cards.retain(|state| state.id != card);
            for channel in &mut durable.channels {
                channel.cards.retain(|id| *id != card);
                if channel.focused == Some(card) {
                    channel.focused = channel.cards.first().copied();
                }
            }
        }
        promoted
    }

    /// Whether the focused chat shows one of the pickers
    /// [`Self::dismiss_chat_picker`] puts away.
    pub(super) fn chat_picker_is_open(&self) -> bool {
        self.workspace
            .focused()
            .and_then(|card| self.cards.get(&card))
            .is_some_and(|card| {
                matches!(card, CardRuntime::Chat(runtime)
                if runtime.model_picker.is_some()
                    || runtime.permission_picker
                    || runtime.account_picker
                    || runtime.composer_actions
                    || runtime.branch_picker)
            })
    }

    pub(super) fn dismiss_chat_picker(&mut self) -> bool {
        let Some(card) = self.workspace.focused() else {
            return false;
        };
        let Some(CardRuntime::Chat(runtime)) = self.cards.get_mut(&card) else {
            return false;
        };
        let open = runtime.model_picker.take().is_some()
            || runtime.permission_picker
            || runtime.account_picker
            || runtime.composer_actions
            || runtime.branch_picker;
        runtime.permission_picker = false;
        runtime.close_account_picker();
        runtime.close_footer_menus();
        runtime.picker_keyboard = false;
        open
    }
    /// Opens a new native conversation in a new card.
    ///
    /// `directory` is the conversation's root. A caller that already knows it,
    /// such as the chooser offering a new conversation beside a terminal,
    /// passes it rather than letting the workspace's own idea of a current
    /// directory answer for a terminal that runs somewhere else.
    pub(super) fn new_native_chat(
        &mut self,
        provider: Provider,
        directory: Option<PathBuf>,
    ) -> Task<Message> {
        self.new_native_chat_with_lifetime(provider, directory, false)
    }

    fn new_native_chat_with_lifetime(
        &mut self,
        provider: Provider,
        directory: Option<PathBuf>,
        ephemeral: bool,
    ) -> Task<Message> {
        if self.refuse_launch_in_history_workspace() {
            return Task::none();
        }
        let Some(working_directory) = directory.or_else(|| self.terminal_directory()) else {
            return cosmic::task::message(Message::OpenRepository);
        };
        // The conversation joins the view the window shows, if any, rather
        // than its directory's (see `new_pane_view`), so that view's writes
        // are what admit it.
        let view = self
            .active_workspace
            .as_deref()
            .unwrap_or(&working_directory);
        if !ephemeral
            && (self.durable.active_channel.is_some() || self.worktree_view_scope(view).is_some())
            && self.refuse_workspace_write()
        {
            return Task::none();
        }
        if self.refuse_in_deleting_worktree(&working_directory) {
            return Task::none();
        }
        let session = match self.new_draft_session(provider, working_directory.clone()) {
            Ok(session) => session,
            Err(error) => {
                self.status = Some(TransientNotice::error(error));
                return Task::none();
            }
        };
        let scope = self.new_pane_view(&working_directory);
        Task::batch([
            scope,
            self.insert_chat_card_with_lifetime(session, None, ephemeral, None, None),
        ])
    }

    pub(super) fn new_draft_session(
        &self,
        provider: Provider,
        working_directory: PathBuf,
    ) -> Result<chat::Session, String> {
        let account = self.default_account_for_directory(provider, &working_directory);
        let automatic = self.automatic_accounts_for_directory(provider, &working_directory);
        let mut session = fresh_chat_session(
            provider,
            TerminalId::new(),
            working_directory,
            &account,
            automatic,
        )?;
        self.start_in_remembered_permission_mode(&mut session);
        Ok(session)
    }

    /// Opens a card for the new conversation `session`, as a draft whose first
    /// message starts it: beside the card it was begun from, filed where that
    /// card is, or else where a new terminal would go. A stopped terminal's
    /// restored chat draft can move to the new card before its first snapshot.
    pub(super) fn insert_chat_card(
        &mut self,
        session: chat::Session,
        beside: Option<CardId>,
        draft_from: Option<CardId>,
    ) -> Task<Message> {
        self.insert_chat_card_with_lifetime(session, beside, false, draft_from, None)
    }

    /// Opens a saved conversation in a new card, restoring its manual pane
    /// name before its first shared publication or provider attachment can
    /// report another title. `draft_from` is the card it was closed in, whose
    /// kept draft the new card takes. With `reopening`, the card waits for
    /// that preparation, unsaved and unshared, and starts nothing yet.
    pub(super) fn insert_resumed_chat_card(
        &mut self,
        session: chat::Session,
        beside: Option<CardId>,
        user_title: Option<String>,
        draft_from: Option<CardId>,
        reopening: Option<resume_ui::Reopening>,
        read_history: bool,
    ) -> (CardId, Task<Message>) {
        self.insert_chat_card_as(
            session,
            beside,
            false,
            draft_from,
            user_title,
            reopening,
            read_history,
        )
    }

    fn insert_chat_card_with_lifetime(
        &mut self,
        session: chat::Session,
        beside: Option<CardId>,
        ephemeral: bool,
        draft_from: Option<CardId>,
        user_title: Option<String>,
    ) -> Task<Message> {
        self.insert_chat_card_as(
            session, beside, ephemeral, draft_from, user_title, None, false,
        )
        .1
    }

    fn insert_chat_card_as(
        &mut self,
        session: chat::Session,
        beside: Option<CardId>,
        ephemeral: bool,
        draft_from: Option<CardId>,
        user_title: Option<String>,
        reopening: Option<resume_ui::Reopening>,
        read_history: bool,
    ) -> (CardId, Task<Message>) {
        let beside = beside.and_then(|source| {
            let index = self.workspace.order().position(|id| id == source)?;
            let durable = self
                .durable
                .cards
                .iter()
                .position(|state| state.id == source)?;
            Some((source, (index + 1, durable + 1)))
        });
        let card_id = CardId::new();
        tracing::debug!(target: "cagents::pane_open", stage = "requested", card = ?card_id, kind = "chat");
        // A stopped terminal cannot be converted in place. If its chat had
        // been parked before a restart, the new conversation owns that text.
        if let Some(source) = draft_from {
            self.move_chat_draft(source, card_id);
        }
        if ephemeral {
            self.chat_ui.default_chats.insert(card_id);
        }
        let save_title = user_title.is_some();
        let card = CardState {
            id: card_id,
            generation: self.durable.generation,
            title: user_title
                .as_deref()
                .unwrap_or_else(|| session.launch.provider.chat_title())
                .into(),
            width_fraction: self.new_pane_fraction(
                beside
                    .and_then(|(source, _)| self.card_state(source))
                    .map_or(self.settings.default_column_fraction, |source| {
                        if matches!(source.kind, CardKind::Chat(_)) {
                            source.width_fraction
                        } else {
                            self.settings.default_column_fraction
                        }
                    }),
            ),
            existence: Existence::Open,
            kind: CardKind::Chat(session.clone()),
        };
        let (index, durable_index) = beside
            .map(|(_, slot)| slot)
            .unwrap_or_else(|| self.pane_insertion_indices());
        let durable = Arc::make_mut(&mut self.durable);
        if let Some(scope) =
            beside.and_then(|(source, _)| durable.card_scopes.get(&source).cloned())
        {
            durable.card_scopes.insert(card_id, scope);
        }
        durable.focused = Some(card_id);
        durable.cards.insert(durable_index, card.clone());
        self.set_presence(card_id, Exposure::Visible, Residency::Hot);
        if let Some(title) = user_title {
            self.chrome_ui.user_titles.insert(card_id, title);
        }
        if read_history {
            Arc::make_mut(&mut self.durable)
                .history_chat_readers
                .insert(card_id, crate::model::SavedHistoryChat::Reading(session.id));
        }
        if read_history
            || (self.history_workspace().is_some()
                && !session.native_continuity.retains_provider()
                && session.launch.needs_read_only_history())
        {
            self.retain_local_pane(card_id);
        }
        self.register_channel_card(card_id);
        let update = self
            .workspace
            .add_card(
                WorkspaceCard::new(
                    card_id,
                    card.title,
                    CardWidth::Fraction(card.width_fraction),
                )
                .expect("new chat card is valid"),
                index,
                true,
            )
            .unwrap_or_else(|error| {
                self.status = Some(TransientNotice::error(error.to_string()));
                ViewportUpdate::unchanged()
            });
        let skills = match reopening {
            Some(reopening) => {
                self.resume_ui.reopening.insert(card_id, reopening);
                Task::none()
            }
            None if read_history => self.open_chat(card_id, session, chat::Intent::OpenHistory),
            None => self.open_placed_chat(card_id, session),
        };
        // An automatic placeholder is neither saved nor shared until someone
        // uses it (see `persistent_workspace`), so opening one, as entering an
        // empty worktree does, saves with the navigation that opened it.
        let save = if ephemeral {
            self.save_navigation_soon()
        } else {
            self.persist();
            Task::none()
        };
        let title = if save_title {
            self.save_settings_task(false)
        } else {
            Task::none()
        };
        // The new pane's input takes the keyboard through the workspace's
        // focus request, now if it is drawn or once it starts.
        let task = Task::batch([
            skills,
            self.apply_viewport(update, true, DurableChange::None),
            title,
            save,
        ]);
        (card_id, task)
    }

    /// Opens the conversation `session` in the card `card` just placed for
    /// it: its draft, when nothing has ever run it, or else a connection to it.
    pub(super) fn open_placed_chat(
        &mut self,
        card: CardId,
        session: chat::Session,
    ) -> Task<Message> {
        if session.is_unstarted() {
            return self.open_chat_draft(card, session);
        }
        // A conversation whose close was refused still runs: the pane goes
        // back to it rather than start another beside it.
        let intent = if session.native_continuity.retains_provider()
            || self.reopens_refused_close(&session)
        {
            chat::Intent::Restore
        } else {
            chat::Intent::Start
        };
        self.open_chat(card, session, intent)
    }

    /// Preserve only the exact explicit launch the failed pane was trying.
    pub(super) fn chat_retry_intent(&self, card: CardId, session: &chat::Session) -> chat::Intent {
        if self.is_saved_history_reader(card, session) {
            // A person asks to see this pane's history again; see
            // `saved_history_connection` for how it connects.
            return chat::Intent::OpenHistory;
        }
        if let Some((request, retry)) = self.chat_ui.explicit_starts.get(&card)
            && request == session
            && match self.cards.get(&card) {
                Some(CardRuntime::Failed(_)) => true,
                Some(CardRuntime::Chat(runtime)) => {
                    runtime.disconnected && &runtime.session == session
                }
                _ => false,
            }
        {
            *retry
        } else {
            chat::Intent::Restore
        }
    }

    pub(super) fn is_saved_history_reader(&self, card: CardId, session: &chat::Session) -> bool {
        self.durable.local_only_cards.contains(&card)
            && self
                .durable
                .history_chat_readers
                .get(&card)
                .is_some_and(|reader| reader.id() == session.id)
    }

    pub(super) fn chat_only_holds_history(&self, card: CardId, session: &chat::Session) -> bool {
        self.is_saved_history_reader(card, session)
            || self
                .chat_ui
                .explicit_starts
                .get(&card)
                .is_some_and(|(requested, intent)| {
                    requested == session && *intent == chat::Intent::OpenHistory
                })
            || matches!(self.cards.get(&card), Some(CardRuntime::Chat(runtime))
                if runtime.session.id == session.id && runtime.snapshot.read_only_reason.is_some())
    }

    /// Opens the conversation card `card` holds: its draft, when nothing has
    /// ever run it, or else a connection to it.
    ///
    /// A shared draft can be observed while another window is starting it.
    /// Restoring its saved descriptor gives this window no ownership of that
    /// execution, so opening the draft must not schedule provider retirement.
    pub(super) fn open_chat(
        &mut self,
        card: CardId,
        session: chat::Session,
        intent: chat::Intent,
    ) -> Task<Message> {
        if self.chat_awaiting_admission(card) {
            return Task::none();
        }
        if !session.is_unstarted() {
            return self.start_chat(card, session, intent, None, false);
        }
        self.open_chat_draft(card, session)
    }

    /// Puts a draft of `session` in card `card`, on the model it was saved with,
    /// else the one last chosen for its provider.
    fn open_chat_draft(&mut self, card: CardId, session: chat::Session) -> Task<Message> {
        let provider = session.launch.provider;
        self.chat_ui.capacity_offers.remove(&card);
        self.chat_ui.blocked_starts.remove(&card);
        self.chat_ui.blocked_details.remove(&card);
        let mut snapshot = self.chat_draft_snapshot(session.launch.provider);
        // A reservation can arrive before the peer's started descriptor.
        // Hold the previous choice through that gap without applying it to
        // an unstarted descriptor with a different identity.
        let awaiting_successor = self.chat_ui.draft_models.get(&card).is_some_and(|saved| {
            Self::shared_chat_succeeds_draft_model(&self.workspace_model, card, saved, &session)
        });
        let saved_model = if awaiting_successor {
            None
        } else {
            self.chat_ui
                .draft_models
                .remove(&card)
                .filter(|saved| saved.applies_to(&session))
        };
        // The draft's own record is the latest choice any window made; this
        // window's saved one is for a draft saved before drafts kept theirs.
        let chosen = draft_choice::get(&session)
            .or_else(|| saved_model.map(|saved| (saved.model, saved.reasoning)));
        let model_chosen = chosen.is_some();
        if let Some((model, reasoning)) = chosen {
            snapshot.selected_model = model;
            snapshot.reasoning = reasoning;
        }
        let target = self.chat_ui.next_target(card);
        let visible = self.workspace.visibility(card) == Some(VisibilityClass::Visible);
        let mut runtime = Runtime::draft(
            target,
            session,
            snapshot,
            visible,
            self.settings.syntax_theme(),
        );
        runtime.draft_model_chosen = model_chosen;
        runtime.tool_groups_expanded = self.settings.chat_expand_tool_groups;
        self.restore_saved_draft(card, &mut runtime);
        // Nothing runs, so there is nothing for the lifecycle to hydrate or
        // hibernate: the card is whole as it stands.
        self.lifecycle.remove(card);
        self.set_residency(card, Residency::Hot);
        self.card_chrome.remove(&card);
        self.cards
            .insert(card, CardRuntime::Chat(Box::new(runtime)));
        // An untouched private draft restored on a provider Accounts
        // already found missing can move once it has opened (#4413).
        let moved = if self.account_ui.cli_missing(provider) {
            Task::done(cosmic::Action::App(Message::ChatUi(
                Action::MoveDraftOffMissingProvider(target),
            )))
        } else {
            Task::none()
        };
        Task::batch([self.load_draft_details(target), moved])
    }

    /// Keep the warm hidden chats within [`warm`]'s budget, releasing the
    /// least recently hidden. Cheap unless a chat went warm since last time.
    pub(super) fn trim_warm_chats(&mut self) {
        if !warm::take_dirty() {
            return;
        }
        let mut runtimes: Vec<&mut Runtime> = self
            .cards
            .values_mut()
            .filter_map(|card| match card {
                CardRuntime::Chat(runtime) => Some(runtime.as_mut()),
                _ => None,
            })
            .chain(self.chat_ui.parked.values_mut().map(Box::as_mut))
            .filter(|runtime| runtime.warm_stamp().is_some())
            .collect();
        let warm: Vec<_> = runtimes
            .iter()
            .map(|runtime| (runtime.warm_stamp().unwrap_or(0), runtime.warm_bytes()))
            .collect();
        for index in warm::over_budget(&warm) {
            runtimes[index].cool();
        }
    }

    pub(super) fn chat_subscription(&self) -> Subscription<Message> {
        let wakes = Subscription::run_with(Source(self.chat_ui.receiver.clone()), stream)
            .map(|(target, wake)| Message::ChatUi(Action::Wake(target, wake)));
        let mut subscriptions = vec![wakes, self.dictation_subscription()];
        if let Some(deadline) = self.chat_ui.reopening_deadline {
            subscriptions.push(Subscription::run_with(
                deadline,
                pending_admission::reopening_expiry,
            ));
        }
        for runtime in self.cards.values() {
            if let CardRuntime::Chat(runtime) = runtime {
                subscriptions.extend(Self::chat_image_subscriptions(runtime));
                if runtime.visible.load(Ordering::Relaxed) {
                    subscriptions.extend(logical_prose::subscriptions(runtime));
                    subscriptions.extend(runtime.preparation.subscriptions(runtime.target));
                }
            }
        }
        // A freed slot matters only to work waiting for one, so the signal is
        // not delivered, and the whole update run, for every finished job.
        let visible = || {
            self.cards.values().filter_map(|card| match card {
                CardRuntime::Chat(runtime) if runtime.visible.load(Ordering::Relaxed) => {
                    Some(runtime)
                }
                _ => None,
            })
        };
        if visible().any(|runtime| flow_layout::has_deferred(runtime.target)) {
            subscriptions.push(flow_layout::availability());
        }
        if visible().any(|runtime| runtime.find.is_some()) {
            subscriptions.push(find_navigation::availability());
        }
        if visible().next().is_some() {
            subscriptions.push(Subscription::run(math_rendered));
            subscriptions.push(Subscription::run(edit_previews_read));
        }
        if visible().any(|runtime| runtime.inherits_antigravity_permissions()) {
            // Device reads carry the whole account list over the connection.
            let refresh_seconds = if crate::device::is_remote() { 12 } else { 3 };
            subscriptions.push(
                iced::time::every(Duration::from_secs(refresh_seconds))
                    .map(|_| Message::ChatUi(Action::RefreshDraftPermissions)),
            );
        }
        if self.cards.values().any(|card| {
            matches!(card, CardRuntime::Chat(runtime) if runtime.visible.load(Ordering::Relaxed) && runtime.preparation.waiting())
        }) {
            subscriptions.push(preparation::availability());
        }
        // Shown times read relative to now ("5 min ago"), so they are read
        // again as they come due. A chat and the sidebar's history keep their
        // labels and relabel only those due; Resume, pull request comments,
        // Automations and an ended terminal read the clock as they are drawn,
        // so while the window is focused the same tick redraws them. (Work
        // and the accounts keep clocks of their own.) A visible chat with
        // times already ticks; focus adds the tick only when none does.
        // Either way it changes nothing a workspace projection reads.
        if self.refresh_ui.focused || visible().any(|runtime| runtime.stamps_change_at.is_some()) {
            subscriptions.push(
                iced::time::every(RELABEL_INTERVAL).map(|_| Message::ChatUi(Action::RelabelTimes)),
            );
        }
        // A row's loop mark says when the next run is, and goes once the
        // work lapses, with no word from the provider.
        if self.channel_ui.schedules_change_at().is_some() {
            subscriptions.push(
                iced::time::every(SCHEDULE_CHECK_INTERVAL)
                    .map(|_| Message::ChatUi(Action::SchedulesDue)),
            );
        }
        // An inspector's related automation says how soon it runs, which the
        // daemon's listing does not change as the clock moves.
        if visible().any(|runtime| runtime.lists_automation_due()) {
            subscriptions.push(
                iced::time::every(SCHEDULE_CHECK_INTERVAL).map(|_| Message::ChatUi(Action::Tick)),
            );
        }
        Subscription::batch(subscriptions)
    }
    pub(super) fn retain_chat_after_creation_refusal(
        &mut self,
        card: CardId,
        scope: &crate::workspace_model::views::Scope,
    ) -> bool {
        let runtime = match self.cards.get(&card) {
            Some(CardRuntime::Chat(runtime)) => Some(runtime.as_ref()),
            _ => self.chat_ui.parked.get(&card).map(Box::as_ref),
        };
        if self.draft_start_scope(card).as_ref() != Some(scope)
            || !runtime.is_some_and(|runtime| {
                runtime.handle().is_some()
                    && self.card_state(card).is_some_and(|state| {
                        state.existence.is_open()
                            && matches!(&state.kind, CardKind::Chat(session)
                                if !session.is_unstarted() && session == &runtime.session)
                    })
            })
        {
            return false;
        }
        // It holds for as long as the pane stays, so it says nothing of the
        // connection, which the pane shows, and changes meanwhile.
        let message = "This conversation could not be shared with your other windows. It stays in this window.";
        if let Some(CardRuntime::Chat(runtime)) = self.cards.get_mut(&card) {
            runtime.note_standing(composer_note::Standing::Unshared, message);
        }
        if let Some(runtime) = self.chat_ui.parked.get_mut(&card) {
            runtime.note_standing(composer_note::Standing::Unshared, message);
        }
        true
    }

    /// A draft whose first publication was refused was never in a shared
    /// view, so no other client closed it. Keep it in this window, where it
    /// can still start, and say why other windows will not show it.
    pub(super) fn retain_draft_after_creation_refusal(
        &mut self,
        card: CardId,
        scope: &crate::workspace_model::views::Scope,
    ) -> bool {
        if self.draft_start_scope(card).as_ref() != Some(scope)
            || !self.shared_chat_has_local_work(card)
            || !self.card_state(card).is_some_and(|state| {
                state.existence.is_open()
                    && matches!(&state.kind, CardKind::Chat(session) if session.is_unstarted())
            })
        {
            return false;
        }
        if let Some(CardRuntime::Chat(runtime)) = self.cards.get_mut(&card) {
            runtime.note_standing(
                composer_note::Standing::Unshared,
                "This pane could not be shared with your other windows. It stays in this window, and sending starts the conversation here.",
            );
        }
        true
    }

    /// What `card`'s provider is holding, to be saved in case it does not
    /// come back: the queue saved before, until a connection settles it, then
    /// whatever its chat runtime last heard, each message once, with the
    /// daemon that hosted the provider listing them.
    pub(super) fn chat_waiting_to_save(&self, card: CardId) -> SavedQueue {
        let mut saved = self.chat_ui.waiting.get(&card).cloned().unwrap_or_default();
        let runtime = match self.cards.get(&card) {
            Some(CardRuntime::Chat(runtime)) => Some(runtime.as_ref()),
            _ => self.chat_ui.parked.get(&card).map(Box::as_ref),
        };
        if let Some(runtime) = runtime {
            let listed = runtime.waiting_messages();
            if saved.messages.is_empty() && !listed.is_empty() {
                saved.host = runtime.session.proof.clone();
            }
            for message in listed {
                if !saved.messages.iter().any(|kept| kept.id == message.id) {
                    saved.messages.push(message);
                }
            }
        }
        saved.messages.truncate(chat::QueuedMessage::LIMIT);
        let source = runtime.map(|runtime| runtime.session.id).or_else(|| {
            self.card_state(card).and_then(|card| match &card.kind {
                CardKind::Chat(session) => Some(session.id),
                _ => None,
            })
        });
        saved.restored = runtime
            .and_then(|runtime| runtime.restored_queue.as_ref())
            .into_iter()
            .chain(self.chat_ui.restored_queues.get(&card))
            .find(|receipt| Some(receipt.source) == source)
            .cloned();
        saved
    }

    /// The provider may have left while the pane held only its saved draft.
    /// Preserve that draft and its exact queue receipt even if resume fails.
    fn restore_saved_exit_queue(
        &mut self,
        card: CardId,
        source: TerminalId,
        messages: &[chat::QueuedMessage],
        delivery: RecoveredDelivery,
    ) {
        if messages.is_empty() {
            return;
        }
        let receipt = self
            .chat_ui
            .restored_queues
            .entry(card)
            .or_insert_with(|| RestoredQueue {
                source,
                ids: Vec::new(),
            });
        if receipt.source != source {
            *receipt = RestoredQueue {
                source,
                ids: Vec::new(),
            };
        }
        let restored = messages.iter().filter(|message| {
            if receipt.contains(&message.id) {
                return false;
            }
            if message.editable {
                receipt.remember(&message.id);
            }
            true
        });
        let Some((text, mut attachments, notice)) = RestoredWaiting::collect(restored, delivery)
        else {
            return;
        };
        if !text.is_empty() || !attachments.is_empty() {
            self.chat_ui.draft_deliveries.remove(&card);
        }
        if !text.is_empty() {
            let draft = self.chat_ui.drafts.entry(card).or_default();
            let combined = if draft.trim().is_empty()
                && !self.chat_ui.recovered_draft_selections.contains_key(&card)
            {
                text
            } else {
                format!("{text}\n{draft}")
            };
            if let Some(selection) = self.chat_ui.recovered_draft_selections.remove(&card)
                && let Some(selection) = selection.with_prefix(source, draft, &combined)
            {
                self.chat_ui
                    .recovered_draft_selections
                    .insert(card, selection);
            }
            *draft = combined;
        }
        if !attachments.is_empty() {
            let draft = self.chat_ui.draft_attachments.entry(card).or_default();
            for attachment in std::mem::take(draft) {
                if !attachments.contains(&attachment) {
                    attachments.push(attachment);
                }
            }
            *draft = attachments;
        }
        let previous = self.chat_ui.restored_draft_queues.get(&card).copied();
        self.chat_ui
            .restored_draft_queues
            .insert(card, notice.including(previous));
    }

    /// An unnamed actor can leave an unstarted successor. Its draft opens
    /// without waiting for a provider, so there is no transcript to compare.
    pub(super) fn restore_reopened_queue_to_unstarted_draft(
        &mut self,
        card: CardId,
        source: TerminalId,
    ) {
        if self
            .chat_ui
            .waiting
            .get(&card)
            .is_some_and(|queue| queue.stopped)
            && let Some(queue) = self.chat_ui.waiting.remove(&card)
        {
            if let Some(CardRuntime::Chat(runtime)) = self.cards.get_mut(&card) {
                runtime.restore_waiting(queue.messages);
            } else {
                self.restore_saved_exit_queue(
                    card,
                    source,
                    &queue.messages,
                    RecoveredDelivery::Uncertain,
                );
            }
        }
    }

    /// Gives a new runtime for `card` the draft saved when its last one
    /// left: the text and every attachment, files as well as images. Text
    /// carried from a draft another window started is checked against that
    /// conversation's first message, once.
    pub(super) fn restore_saved_draft(&mut self, card: CardId, runtime: &mut Runtime) {
        runtime.load_recovered_prompts(&self.durable.recovered_chat_prompts);
        let sending_on_close = self.chat_ui.sending_on_close.remove(&card);
        let delivery = self
            .chat_ui
            .draft_deliveries
            .remove(&card)
            .filter(|delivery| {
                delivery.matches_session(&runtime.session)
                    && self
                        .chat_ui
                        .drafts
                        .get(&card)
                        .is_some_and(|text| delivery.matches_draft(text))
            });

        let selection = self.chat_ui.recovered_draft_selections.remove(&card);
        if let Some(draft) = self.chat_ui.drafts.remove(&card)
            && !draft.is_empty()
        {
            let mut composer = text_editor::Content::with_text(&draft);
            if let Some(selection) = selection {
                selection.restore_for_draft(&runtime.session, &draft, &mut composer);
            }
            runtime.replace_draft(composer);
        }
        if let Some(attachments) = self.chat_ui.draft_attachments.remove(&card) {
            runtime.replace_attachments(attachments);
        }
        let receipt = self.chat_ui.restored_queues.remove(&card);
        if receipt
            .as_ref()
            .is_some_and(|receipt| !receipt.ids.is_empty())
        {
            runtime.queue_draft_position = QueueDraftPosition::End;
        }
        runtime.restored_queue = receipt.filter(|receipt| receipt.source == runtime.session.id);
        if let Some(notice) = self.chat_ui.restored_draft_queues.remove(&card) {
            runtime.restored_waiting = Some(notice);
        }
        if self.chat_ui.started_elsewhere.remove(&card) {
            runtime.await_draft_echo(DraftEcho::First);
        } else if sending_on_close == Some(SentAfter::Different) {
            runtime.await_draft_echo(DraftEcho::Latest);
        } else if let Some(delivery) = delivery {
            runtime.await_draft_echo(DraftEcho::Repeat(delivery));
        }
    }

    pub(super) fn shared_chat_has_local_work(&self, card: CardId) -> bool {
        let runtime = match self.cards.get(&card) {
            Some(CardRuntime::Chat(runtime)) => Some(runtime.as_ref()),
            _ => self.chat_ui.parked.get(&card).map(Box::as_ref),
        };
        // A model or effort pick is not unsaved work: it does not keep a pane
        // another window closed, or hold back a shared identity change.
        // Neither is whitespace, such as a stray space left in a composer.
        runtime.is_some_and(|runtime| {
            runtime.closed_elsewhere
                || runtime.has_unsent_words_or_attachments()
                || runtime.transition_blocker().is_some()
        }) || self
            .chat_ui
            .drafts
            .get(&card)
            .is_some_and(|draft| !draft.trim().is_empty())
            || self
                .chat_ui
                .draft_attachments
                .get(&card)
                .is_some_and(|images| !images.is_empty())
    }

    /// Gives `to` the model and effort picked in `from`'s draft, when a shared
    /// pane takes a new card identity. It applies only if `to` opens on the
    /// same draft.
    pub(super) fn carry_draft_model(&mut self, from: CardId, to: CardId) {
        let live = match self.cards.get(&from) {
            Some(CardRuntime::Chat(runtime)) => runtime.draft_model(),
            _ => self
                .chat_ui
                .parked
                .get(&from)
                .and_then(|runtime| runtime.draft_model()),
        };
        if let Some(model) = live.or_else(|| self.chat_ui.draft_models.remove(&from)) {
            self.chat_ui.draft_models.insert(to, model);
        }
    }

    /// A live or starting conversation no authoritative view has ever listed.
    pub(super) fn chat_runs_unobserved_by_peers(&self, card: CardId) -> bool {
        let runtime = match self.cards.get(&card) {
            Some(CardRuntime::Chat(runtime)) => Some(runtime.as_ref()),
            _ => self.chat_ui.parked.get(&card).map(Box::as_ref),
        };
        !self.shared_views.has_observed_chat(card)
            && (self.chat_start_pending(card)
                || runtime.is_some_and(|runtime| {
                    runtime.handle().is_some() && !runtime.disconnected && !runtime.snapshot.exited
                }))
    }

    pub(super) fn can_rekey_shared_terminal_draft(&self, alias: CardId, canonical: CardId) -> bool {
        !self.chat_ui.phases.contains_key(&alias)
            && !self.chat_ui.parked.contains_key(&alias)
            && !self.shared_chat_has_local_work(canonical)
    }

    pub(super) fn rekey_shared_terminal_draft(&mut self, alias: CardId, canonical: CardId) -> bool {
        if !self.can_rekey_shared_terminal_draft(alias, canonical) {
            return false;
        }
        if let Some(attachments) = self.chat_ui.draft_attachments.remove(&alias) {
            self.chat_ui
                .draft_attachments
                .insert(canonical, attachments);
        }
        if let Some(draft) = self.chat_ui.drafts.remove(&alias) {
            self.chat_ui.drafts.insert(canonical, draft);
        }
        if let Some(model) = self.chat_ui.draft_models.remove(&alias) {
            self.chat_ui.draft_models.insert(canonical, model);
        }
        true
    }

    /// Whether chat `card` has more under way than a draft: a start, a
    /// parked runtime, a send, or a close from another window.
    pub(super) fn chat_alias_busy(&self, card: CardId) -> bool {
        let runtime = match self.cards.get(&card) {
            Some(CardRuntime::Chat(runtime)) => Some(runtime.as_ref()),
            _ => self.chat_ui.parked.get(&card).map(Box::as_ref),
        };
        self.chat_ui.phases.contains_key(&card)
            || self.chat_ui.parked.contains_key(&card)
            || runtime.is_some_and(|runtime| {
                runtime.closed_elsewhere || runtime.transition_blocker().is_some()
            })
    }

    /// Drops the saved text and attachments of chat `card`, which is going.
    pub(super) fn forget_saved_chat_draft(&mut self, card: CardId) {
        self.forget_saved_draft_echo(card);
        self.chat_ui.drafts.remove(&card);
        self.chat_ui.draft_attachments.remove(&card);
        self.chat_ui.recovered_draft_selections.remove(&card);
    }

    /// Drops the old transcript evidence while keeping the composer's contents.
    fn forget_saved_draft_echo(&mut self, card: CardId) {
        self.chat_ui.draft_deliveries.remove(&card);
        self.chat_ui.sending_on_close.remove(&card);
        self.chat_ui.started_elsewhere.remove(&card);
    }

    /// Moves the unsent text and attachments of chat `from`, about to be
    /// retired, to chat `to`, whose own draft is empty.
    pub(super) fn move_unsent_chat(&mut self, from: CardId, to: CardId) {
        self.stash_unsent_chat(from);
        self.chat_ui.recovered_draft_selections.remove(&from);
        if let Some(held) = self.chat_ui.held_for_update.remove(&from) {
            self.chat_ui
                .held_for_update
                .entry(to)
                .or_default()
                .extend(held);
        }
        let delivery = self.chat_ui.draft_deliveries.remove(&from);
        let text = self.chat_ui.drafts.remove(&from);
        let attachments = self.chat_ui.draft_attachments.remove(&from);
        if let Some(CardRuntime::Chat(runtime)) = self.cards.get_mut(&to) {
            if let Some(text) = text {
                runtime.replace_draft(text_editor::Content::with_text(&text));
            }
            if let Some(attachments) = attachments {
                runtime.replace_attachments(attachments);
            }
            if let Some(delivery) = delivery.filter(|delivery| {
                delivery.matches_session(&runtime.session)
                    && delivery.matches_draft(&runtime.composer.text())
            }) {
                runtime.await_draft_echo(DraftEcho::Repeat(delivery));
            }
            return;
        }
        if let Some(text) = text {
            self.chat_ui.draft_deliveries.remove(&to);
            self.chat_ui.recovered_draft_selections.remove(&to);
            if let Some(delivery) = delivery {
                self.chat_ui.draft_deliveries.insert(to, delivery);
            }
            self.chat_ui.drafts.insert(to, text);
        }
        if let Some(attachments) = attachments {
            self.chat_ui.draft_attachments.insert(to, attachments);
        }
    }

    pub(super) fn shared_chat_detach(&mut self, card: CardId) {
        self.forget_routing_send(card);
        // Dropping a phase also fences a late attachment result. Unlike
        // abandoned creator starts, it grants no authority to close an actor.
        self.chat_ui.phases.remove(&card);
        self.chat_ui.first_send_rollbacks.remove(&card);
        self.forget_settled_reopening_checkpoint(card);
        self.release_draft_start_capture(card);
        self.chat_ui.parked.remove(&card);
        self.observe_agent_activity_for_card(card, None);
    }

    pub(super) fn chat_forget(&mut self, card: CardId) {
        self.forget_routing_send(card);
        self.chat_ui.fresh_starts.remove(&card);
        self.chat_ui.deferred_pane_resumes.remove(&card);
        self.chat_ui.first_send_rollbacks.remove(&card);
        self.chat_ui.completed_queues.remove(&card);
        self.forget_settled_reopening_checkpoint(card);
        self.dictation_forget(card);
        self.chat_ui.explicit_starts.remove(&card);
        self.chat_ui.capacity_offers.remove(&card);
        self.release_draft_start_capture(card);
        self.stash_unsent_chat(card);
        self.chat_ui.phases.remove(&card);
        self.reattach_forget(card);
        self.observe_agent_activity_for_card(card, None);
    }

    /// Keeps what the reader is composing in draft `card`, whose conversation
    /// another window replaced, for the composer that opens in its place, and
    /// whether its text may only repeat the first message of a conversation
    /// started from it.
    pub(super) fn carry_unsent_chat(&mut self, card: CardId, started: bool) {
        self.stash_unsent_chat(card);
        self.forget_saved_draft_echo(card);
        if started && self.chat_is_draft(card) {
            self.chat_ui.started_elsewhere.insert(card);
        }
    }

    /// Holds a window-local choice through attachment to a confirmed first
    /// send. An unstarted projection can also be a later fresh conversation,
    /// so it cannot adopt the previous allocation's model on its own.
    pub(super) fn carry_unsent_chat_to_shared(&mut self, card: CardId, session: &chat::Session) {
        let started = !session.is_unstarted();
        let follows_start = started
            && matches!(self.cards.get(&card), Some(CardRuntime::Chat(runtime))
            if self.workspace_model.chat_pane_keeps_draft(card, &runtime.session, session));
        self.carry_unsent_chat(card, started);
        if started
            && let Some(model) = self.chat_ui.draft_models.get_mut(&card)
            && Self::shared_chat_succeeds_draft_model(&self.workspace_model, card, model, session)
        {
            model.session = session.id;
        }
        if follows_start {
            self.chat_ui.peer_started.insert(card, session.id);
        }
    }

    fn shared_chat_succeeds_draft_model(
        workspace: &crate::workspace_model::WorkspaceModel,
        card: CardId,
        model: &ChatDraftModel,
        session: &chat::Session,
    ) -> bool {
        model.session != session.id
            && model.provider == session.launch.provider
            && workspace.views.iter().any(|view| {
                view.chat_pane_successions.contains(
                    &crate::workspace_model::views::ChatPaneSuccession {
                        pane: card,
                        previous: model.session,
                        current: session.id,
                    },
                )
            })
    }

    /// Captures the unsent text and attachments of `card`'s chat runtime, which is
    /// about to be dropped while the card lives on, so whatever runtime the
    /// card builds next opens with them rather than losing them.
    pub(super) fn stash_unsent_chat(&mut self, card: CardId) {
        self.checkpoint_card_recovered_prompts(card);
        if let Some(CardRuntime::Chat(runtime)) = self.cards.get_mut(&card) {
            self.chat_ui.recovered_draft_selections.remove(&card);
            runtime.restore_exited_queue();
            if let Some(receipt) = &runtime.restored_queue {
                self.chat_ui.restored_queues.insert(card, receipt.clone());
            }
            if let Some(notice) = runtime.restored_waiting {
                self.chat_ui.restored_draft_queues.insert(card, notice);
            } else {
                self.chat_ui.restored_draft_queues.remove(&card);
            }
            // A peer's start can still return to its draft. Keep the saved
            // choice until that draft can check its identity again.
            if let Some(model) = runtime.draft_model() {
                self.chat_ui.draft_models.insert(card, model);
            } else if !runtime.session.is_unstarted()
                && (self.chat_ui.peer_started.get(&card) != Some(&runtime.session.id)
                    || runtime
                        .handle()
                        .is_some_and(|handle| handle.has_accepted_user_input()))
            {
                self.chat_ui.draft_models.remove(&card);
            }
            let (draft, attachments) = runtime.persistent_draft();
            if let Some(delivery) = runtime.pending_draft_delivery(&draft, &attachments) {
                self.chat_ui.draft_deliveries.insert(card, delivery.clone());
            } else {
                self.chat_ui.draft_deliveries.remove(&card);
            }

            if attachments.is_empty() {
                self.chat_ui.draft_attachments.remove(&card);
            } else {
                self.chat_ui.draft_attachments.insert(card, attachments);
            }
            if draft.is_empty() {
                self.chat_ui.drafts.remove(&card);
            } else {
                self.chat_ui.drafts.insert(card, draft);
            }
        }
    }

    /// A first save that will not start its provider may still have
    /// committed B. Queue the B -> A replacement behind it, so storage
    /// converges on the conversation the composer still shows, including
    /// settings changed while saving: when B never landed, storage already
    /// holds A and the replacement is an idempotent no-op. The prompt and
    /// image captures are released with the checkpoint.
    fn release_draft_start_capture(&mut self, card: CardId) {
        let Some(pending) = self.chat_ui.draft_checkpoints.remove(&card) else {
            return;
        };
        let Some(current) = self.card_state(card).and_then(|state| match &state.kind {
            CardKind::Chat(source)
                if state.existence.is_open() && source.id == pending.source.id =>
            {
                Some(source.clone())
            }
            _ => None,
        }) else {
            return;
        };
        let same_writer = self.session.as_ref().is_some_and(|writer| {
            pending
                .writer
                .ptr_eq(&Arc::downgrade(&writer.operation_store()))
        });
        if !same_writer {
            return;
        }
        let snapshot = self.persistent_workspace();
        self.record_shared_chat_identities();
        let offer = self.snapshot_offer(snapshot, true);
        if let Some(writer) = self.session.as_ref() {
            let accepted = writer
                .offer_chat_identity(card, pending.candidate.id, current, offer)
                .is_ok();
            self.snapshot_offer_answered(accepted);
        }
    }
    /// Forgets a chat runtime whose card is going away for good.
    ///
    /// The difference from `chat_forget` is the draft: a card that is about to
    /// be tombstoned will never build a runtime under that id again, so
    /// stashing its unsent text would pin the string for the lifetime of the
    /// process with nothing able to read it back.
    pub(super) fn chat_discard(&mut self, card: CardId) {
        // What it leaves running is given up on its device after it has
        // left its channel.
        self.remember_closing_card_device(card);
        self.chat_ui.default_chats.remove(&card);
        self.chat_ui.peer_started.remove(&card);
        // A late preparation answer for it then finds nothing to start.
        self.forget_reopening(card);
        // A start still in flight is not dropped with the card: whatever it
        // leaves in the daemon is given up when it answers, as for a close.
        match self.chat_ui.phases.remove(&card) {
            Some(Phase::Starting(attempt)) => {
                if attempt.reopening_admission.is_none() {
                    self.chat_ui
                        .abandoned
                        .insert(attempt.target, attempt.session);
                }
            }
            Some(Phase::Closing { target, .. }) => {
                if let Some(session) = self.chat_return_session(card) {
                    self.chat_ui.abandoned.insert(target, session);
                }
            }
            _ => {}
        }
        self.chat_forget(card);
        self.forget_saved_chat_draft(card);
        self.chat_ui.draft_models.remove(&card);
        self.chat_ui.held_for_start.remove(&card);
        self.chat_ui.held_for_update.remove(&card);
        self.chat_ui.resuming_on_attach.remove(&card);
        self.chat_ui.waiting.remove(&card);
        self.chat_ui.restored_queues.remove(&card);
        self.chat_ui.restored_draft_queues.remove(&card);
        self.chat_ui.confirmed_losses.remove(&card);
        self.chat_ui.parked.remove(&card);
        self.chat_ui.fresh_offers.remove(&card);
        self.chat_ui.blocked_starts.remove(&card);
        self.chat_ui.blocked_details.remove(&card);
        self.clear_chat_account_recovery(card);
    }
    pub(super) fn chat_capacity_guidance(&self, card: CardId) -> Option<&'static str> {
        (self.chat_ui.capacity_offers.contains(&card)
            && !self.chat_start_pending(card)
            && matches!(
                self.card_state(card).map(|state| &state.kind),
                Some(CardKind::Chat(_))
            ))
        .then_some(CAPACITY_GUIDANCE)
    }

    /// Whether retrying this card's start would only meet the refusal it has
    /// already met. One that waits on the update restore stands only while
    /// the daemon says it does.
    pub(super) fn chat_retry_blocked(&self, card: CardId) -> bool {
        let stands = |reopen: blocked_recovery::Reopen| {
            reopen != blocked_recovery::Reopen::UpdateRecovery
                || self.chat_ui.update_recovery.wait.holds()
        };
        match self.cards.get(&card) {
            Some(CardRuntime::Chat(runtime)) => runtime.start_blocked.is_some_and(stands),
            _ => self
                .chat_ui
                .blocked_starts
                .get(&card)
                .is_some_and(|blocked| {
                    stands(blocked.reopen)
                        && self.card_state(card).is_some_and(|state| {
                            matches!(&state.kind, CardKind::Chat(current) if *current == blocked.source)
                        })
                }),
        }
    }

    pub(super) fn chat_start_pending(&self, card: CardId) -> bool {
        // A first message held for its channel starts once that loads.
        self.chat_start_in_flight(card)
            || self.first_send_held(card)
            || self.chat_ui.fresh_starts.contains_key(&card)
            || self.chat_ui.first_send_rollbacks.contains_key(&card)
    }
    /// Whether `card` has a start under way that removing it must wait out.
    /// A reopened conversation still being prepared starts once that ends.
    /// A first message held for its channel has started nothing: it stays
    /// with its draft, and is waited out like any start once released.
    pub(super) fn chat_start_in_flight(&self, card: CardId) -> bool {
        self.chat_ui.phases.contains_key(&card) || self.reopen_preparing(card)
    }
    /// Why the daemon cannot host `card`'s `conversation` yet, when this
    /// window knows it cannot: nothing has run the conversation, or this
    /// window is still starting or attaching it. A pane exists from the
    /// moment it is opened, but the daemon registers its chat only once the
    /// provider has started, so asking it about the conversation before then
    /// is refused as a conversation it does not host. `None` once the daemon
    /// has answered this window's start or attachment with the conversation,
    /// and whenever this window cannot tell, as for a chat whose start
    /// failed.
    pub(in crate::app) fn chat_unhosted(
        &self,
        card: CardId,
        conversation: TerminalId,
    ) -> Option<Unhosted> {
        let starting = self.chat_start_pending(card);
        match self.cards.get(&card) {
            // A connection that was lost and is being made again may reach a
            // daemon that has not restored the chat yet.
            Some(CardRuntime::Chat(runtime))
                if runtime.session.id == conversation
                    && runtime.handle().is_some()
                    && !(starting && runtime.disconnected) =>
            {
                None
            }
            Some(CardRuntime::Chat(runtime))
                if runtime.is_draft() && runtime.queued.is_none() && !starting =>
            {
                Some(Unhosted::Unstarted)
            }
            // A pane awaiting admission may wait there until the reader acts,
            // and the daemon often hosts its conversation meanwhile.
            Some(CardRuntime::Chat(runtime))
                if runtime.handle().is_none() && !runtime.awaiting_admission() =>
            {
                Some(Unhosted::Starting)
            }
            // A start for a conversation other than the one the runtime is
            // connected to, a reconnection, or a start with no chat runtime
            // yet, as a saved conversation's while it reopens.
            _ if starting => Some(Unhosted::Starting),
            _ => None,
        }
    }
    /// Whether `card` has begun starting its conversation, as opposed to
    /// waiting for that start to be allowed.
    #[cfg(test)]
    pub(super) fn chat_start_began(&self, card: CardId) -> bool {
        self.chat_ui.phases.contains_key(&card)
    }
    /// The attempt `card`'s conversation is starting under, if it is.
    #[cfg(test)]
    pub(super) fn chat_start_attempt(&self, card: CardId) -> Option<Target> {
        match self.chat_ui.phases.get(&card) {
            Some(Phase::Starting(attempt)) => Some(attempt.target),
            _ => None,
        }
    }
    #[cfg(test)]
    pub(super) fn chat_error(&self, card: CardId) -> Option<&str> {
        match self.cards.get(&card) {
            Some(CardRuntime::Chat(runtime)) => runtime.error.as_deref(),
            _ => None,
        }
    }
    #[cfg(test)]
    pub(super) fn chat_composer_text(&self, card: CardId) -> Option<String> {
        match self.cards.get(&card) {
            Some(CardRuntime::Chat(runtime)) => Some(runtime.composer.text()),
            _ => None,
        }
    }
    /// Unsent text held for a card that has no chat runtime.
    #[cfg(test)]
    pub(super) fn held_chat_draft(&self, card: CardId) -> Option<&str> {
        self.chat_ui.drafts.get(&card).map(String::as_str)
    }
    /// Whether the conversation `id` goes back to what still runs, its pane
    /// to say why the daemon refused to stop it once it attaches.
    #[cfg(test)]
    pub(super) fn chat_refusal_to_show(&self, id: TerminalId) -> bool {
        self.chat_ui.refusals_to_show.contains_key(&id) && self.chat_ui.close_refused.contains(&id)
    }
    /// Attachments held for a card that has no chat runtime.
    #[cfg(test)]
    pub(super) fn held_chat_attachments(&self, card: CardId) -> &[Attachment] {
        self.chat_ui
            .draft_attachments
            .get(&card)
            .map_or(&[], Vec::as_slice)
    }
    /// A shared echo may arrive before a starting chat has a runtime. Only
    /// the exact attempted descriptor reserves that attachment; a canonical
    /// replacement must still be allowed to supersede it.
    pub(super) fn chat_start_matches(&self, card: CardId, session: &chat::Session) -> bool {
        matches!(self.chat_ui.phases.get(&card), Some(Phase::Starting(attempt)) if &attempt.session == session)
    }
    /// Whether `session` is the conversation an unfinished resume of `card`
    /// is starting in place of the one the card holds.
    pub(super) fn chat_resume_in_flight(&self, card: CardId, session: &chat::Session) -> bool {
        matches!(self.chat_ui.phases.get(&card), Some(Phase::Starting(attempt)) if chat::is_retained_resume_commit(&attempt.session, session))
    }

    /// The daemon may publish a managed pane's new surface before replying.
    /// Let the window that requested the switch finish its own attachment and
    /// move the draft. Other windows can project the committed surface now.
    pub(super) fn chat_handoff_in_flight(&self, card: CardId, incoming: &CardKind) -> bool {
        let current = self.card_state(card).map(|state| &state.kind);
        match (self.chat_ui.phases.get(&card), current, incoming) {
            (
                Some(Phase::Returning { local: None, .. }),
                Some(CardKind::Chat(source)),
                CardKind::Terminal(terminal),
            ) => {
                let mut launch = source.launch.clone();
                if launch.session_id.is_none()
                    && let Some(CardRuntime::Chat(runtime)) = self.cards.get(&card)
                {
                    launch.session_id = runtime
                        .handle()
                        .and_then(|handle| handle.snapshot().session_id.clone());
                }
                source.proof.is_some()
                    && source.proof == terminal.continuity.live_proof()
                    && launch.resumes_in_terminal(&terminal.launch)
            }
            (
                Some(Phase::Starting(attempt)),
                Some(CardKind::Terminal(terminal)),
                CardKind::Chat(successor),
            ) => {
                attempt.session.terminal.as_deref().is_some_and(|source| {
                    source.id == terminal.id
                        && source.launch == terminal.launch
                        && source.continuity.live_proof().is_some_and(|proof| {
                            successor.proof.as_ref() == Some(&proof)
                                && terminal
                                    .continuity
                                    .live_proof()
                                    .is_none_or(|current| current == proof)
                        })
                }) && successor.id == terminal.id
                    && successor.launch.provider == attempt.session.launch.provider
            }
            _ => false,
        }
    }
    /// Whether a card that could not put its saved conversation back on screen
    /// should offer to start a new one in the same place.
    ///
    /// A failed card carries the offer itself because its start never built a
    /// runtime to hold it; a card whose provider exited after starting asks
    /// its runtime instead.
    pub(super) fn chat_offers_fresh_conversation(&self, card: CardId) -> bool {
        if self.chat_start_pending(card)
            || self.pane_transfer_pending(card)
            || self
                .card_state(card)
                .is_none_or(|state| !state.existence.is_open())
        {
            return false;
        }
        let offered = match self.cards.get(&card) {
            Some(CardRuntime::Chat(runtime)) => {
                // A paste or attachment still arriving only disables Fresh in
                // place (see `stopped`); withdrawing the offer would swap the
                // primary button for Close under the pointer.
                runtime.offers_fresh_conversation()
                    && self.card_state(card).is_some_and(|state| matches!(&state.kind, CardKind::Chat(current) if current == &runtime.session || current == &runtime.return_session()))
            }
            _ => {
                (self
                    .chat_ui
                    .blocked_starts
                    .get(&card)
                    .is_some_and(|blocked| blocked.reopen.offers_fresh())
                    && self.chat_retry_blocked(card))
                    || self.chat_ui.fresh_offers.contains(&card)
            }
        };
        offered
            && self.chat_return_session(card).is_some_and(|source| {
                // A typed Fresh offer may refer to an unnamed converted CLI.
                // Only an unknown permanent refusal needs a named saved source.
                (source.launch.session_id.is_some() || !self.chat_retry_blocked(card))
                    && source.fresh_start().is_some()
                    && !self.chat_runs_as_open_agent(card, &source)
            })
    }
    /// An open agent's pane belongs to that agent: closing its conversation
    /// retires the agent and removes the pane, so Fresh has no card to start
    /// in. Close is that pane's recovery.
    fn chat_runs_as_open_agent(&self, card: CardId, source: &chat::Session) -> bool {
        let managed = crate::model::AgentId::from_uuid(card.as_uuid());
        self.workspace_model.agents.iter().any(|agent| {
            !agent.closed
                && (agent.id == managed
                    || agent
                        .session
                        .as_ref()
                        .is_some_and(|owner| owner.id() == source.id))
        })
    }
    /// The conversation `source`, card `card`'s descriptor, is when its open
    /// agent holds the ID the card lacks and nothing else of the two differs:
    /// the same actor, proof and launch. The ID comes from the agent record.
    fn open_agent_conversation(
        &self,
        card: CardId,
        source: &chat::Session,
    ) -> Option<chat::Session> {
        if source.launch.session_id.is_some() {
            return None;
        }
        let managed = crate::model::AgentId::from_uuid(card.as_uuid());
        self.workspace_model
            .agents
            .iter()
            .find_map(|agent| match &agent.session {
                Some(crate::agent_execution::HostedSession::Chat(saved))
                    if !agent.closed
                        && (agent.id == managed || saved.id == source.id)
                        && chat::is_first_stable_identity_update(source, saved) =>
                {
                    Some(saved.clone())
                }
                _ => None,
            })
    }

    pub(super) fn chat_fork_target(&self, card: CardId) -> Option<Target> {
        if self.workspace_holds_chat_start(card) {
            return None;
        }
        let Some(CardRuntime::Chat(runtime)) = self.cards.get(&card) else {
            return None;
        };
        (!self.chat_start_pending(card) && runtime.can_fork(false)).then_some(runtime.target)
    }

    pub(super) fn chat_changes_target(&self, card: CardId) -> Option<Target> {
        let Some(CardRuntime::Chat(runtime)) = self.cards.get(&card) else {
            return None;
        };
        (runtime.snapshot.file_changes.total_files > 0
            || runtime.snapshot.file_changes.coverage.has_uncached_changes
            || runtime.changes.open)
            .then_some(runtime.target)
    }

    pub(super) fn chat_switch_available(&self, card: CardId) -> bool {
        match self.card_state(card).map(|state| &state.kind) {
            Some(CardKind::Chat(_)) => true,
            // Only an agent cagents can run as native chat switches to it,
            // and an ACP agent's terminal only once it names its
            // conversation: it publishes no other sign of which one it is in.
            Some(CardKind::Terminal(session)) => session
                .agent_resume_recipe()
                .or_else(|| observed_launch(session))
                .and_then(|recipe| {
                    let provider = Provider::from_program(&recipe.program)?;
                    (provider.has_native_chat()
                        && (!provider.speaks_acp()
                            || provider.resume_id(&recipe.arguments).is_some()))
                    .then_some(())
                })
                .is_some(),
            _ => false,
        }
    }
    pub(super) fn chat_switch_label(&self, card: CardId) -> &'static str {
        match self.card_state(card).map(|state| &state.kind) {
            Some(CardKind::Chat(session)) => {
                let named = match self.cards.get(&card) {
                    Some(CardRuntime::Chat(runtime)) => {
                        runtime.session.launch.session_id.is_some()
                            || runtime.snapshot.session_id.is_some()
                    }
                    _ => session.launch.session_id.is_some(),
                };
                // A conversation the provider never named has no terminal to
                // go back to, only a place to open one.
                if named {
                    "Return to terminal"
                } else {
                    "Open in terminal"
                }
            }
            _ => "Switch to native chat",
        }
    }
    /// Whether the card's switch control can act now rather than only be seen.
    ///
    /// A start, a return, or a close in flight owns the card until it answers,
    /// and a switch pressed meanwhile used to vanish without a word.
    pub(super) fn chat_switch_ready(&self, card: CardId) -> bool {
        self.chat_switch_blocker(card).is_none()
    }

    pub(super) fn workspace_holds_chat_start(&self, card: CardId) -> bool {
        self.workspace_write_held() || self.chat_has_reopening_attachment(card)
    }

    /// Says `note` in `card`'s chat pane, at its composer, where the person
    /// pressed what it answers. A card with no chat pane here says it in
    /// the status bar.
    fn say_in_chat(&mut self, card: CardId, note: impl Into<String>) {
        let note = note.into();
        match self.cards.get_mut(&card) {
            Some(CardRuntime::Chat(runtime)) => runtime.note_attempt(note),
            _ => self.status = Some(TransientNotice::warning(note)),
        }
    }

    /// Whether the project or worktree `card` works in is being removed,
    /// which starts nothing there; its chat pane says so.
    fn refuse_chat_for_deleting_card(&mut self, card: CardId) -> bool {
        let Some(reason) = self.deleting_card_reason(card) else {
            return false;
        };
        self.say_in_chat(
            card,
            format!("{reason} This conversation can't start there."),
        );
        true
    }

    /// Whether the shared workspace is still loading, which holds `card`'s
    /// change back; its chat pane says so.
    fn refuse_chat_workspace_write(&mut self, card: CardId) -> bool {
        if !self.workspace_write_held() {
            return false;
        }
        self.say_in_chat(card, WORKSPACE_HOLDS_CHANGE);
        true
    }

    fn chat_submit_blocked(&mut self, action: &Action) -> bool {
        let Some(target) = action.submission_target() else {
            return false;
        };
        if self.chat_runtime(target).is_some_and(|runtime| {
            runtime.workspace_holds_submission(self.workspace_holds_chat_start(target.card))
        }) && self.refuse_send(target)
        {
            return true;
        }
        // The button restores keyboard focus after dispatching the same
        // Submit as Enter, even if that Submit is refused.
        if matches!(action, Action::SubmitControl(..)) {
            return false;
        }
        // An opening pane may not be in the writable workspace yet.
        if (self.chat_closed_elsewhere(target.card)
            || self.chat_awaiting_admission(target.card)
            || self.chat_start_pending(target.card))
            && self.refuse_send(target)
        {
            return true;
        }
        if let Some((reason, note)) = self.chat_send_card_refusal(target.card) {
            let _ = self.decline_send(target, reason, note);
            return true;
        }
        if self.chat_runtime(target).is_none() {
            // A second press aimed at the composer a successful Send just
            // replaced, such as a double press handled together, has
            // nothing to warn about: its message went. Only a draft still
            // waiting in the card's current composer is worth a word.
            let current_holds_draft = !self.chat_start_pending(target.card)
                && matches!(
                    self.cards.get(&target.card),
                    Some(CardRuntime::Chat(runtime)) if runtime.composer_has_draft()
                );
            if current_holds_draft {
                let _ = self.decline_send(target, SendRefusal::StaleComposer, STALE_COMPOSER);
            } else {
                SendRefusal::StaleComposer.record(target.card, target.generation);
            }
            return true;
        }
        false
    }

    fn chat_send_card_refusal(&self, card: CardId) -> Option<(SendRefusal, &'static str)> {
        match self.card_state(card).map(|state| &state.existence) {
            Some(crate::model::Existence::Open) => None,
            Some(crate::model::Existence::Closing { .. }) => {
                Some((SendRefusal::PaneClosing, "The chat pane is closing."))
            }
            Some(crate::model::Existence::Closed { .. }) => {
                Some((SendRefusal::PaneClosed, "The chat pane is closed."))
            }
            None => Some((
                SendRefusal::CardStateMissing,
                "The chat pane is unavailable.",
            )),
        }
    }

    fn defer_chat_transition_until_writable(&mut self, target: Target, action: Action) -> bool {
        if !self.workspace_write_held() {
            return false;
        }
        let source = self.card_state(target.card).map(|card| card.kind.clone());
        let scope = self.draft_start_scope(target.card);
        let held = &mut self.chat_ui.held_workspace_transitions;
        if !held.iter().any(|transition| transition.target == target) {
            held.push(HeldChatTransition {
                target,
                registry: self.workspace_model.identity,
                source,
                scope,
                action,
            });
        }
        true
    }

    pub(super) fn resume_workspace_chat_transitions(&mut self) -> Task<Message> {
        if self.workspace_write_held() {
            return Task::none();
        }
        let held = std::mem::take(&mut self.chat_ui.held_workspace_transitions);
        let mut tasks = Vec::new();
        for HeldChatTransition {
            target,
            registry,
            source,
            scope,
            action,
        } in held
        {
            if self.workspace_model.identity == registry
                && self.draft_start_scope(target.card) == scope
                && self.card_state(target.card).is_some_and(|card| {
                    card.existence.is_open() && source.as_ref() == Some(&card.kind)
                })
            {
                tasks.push(self.handle_chat_ui(action));
                continue;
            }
            if self.workspace_model.identity == registry
                && self.chat_ui.abandoned.contains_key(&target)
            {
                // The person closed this pane while the receipt was held.
                // Let its existing exact retirement path settle that close.
                tasks.push(self.handle_chat_ui(action));
                continue;
            }
            self.chat_ui.finish(target, |_| true);
            self.chat_ui.abandoned.remove(&target);
            // An obsolete pane or registry cannot authorize retiring a
            // managed actor. Dropping a handle only detaches this window.
            if let Action::Ready(_, ready) | Action::ReadyAfterExitedQueue(_, _, _, ready) = action
                && let Ok(mut result) = ready.0.lock()
            {
                result.take();
            }
            if self
                .card_state(target.card)
                .is_some_and(|card| card.existence.is_open())
            {
                self.status = Some(TransientNotice::warning(
                    "The shared workspace changed. Review the conversation before trying again.",
                ));
            }
        }
        for HeldChatFork {
            target,
            registry,
            source,
            scope,
            session,
        } in std::mem::take(&mut self.chat_ui.held_workspace_forks)
        {
            if registry == self.workspace_model.identity
                && self.draft_start_scope(target.card) == scope
                && self
                    .card_state(target.card)
                    .is_some_and(|card| card.kind == source)
            {
                tasks.push(self.place_chat_fork(target, session));
            }
        }
        tasks.push(self.resume_workspace_background_reopens());
        tasks.push(self.resume_workspace_resume_actions());
        tasks.push(self.resume_workspace_reattach());
        tasks.push(self.replay_workspace_update_recovery());
        tasks.push(self.resume_workspace_queued_recoveries());
        tasks.push(self.resume_workspace_pane_layouts());
        tasks.push(self.resume_terminal_id_refills());
        Task::batch(tasks)
    }

    fn place_chat_fork(&mut self, target: Target, session: chat::Session) -> Task<Message> {
        if self.chat_runtime_mut(target).is_none()
            || self
                .card_state(target.card)
                .is_none_or(|card| !card.existence.is_open())
        {
            return Task::none();
        }
        if self.workspace_write_held() {
            let Some(source) = self.card_state(target.card).map(|card| card.kind.clone()) else {
                return Task::none();
            };
            self.chat_ui.held_workspace_forks.push(HeldChatFork {
                target,
                registry: self.workspace_model.identity,
                source,
                scope: self.draft_start_scope(target.card),
                session,
            });
            return Task::none();
        }
        let scope = if let Some(channel) = self
            .durable
            .channels
            .iter()
            .find(|channel| channel.cards.contains(&target.card))
            .map(|channel| channel.id)
        {
            self.select_channel(channel)
        } else {
            self.select_worktree(session.launch.recipe.working_directory.clone(), false)
        };
        let insert = self.insert_chat_card(session, Some(target.card), None);
        Task::batch([scope, insert])
    }

    fn waiting_workspace_chat_transition(&self, card: CardId) -> bool {
        self.chat_ui
            .held_workspace_transitions
            .iter()
            .any(|transition| transition.target.card == card)
    }
    /// The control and its handler share the reason a handoff cannot start.
    pub(super) fn chat_switch_blocker(&self, card: CardId) -> Option<Cow<'static, str>> {
        if self.workspace_holds_chat_start(card) {
            return Some(Cow::Borrowed(WAITING_FOR_WORKSPACE));
        }
        if self.pane_transfer_pending(card) {
            return Some(Cow::Borrowed(
                "This pane is moving to a channel. Wait for the move to finish before changing views.",
            ));
        }
        if let Some(phase) = self.chat_ui.phases.get(&card) {
            return Some(Cow::Borrowed(match phase {
                Phase::SavingDraft { .. } | Phase::SavingHistoryResume(_) => {
                    "Saving this conversation before connecting."
                }
                Phase::Starting(_) => {
                    "Connecting to native chat. Wait for the connection to finish."
                }
                Phase::Returning { .. } => {
                    "Returning to the terminal. Wait for the handoff to finish."
                }
                Phase::Closing { .. } => "The conversation is closing. Wait for it to finish.",
            }));
        }
        // Returning it to a terminal would retire the actor the service is
        // preparing, or reopen what nobody has confirmed can be reopened.
        if self.reopen_preparing(card) {
            return Some(Cow::Borrowed(
                "This conversation is reopening. Wait for it to connect.",
            ));
        }
        if self.reopen_failed(card) {
            return Some(Cow::Borrowed(
                "This conversation couldn't be reopened. Retry or close it first.",
            ));
        }
        let Some(state) = self
            .card_state(card)
            .filter(|state| state.existence.is_open())
        else {
            return Some(Cow::Borrowed("This pane is closed."));
        };
        if self.chat_ui.parked.contains_key(&card) {
            return None;
        }
        match &state.kind {
            CardKind::Terminal(terminal) => {
                if self.pending_terminal_spawn(card) {
                    return Some(Cow::Borrowed(
                        "This terminal is still starting. Wait for its agent to start.",
                    ));
                }
                let session = match conversion(terminal) {
                    Ok(session) => session,
                    Err(reason) => return Some(Cow::Owned(reason)),
                };
                if terminal.continuity.live_proof().is_none()
                    && !session.owns_codex_listener()
                    && crate::model::agent_recovery::fresh_recipe(&session.launch.recipe).is_none()
                {
                    Some(Cow::Borrowed(
                        "This terminal's launch options cannot be reused for a native conversation.",
                    ))
                } else {
                    None
                }
            }
            // Only while the card still names the conversation that was
            // refused: a replacement is judged on its own.
            CardKind::Chat(_) if self.unnamed_agent(card).is_some() => {
                Some(Cow::Borrowed(blocked_recovery::UNNAMED_AGENT_TERMINAL))
            }
            CardKind::Chat(_) => match self.cards.get(&card) {
                Some(CardRuntime::Chat(runtime)) => {
                    let named = runtime.connected()
                        && runtime
                            .handle()
                            .is_some_and(|handle| handle.snapshot().session_id.is_some());
                    if named {
                        runtime.handoff_blocker().map(Cow::Borrowed)
                    } else {
                        runtime.transition_blocker().map(Cow::Borrowed)
                    }
                }
                _ => None,
            },
            _ => Some(Cow::Borrowed(
                "This pane does not contain an agent conversation.",
            )),
        }
    }
    /// The conversation a chat card would return from, as current as the card
    /// knows it: the runtime's session carries the identity the provider has
    /// confirmed since the card was saved.
    fn chat_return_session(&self, card: CardId) -> Option<chat::Session> {
        if let Some(CardRuntime::Chat(runtime)) = self.cards.get(&card) {
            return Some(runtime.return_session());
        }
        if let Some(runtime) = self.chat_ui.parked.get(&card) {
            return Some(runtime.return_session());
        }
        match self.card_state(card).map(|state| &state.kind) {
            Some(CardKind::Chat(session)) => Some(session.clone()),
            _ => None,
        }
    }
    /// Says that the chat in `card` stays where it is, and why.
    fn report_return_failed(&mut self, card: CardId, reason: String) -> Task<Message> {
        let pane = self
            .notice_pane_name(card)
            .unwrap_or_else(|| "a conversation".to_owned());
        self.status = Some(
            TransientNotice::error(format!("Could not return {pane} to a terminal."))
                .with_details(reason)
                .with_key(NoticeKey::ChatReturn(card))
                .answering_request(),
        );
        cosmic::task::message(Message::ChromeUi(chrome_ui::Action::ShowNoticesFor(card)))
    }

    /// Says why a terminal stayed a terminal. A refusal the reader can clear
    /// by acting in the terminal, such as an agent with no conversation yet,
    /// is a step to take rather than a fault: nothing was lost or stopped.
    fn report_switch_failed(
        &mut self,
        card: CardId,
        reason: impl Into<String>,
        recovery: chat::Recovery,
    ) -> Task<Message> {
        self.chat_ui.fresh_offers.remove(&card);
        let pane = self
            .notice_pane_name(card)
            .unwrap_or_else(|| "a terminal".to_owned());
        let notice = if recovery == chat::Recovery::Retry {
            TransientNotice::warning(format!("{pane} can't switch to native chat yet."))
        } else {
            TransientNotice::error(format!("Could not switch {pane} to native chat."))
        };
        self.report_notice(
            notice
                .with_details(reason)
                .with_key(NoticeKey::ChatAttach(card))
                .answering_request(),
        );
        cosmic::task::message(Message::ChromeUi(chrome_ui::Action::ShowNoticesFor(card)))
    }
    /// Whether this terminal is being switched to native chat.
    pub(super) fn terminal_switch_pending(&self, card: CardId) -> bool {
        matches!(self.chat_ui.phases.get(&card), Some(Phase::Starting(_)))
            && matches!(
                self.card_state(card).map(|state| &state.kind),
                Some(CardKind::Terminal(_))
            )
    }
    /// Shown over a terminal while it is being switched to native chat, which
    /// can take as long as the daemon does to answer.
    #[cfg(test)]
    pub(super) fn terminal_switch_progress(
        &self,
        card: CardId,
    ) -> Option<Element<'static, Message>> {
        self.terminal_switch_pending(card)
            .then(terminal_switch_progress_view)
    }
    pub(super) fn chat_has_parked_runtime(&self, card: CardId) -> bool {
        self.chat_ui.parked.contains_key(&card)
    }
    pub(super) fn parked_chat_restart_blocker(&self) -> Option<&'static str> {
        self.chat_ui
            .parked
            .values()
            .find_map(|runtime| runtime.restart_blocker())
    }
    /// The conversation a close of `card` would stop while it is working, and
    /// whether that is known. This window may be unable to tell: it is still
    /// attaching, failed to attach to a start made elsewhere, or still holds
    /// the draft that start came from.
    pub(super) fn chat_working_session(&self, card: CardId) -> Option<(TerminalId, bool)> {
        let Some(CardKind::Chat(session)) = self.card_state(card).map(|state| &state.kind) else {
            return None;
        };
        let pending = self.chat_start_pending(card);
        // A return already under way has given the conversation up; closing
        // only says not to keep its terminal.
        if (session.is_unstarted() && !pending)
            || self.chat_close_owned(card)
            || self.chat_closed_elsewhere(card)
            || matches!(
                self.chat_ui.phases.get(&card),
                Some(Phase::Returning { .. })
            )
        {
            return None;
        }
        // A window sending its own first message knows what it just started.
        if session.is_unstarted() {
            return Some((session.id, true));
        }
        let certain = match self.cards.get(&card) {
            // The handle's snapshot, not the runtime's copy: that one is only
            // refreshed while the pane is on screen, and a tab can be closed
            // without ever being shown.
            Some(CardRuntime::Chat(runtime)) if runtime.connected() && !pending => {
                let snapshot = runtime.handle()?.snapshot();
                match snapshot.activity() {
                    crate::agent::ActivityState::Working
                    | crate::agent::ActivityState::Waiting
                    | crate::agent::ActivityState::Approval
                    | crate::agent::ActivityState::Question
                    | crate::agent::ActivityState::Plan => true,
                    crate::agent::ActivityState::Unknown => return None,
                    // The provider says nothing of what it has not been handed.
                    crate::agent::ActivityState::Idle if runtime.message_on_its_way() => true,
                    // Nor can one that has not come up yet say it is idle.
                    crate::agent::ActivityState::Idle
                        if !snapshot.ready && snapshot.error.is_none() =>
                    {
                        false
                    }
                    crate::agent::ActivityState::Idle => return None,
                }
            }
            // A pane that lost its connection or provider says so already, and
            // closing is how the reader clears it.
            Some(CardRuntime::Chat(runtime))
                if runtime.disconnected
                    || runtime
                        .handle()
                        .is_some_and(|handle| handle.snapshot().exited) =>
            {
                return None;
            }
            Some(CardRuntime::Chat(_)) => false,
            Some(CardRuntime::Loading) if pending => false,
            Some(CardRuntime::Failed(_)) if self.chat_ui.peer_started.contains_key(&card) => false,
            _ => return None,
        };
        Some((session.id, certain))
    }

    /// The first message this window is still sending, which closing would
    /// discard.
    pub(super) fn chat_first_message_on_its_way(&self, card: CardId) -> Option<String> {
        match self.cards.get(&card) {
            Some(CardRuntime::Chat(runtime)) => runtime
                .queued
                .as_ref()
                .map(|queued| queued.prompt.text().to_owned()),
            _ => None,
        }
    }

    /// Whether closing or a close-after-return already owns this card.
    pub(super) fn chat_close_owned(&self, card: CardId) -> bool {
        matches!(
            self.chat_ui.phases.get(&card),
            Some(
                Phase::Closing { restart: None, .. }
                    | Phase::Returning {
                        close_requested: true,
                        ..
                    }
            )
        )
    }

    /// Closes a chat card, in whatever state its conversation is.
    ///
    /// The card leaves at once. What the conversation holds in the daemon is
    /// given up by the daemon using the captured conversation, and for a
    /// start or restart still in flight, when that request answers. Nothing a
    /// conversation can be doing - never started, connecting, failed,
    /// disconnected, or live - keeps its card on screen.
    ///
    /// The pane closes with the identity the provider last confirmed, so
    /// reopening it resumes that conversation. A close the daemon refuses is
    /// reported afterwards, with a way to reopen the conversation it left
    /// running (see `background_close`); once a conversation has been refused,
    /// its next close waits for the daemon instead, so a second refusal stays
    /// on the pane with whatever it can end.
    /// Two other cases wait for a daemon answer: a return to the terminal
    /// already under way closes the card as soon as it lands, and a chat parked
    /// behind its source terminal closes before that terminal's own close, so
    /// the terminal's close never races the actor that owns it.
    pub(super) fn begin_chat_close(&mut self, card: CardId) -> Task<Message> {
        self.chat_ui.deferred_pane_resumes.remove(&card);
        self.clear_close_refusal(card);
        if let Some(closed) = self.close_fenced_card(card) {
            return closed;
        }
        if self.chat_awaiting_admission(card) {
            return self.remove_chat_card(card, None).unwrap_or_else(Task::none);
        }
        // A reopened conversation still being prepared has started nothing
        // from this pane, so closing it leaves the conversation as it was
        // before the reopen; the preparation's answer is then ignored.
        if self.reopen_pending(card) {
            return self.remove_chat_card(card, None).unwrap_or_else(Task::none);
        }
        if self.pane_transfer_pending(card) {
            self.status = Some(TransientNotice::warning(
                "This pane is moving to a channel. Wait for the move to finish before closing it.",
            ));
            return Task::none();
        }
        if matches!(
            self.chat_ui.phases.get(&card),
            Some(Phase::Closing { restart: None, .. })
        ) {
            return Task::none();
        }
        // Its questions are answered, so "Close and end agent" ends what it
        // said still runs before the card goes.
        if let Some(ending) = self.end_unnamed_agent_before_close(card) {
            return ending;
        }
        if !self.prepare_shared_removal(card) {
            return Task::none();
        }
        if let Some(Phase::Returning {
            target,
            close_requested,
            ..
        }) = self.chat_ui.phases.get_mut(&card)
        {
            *close_requested = true;
            let target = *target;
            if let Some(index) = self
                .chat_ui
                .held_workspace_transitions
                .iter()
                .position(|held| {
                    held.target == target && held.registry == self.workspace_model.identity
                })
            {
                let held = self.chat_ui.held_workspace_transitions.remove(index);
                if self.draft_start_scope(card) == held.scope
                    && self
                        .card_state(card)
                        .is_some_and(|state| held.source.as_ref() == Some(&state.kind))
                {
                    return self.handle_chat_ui(held.action);
                }
                self.chat_ui
                    .finish(target, |phase| matches!(phase, Phase::Returning { .. }));
                return self.begin_chat_close(card);
            }
            return Task::none();
        }
        // Only a live conversation is ever parked behind its terminal.
        if let Some(runtime) = self.chat_ui.parked.get(&card)
            && let Some(handle) = runtime.handle().cloned()
        {
            let target = runtime.target;
            if self.chat_ui.phases.contains_key(&card) {
                return Task::none();
            }
            self.chat_ui.phases.insert(
                card,
                Phase::Closing {
                    target,
                    restart: None,
                },
            );
            return cosmic::task::future(async move {
                let result = tokio::task::spawn_blocking(move || handle.close())
                    .await
                    .map_err(|error| error.to_string())
                    .and_then(|result| result);
                Message::ChatUi(Action::CloseFinished(target, result))
            });
        }
        if !self
            .card_state(card)
            .is_some_and(|state| state.existence.is_open())
        {
            return Task::none();
        }
        let Some(session) = self.chat_return_session(card) else {
            return Task::none();
        };
        // A pane closing before it attached to what still ran no longer
        // goes back to it: closing it settles that conversation anew, so a
        // later reopen doesn't take it to be running.
        if !matches!(self.cards.get(&card), Some(CardRuntime::Chat(runtime)) if runtime.connected())
        {
            self.chat_ui.refusals_to_show.remove(&session.id);
        }
        // A reopen still waiting for its conversation to stop holds nothing
        // of its own: it leaves, and the stop it waited on carries on.
        if self.holds_reopen(card) {
            self.release_held_reopen(card);
            return self.remove_chat_card(card, None).unwrap_or_else(Task::none);
        }
        // Capture the retirement capability before the synchronous removal
        // drops the surface. In-flight operations move to the detached ledger
        // only after commit succeeds, and retire when their own answer lands.
        let pending = self.chat_ui.phases.contains_key(&card);
        if !pending && self.chat_ui.close_refused.contains(&session.id) {
            let handle = match self.cards.get(&card) {
                Some(CardRuntime::Chat(runtime)) if runtime.connected() => runtime
                    .handle()
                    .filter(|handle| !handle.snapshot().exited)
                    .cloned(),
                _ => None,
            };
            let target = self.chat_ui.next_target(card);
            self.chat_ui.phases.insert(
                card,
                Phase::Closing {
                    target,
                    restart: None,
                },
            );
            let endpoint = self.card_close_endpoint(card);
            return cosmic::task::future(async move {
                let saved = session.clone();
                let result = tokio::task::spawn_blocking(move || {
                    close_conversation(endpoint, handle, Some(saved))
                })
                .await
                .map_err(|error| error.to_string())
                .and_then(|result| result);
                Message::ChatUi(Action::HeldCloseFinished(target, Box::new(session), result))
            });
        }
        let title = self
            .card_state(card)
            .map(|state| self.card_display_title(state).to_owned());
        // Its device, read while the pane is still in its channel.
        let device = self.card_device(card);
        let Some(remove) = self.remove_chat_card(card, None) else {
            return Task::none();
        };
        // The descriptor the pane closes with is what reopening resumes. It
        // goes in once the removal has been taken from the pane its views
        // hold, which they would refuse as another source.
        self.install_closing_identity(card, &session);
        let retire = if pending {
            Task::none()
        } else {
            self.close_chat_in_background(card, session, title.unwrap_or_default(), device)
        };
        Task::batch([retire, remove])
    }

    /// Gives up a conversation in the background; see [`retire_conversation`].
    fn retire_chat(
        &mut self,
        card: CardId,
        handle: Option<Arc<ClientHandle>>,
        session: Option<chat::Session>,
    ) -> Task<Message> {
        self.end_chat(card, handle, session, retire_conversation)
    }

    fn end_chat(
        &mut self,
        card: CardId,
        handle: Option<Arc<ClientHandle>>,
        session: Option<chat::Session>,
        end: ConversationEnd,
    ) -> Task<Message> {
        let target = self.chat_ui.next_target(card);
        self.end_chat_at(target, handle, session, end)
    }

    fn end_chat_at(
        &mut self,
        target: Target,
        handle: Option<Arc<ClientHandle>>,
        session: Option<chat::Session>,
        end: ConversationEnd,
    ) -> Task<Message> {
        self.chat_ui.retiring.insert(target);
        let endpoint = self.card_close_endpoint(target.card);
        cosmic::task::future(async move {
            let result = tokio::task::spawn_blocking(move || end(endpoint, handle, session))
                .await
                .map_err(|error| error.to_string())
                .and_then(|result| result);
            Message::ChatUi(Action::Retired(target, result))
        })
    }

    /// Replaces a chat card that has no daemon handoff to take with a
    /// terminal in its place.
    ///
    /// The actor is given up first, so the terminal never shares the
    /// conversation with it. The terminal is a new card beside the chat's
    /// rather than the chat card converted: a conversion is only ever an
    /// exact handoff of one conversation; an unnamed chat starts a fresh CLI.
    fn return_chat_locally(&mut self, card: CardId) -> Task<Message> {
        let Some(session) = self.chat_return_session(card) else {
            return Task::none();
        };
        let snapshot = match self.cards.get(&card) {
            Some(CardRuntime::Chat(runtime)) if session.launch.provider == Provider::Muse => {
                // The displayed mode can still be the draft preview. The
                // recorded recipe carries explicit choices until Muse reports.
                runtime.handle().map(|handle| handle.snapshot())
            }
            Some(CardRuntime::Chat(runtime)) => Some(runtime.snapshot.clone()),
            _ => None,
        };
        let mode = snapshot
            .as_deref()
            .and_then(|snapshot| snapshot.permission_mode.as_deref());
        let launch = match local_return_launch(&session, mode) {
            Ok(launch) => launch,
            Err(error) => {
                self.status = Some(TransientNotice::error(error));
                return Task::none();
            }
        };
        let resumes = session.launch.session_id.is_some();
        let handle = match self.cards.get(&card) {
            Some(CardRuntime::Chat(runtime)) if runtime.connected() => runtime.handle().cloned(),
            _ => None,
        };
        // The daemon may run a CLI for a Codex thread that this card never
        // heard about, when the answer to an earlier return was lost; only
        // the daemon can say.
        let shared = retains_source_pty(&session);
        let endpoint = self.card_endpoint(card);
        let retire = self.card_close_endpoint(card);
        self.forget_routing_send(card);
        self.chat_ui.deferred_pane_resumes.remove(&card);
        let target = self.chat_ui.next_target(card);
        self.chat_ui.phases.insert(
            card,
            Phase::Returning {
                target,
                local: Some(LocalReturn {
                    session: session.clone(),
                    launch,
                    resumes,
                }),
                close_requested: false,
            },
        );
        cosmic::task::future(async move {
            let result = tokio::task::spawn_blocking(move || {
                if shared
                    && live_codex_source(endpoint, session.id)
                        .map_err(ReturnRefused::Unconfirmed)?
                        .is_some()
                {
                    return Err(ReturnRefused::SourceLive);
                }
                retire_conversation(retire, handle, Some(session))
                    .map_err(ReturnRefused::Unconfirmed)
            })
            .await
            .map_err(|error| ReturnRefused::Unconfirmed(error.to_string()))
            .and_then(|result| result);
            Message::ChatUi(Action::ReturnedLocally(target, result))
        })
    }

    /// Reserves and commits in one update. Placement, runtime ownership and
    /// durable identity cannot be split by a scope switch between messages.
    pub(super) fn remove_chat_card(
        &mut self,
        card: CardId,
        replacement: Option<LaunchRecipe>,
    ) -> Option<Task<Message>> {
        let replacement = match replacement {
            Some(launch) => {
                // The return completed asynchronously. Deletion may have
                // begun since it started; keep the source if its replacement
                // would now be refused by insert_terminal_card.
                if self.refuse_in_deleting_worktree(&launch.working_directory) {
                    return None;
                }
                let index = self.workspace.order().position(|id| id == card)?;
                let durable = self
                    .durable
                    .cards
                    .iter()
                    .position(|state| state.id == card)?;
                let succession = match &self.durable.cards[durable].kind {
                    CardKind::Chat(session) => Some((succession_root(session), session.id)),
                    _ => None,
                };
                Some((launch, (index, durable + 1), succession))
            }
            None => None,
        };
        // The chat's close ran beside the pane holding the only removal. It
        // waits for its turn; a replacement isn't a close, and reports.
        if replacement.is_none()
            && self
                .workspace
                .pending_close()
                .is_some_and(|pending| pending.unmounting != card)
        {
            self.queue_card_close(card, false);
            return None;
        }
        self.reserve_chat_removal(card)?;
        self.commit_card_removal(card, replacement)
    }

    /// Opens the terminal that replaces a chat whose removal has committed.
    pub(super) fn open_chat_replacement(
        &mut self,
        launch: LaunchRecipe,
        slot: (usize, usize),
        succession: Option<(TerminalId, TerminalId)>,
        home: Option<super::slots::Home>,
    ) -> Task<Message> {
        let mut session = fresh_terminal_session(launch);
        session.resume_hint = crate::model::agent_recovery::hint_from_launch(&session.launch);
        // The provider's CLI succeeds the chat it replaces.
        session.recovery_origin = succession.map(|(root, _)| root);
        session.predecessor = succession.map(|(_, chat)| chat);
        self.insert_filed_terminal_card(session, Some(slot), home)
    }

    /// The workspace's reservation to remove `card`, taken now unless it is
    /// already held; a refusal is reported.
    fn reserve_chat_removal(&mut self, card: CardId) -> Option<crate::workspace::FocusHandoff> {
        let handoff = match self.workspace.pending_close() {
            Some(handoff) if handoff.unmounting == card => Ok(handoff),
            _ => self.workspace.request_close(card),
        };
        handoff
            .inspect_err(|error| {
                self.status = Some(TransientNotice::error(error.to_string()));
            })
            .ok()
    }
    /// A panic while connecting is a failed start, not an unwind of the UI thread.
    fn started_chat(
        caught: Result<
            Result<Arc<ClientHandle>, chat::StartFailure>,
            Box<dyn std::any::Any + Send>,
        >,
    ) -> Result<Arc<ClientHandle>, chat::StartFailure> {
        match caught {
            Ok(result) => result,
            Err(payload) => {
                let detail = payload
                    .downcast_ref::<&str>()
                    .copied()
                    .or_else(|| payload.downcast_ref::<String>().map(String::as_str))
                    .unwrap_or("the native chat connection panicked");
                Err(chat::StartFailure::retry(format!(
                    "Native chat failed to start: {detail}"
                )))
            }
        }
    }

    fn retire_switched_terminal(&mut self, terminal: TerminalSurface, session: &chat::Session) {
        self.retire_terminal_surface(terminal, !retains_source_pty(session));
    }

    /// Hands the models the conversation in `card` lists to the catalog a
    /// new conversation picks from, once for each list it reports.
    fn list_chat_models(&mut self, card: CardId) -> Task<Message> {
        let Some(CardRuntime::Chat(runtime)) = self.cards.get_mut(&card) else {
            return Task::none();
        };
        let Some(snapshot) = runtime.handle().map(|handle| handle.snapshot()) else {
            return Task::none();
        };
        let fingerprint = {
            use std::hash::{Hash, Hasher};
            let mut hasher = crate::fingerprint::hasher();
            snapshot.models.hash(&mut hasher);
            snapshot.reasoning_observed_at.hash(&mut hasher);
            snapshot
                .active_model
                .as_ref()
                .map(|model| (&model.id, &model.default_reasoning))
                .hash(&mut hasher);
            hasher.finish()
        };
        if snapshot.models.is_empty()
            || std::mem::replace(&mut runtime.listed_models, fingerprint) == fingerprint
        {
            return Task::none();
        }
        let provider = runtime.session.launch.provider;
        self.observe_chat_catalog(provider, &snapshot)
    }

    /// Open can restore the same descriptor after a replacement retired its
    /// subscription. Refresh only this exact attachment, keeping the runtime.
    pub(super) fn automation_chat_refresh_source(&self, card: CardId) -> Option<chat::Session> {
        if self.chat_start_pending(card) || self.chat_awaiting_admission(card) {
            return None;
        }
        let Some(CardRuntime::Chat(runtime)) = self.cards.get(&card) else {
            return None;
        };
        let state = self
            .card_state(card)
            .filter(|state| state.existence.is_open())?;
        let CardKind::Chat(source) = &state.kind else {
            return None;
        };
        crate::agent_execution::same_chat_process(&runtime.session, source).then(|| source.clone())
    }

    #[cfg(test)]
    pub(super) fn chat_start_intent_for_test(&self, card: CardId) -> Option<chat::Intent> {
        self.chat_ui.attempt(card).map(|attempt| attempt.intent)
    }

    pub(super) fn start_chat(
        &mut self,
        card: CardId,
        session: chat::Session,
        intent: chat::Intent,
        source: Option<HostSessionProof>,
        terminate_source: bool,
    ) -> Task<Message> {
        // A reopen held behind its conversation's stop attaches only once
        // that stop has settled, never beside the provider being ended.
        if self.chat_awaiting_admission(card) || self.holds_reopen(card) {
            return Task::none();
        }
        let (intent, recreate_history) = self
            .saved_history_connection(card, &session, intent)
            .map_or((intent, false), |connection| {
                (connection.intent, connection.recreate_reader)
            });
        let resume_origin = if source.is_none()
            && !terminate_source
            && matches!(
                intent,
                chat::Intent::Start | chat::Intent::RetryStart | chat::Intent::Resume
            )
            && (self.pane_is_shared(card) || self.pane_is_private(card))
            && !session.is_unstarted()
        {
            // A private pane's origin names only the pane: no other window
            // shows it, so the conversation it resumes is the one it shows.
            let shown = match self.card_state(card).map(|card| &card.kind) {
                Some(CardKind::Chat(shown))
                    if !shown.is_unstarted() && self.pane_is_shared(card) =>
                {
                    shown
                }
                _ => &session,
            };
            Some(crate::terminal_ipc::PaneResumeOrigin {
                registry: self.workspace_model.identity,
                card,
                source: shown.clone(),
            })
        } else {
            None
        };
        if let Some(origin) = resume_origin.as_ref()
            && self.defer_pane_resume(origin, &session, intent)
        {
            return Task::none();
        }
        self.start_chat_with_admission(
            card,
            session,
            intent,
            source,
            terminate_source,
            None,
            None,
            resume_origin,
            recreate_history,
        )
    }

    fn start_shared_chat_attachment(
        &mut self,
        card: CardId,
        source: chat::Session,
        attachment: SharedChatAttachment,
    ) -> Task<Message> {
        let intent = match &attachment {
            SharedChatAttachment::Upgrade(_) => chat::Intent::Restore,
            SharedChatAttachment::Reissued(_) => chat::Intent::RestoreExisting,
        };
        self.start_chat_with_admission(
            card,
            source,
            intent,
            None,
            false,
            Some(attachment),
            None,
            None,
            false,
        )
    }

    fn start_chat_with_admission(
        &mut self,
        card: CardId,
        session: chat::Session,
        intent: chat::Intent,
        source: Option<HostSessionProof>,
        terminate_source: bool,
        shared_attachment: Option<SharedChatAttachment>,
        pane_start: Option<crate::terminal_ipc::PaneChatStart>,
        resume_origin: Option<crate::terminal_ipc::PaneResumeOrigin>,
        recreate_history: bool,
    ) -> Task<Message> {
        let Some(admission) = self.workspace_write_admission() else {
            return Task::none();
        };
        // A fenced pane's saved session is unconfirmed: reconnecting or
        // resuming it could act for an agent that is no longer this pane's.
        if self.shared_views.quarantined.contains(&card) {
            self.say_in_chat(
                card,
                "This pane can't reconnect because cagents can't confirm its saved session. Close it instead.",
            );
            return Task::none();
        }
        let initial_session = shared_attachment
            .as_ref()
            .map_or(session.id, |attachment| attachment.session().id);
        let intent = self
            .startup_gate
            .initial_panes
            .chat_intent(card, initial_session, intent);
        let attach_history_resume = (intent == chat::Intent::RestoreExisting
            && self.saved_history_resume_matches(card, &session))
        .then_some(recreate_history);
        if intent == chat::Intent::OpenHistory {
            self.chat_ui
                .explicit_starts
                .insert(card, (session.clone(), intent));
        } else if matches!(intent, chat::Intent::Start | chat::Intent::RetryStart)
            && source.is_none()
            && !terminate_source
            && shared_attachment.is_none()
            && session.terminal.is_none()
            && session.launch.session_id.is_some()
            && (!session.native_continuity.retains_provider()
                || (intent == chat::Intent::RetryStart
                    && chat::client::is_parked_codex_retry_source(&session)))
        {
            self.chat_ui
                .explicit_starts
                .insert(card, (session.clone(), chat::Intent::RetryStart));
        } else if !self
            .chat_ui
            .explicit_starts
            .get(&card)
            .is_some_and(|(request, _)| request == &session)
        {
            self.chat_ui.explicit_starts.remove(&card);
        }
        self.chat_ui.capacity_offers.remove(&card);
        if let Some(CardRuntime::Chat(runtime)) = self.cards.get_mut(&card) {
            runtime.capacity_refusal = None;
            runtime.view_refused = None;
            if intent == chat::Intent::Resume && runtime.resumes_in_place() {
                runtime.freeze_resume_source();
            }
        }
        let initially_visible = self.workspace.visibility(card) == Some(VisibilityClass::Visible);
        self.chat_ui.deferred_pane_resumes.remove(&card);
        self.chat_ui.completed_queues.remove(&card);
        let target = self.chat_ui.next_target(card);
        self.chat_ui.phases.insert(
            card,
            Phase::Starting(Box::new(Attempt {
                target,
                intent,
                session: session.clone(),
                recovery: None,
                disconnect: None,
                upgrade_committed: false,
                resume_committed: false,
                shared_attachment: shared_attachment.clone(),
                reopening_admission: None,
            })),
        );
        let sender = self.chat_ui.sender.clone();
        let endpoint = self.card_endpoint(card);
        cosmic::task::future(async move {
            let retired = Arc::new(Mutex::new(None));
            let collected = Arc::clone(&retired);
            let result = tokio::task::spawn_blocking(move || {
                // A panic in the provider handshake has to come back as a
                // failed start. Unwinding here fails the blocking task; the
                // UI thread then only sees a join error and can still draw.
                Self::started_chat(std::panic::catch_unwind(std::panic::AssertUnwindSafe(
                    || {
                        let wake = move |wake| match wake {
                            Wake::ExitedQueue(source, messages) => {
                                *collected.lock().unwrap_or_else(|p| p.into_inner()) =
                                    Some((source, messages));
                            }
                            wake => {
                                let _ = sender.try_send((target, wake));
                            }
                        };
                        Self::connect_chat_actor(
                            admission,
                            endpoint,
                            session,
                            intent,
                            source,
                            terminate_source,
                            shared_attachment,
                            pane_start,
                            resume_origin,
                            attach_history_resume,
                            wake,
                        )
                        .map(|handle| {
                            // Background restorations must not queue full bodies
                            // in Ready messages while the UI processes other panes.
                            // Ready rechecks actual visibility before rendering.
                            if !initially_visible {
                                let _ = handle.set_visible(false);
                            }
                            Arc::new(handle)
                        })
                    },
                )))
            })
            .await
            .map_err(|error| chat::StartFailure::retry(error.to_string()))
            .and_then(|result| result);
            let ready = Ready(Arc::new(Mutex::new(Some(result))));
            let retired = retired.lock().unwrap_or_else(|p| p.into_inner()).take();
            Message::ChatUi(match retired {
                Some((source, messages)) => {
                    Action::ReadyAfterExitedQueue(target, source, Arc::new(messages), ready)
                }
                None => Action::Ready(target, ready),
            })
        })
    }

    fn connect_chat_actor(
        _admission: super::workspace_model_sync::WorkspaceWriteAdmission,
        endpoint: super::device_keys::PaneEndpoint,
        session: chat::Session,
        intent: chat::Intent,
        source: Option<HostSessionProof>,
        terminate_source: bool,
        shared_attachment: Option<SharedChatAttachment>,
        pane_start: Option<crate::terminal_ipc::PaneChatStart>,
        resume_origin: Option<crate::terminal_ipc::PaneResumeOrigin>,
        attach_history_resume: Option<bool>,
        wake: impl Fn(Wake) + Clone + Send + Sync + 'static,
    ) -> Result<ClientHandle, chat::StartFailure> {
        let endpoint = endpoint?;
        // A start or resume in a pane is recorded under the window's
        // workspace registry, which is the primary's; another device's
        // daemon would fence it under a registry it doesn't hold.
        if pane_start.is_some() || resume_origin.is_some() {
            pane_start_endpoint(endpoint)?;
        }
        if let Some(attachment) = shared_attachment {
            match attachment {
                SharedChatAttachment::Upgrade(canonical) => {
                    ClientHandle::connect_upgrade_with_intent(
                        endpoint, session, canonical, intent, wake,
                    )
                }
                SharedChatAttachment::Reissued(canonical) => {
                    ClientHandle::connect_exact_existing(endpoint, canonical, wake)
                }
            }
        } else if let Some(pane) = pane_start {
            ClientHandle::connect_in_pane(endpoint, pane, session, wake)
        } else if let Some(origin) = resume_origin {
            ClientHandle::resume_in_pane(endpoint, origin, session, intent, wake)
        } else if let Some(recreate_reader) = attach_history_resume {
            history_resume::attach(endpoint, session, recreate_reader, wake)
        } else {
            ClientHandle::connect(
                endpoint,
                session,
                intent,
                source,
                terminate_source,
                None,
                wake,
            )
        }
    }

    pub(super) fn acknowledge_chat_updates(&mut self, card: CardId) -> Task<Message> {
        self.acknowledge_chat_updates_inner(card, true)
    }

    /// A lineage read from the visible pane should not replace its diagnostic
    /// if the connection drops between the dwell check and the broker call.
    pub(super) fn acknowledge_visible_chat_lineage(&mut self, card: CardId) -> Task<Message> {
        self.acknowledge_chat_updates_inner(card, false)
    }

    fn acknowledge_chat_updates_inner(&self, card: CardId, report_error: bool) -> Task<Message> {
        let Some(CardRuntime::Chat(runtime)) = self.cards.get(&card) else {
            return Task::none();
        };
        if !self
            .card_state(card)
            .is_some_and(|state| state.existence.is_open())
        {
            return Task::none();
        }
        let target = runtime.target;
        let Some(handle) = runtime.handle().cloned() else {
            return Task::none();
        };
        let epoch = handle.begin_acknowledgement();
        cosmic::task::future(async move {
            let result = tokio::task::spawn_blocking(move || handle.acknowledge_updates(epoch))
                .await
                .map_err(|error| error.to_string())
                .and_then(|result| result);
            Message::ChatUi(Action::UpdatesAcknowledged(target, result, report_error))
        })
    }
    /// Hands what a conversation's provider reported about the account it
    /// runs on to the accounts, which find the account by its launch.
    fn take_chat_account_usage(&mut self, target: Target) -> Task<Message> {
        let Some(runtime) = self.chat_runtime_mut(target) else {
            return Task::none();
        };
        let Some(reports) = runtime.handle().map(|handle| handle.take_account_usage()) else {
            return Task::none();
        };
        if reports.is_empty() {
            return Task::none();
        }
        let launch = runtime.session.launch.clone();
        self.account_reported(launch.provider, &launch.recipe, reports)
    }
    /// Reads the activity of a conversation that stays on its connection
    /// after its return to a terminal, or its close, failed. An activity wake
    /// that arrived meanwhile was dropped, and the connection wakes for
    /// activity again only once it has been read, which for a hidden card
    /// nothing else would do.
    fn reread_chat_activity(&mut self, target: Target) {
        let Some(runtime) = self.chat_runtime_mut(target) else {
            return;
        };
        let Some(handle) = runtime.handle() else {
            return;
        };
        let activity = Activity::new(runtime.session.launch.provider, handle.take_activity());
        self.observe_agent_activity_for_card(target.card, Some(activity));
    }
    /// The chat runtime the card `target` names shows, never one parked
    /// behind the terminal it went back to, whose card is that terminal now.
    fn chat_card_runtime_mut(&mut self, target: Target) -> Option<&mut Runtime> {
        match self.cards.get_mut(&target.card) {
            Some(CardRuntime::Chat(runtime)) if runtime.target == target => Some(runtime),
            _ => None,
        }
    }
    fn observe_channel_name(
        &mut self,
        target: Target,
        snapshot: &Snapshot,
    ) -> Option<(String, crate::model::ChannelTitleSource)> {
        if !self.chat_ui.channel_names.contains_key(&target) {
            self.chat_ui
                .channel_names
                .retain(|previous, _| previous.card != target.card);
        }
        self.chat_ui
            .channel_names
            .entry(target)
            .or_default()
            .observe(snapshot)
    }

    fn publish_observed_channel_name(
        &mut self,
        target: Target,
        title: String,
        source: crate::model::ChannelTitleSource,
    ) {
        if self.shared_views.reopening.is_some() {
            return;
        }
        let runtime = match self.cards.get(&target.card) {
            Some(CardRuntime::Chat(runtime)) if runtime.target == target => Some(runtime.as_ref()),
            _ => self
                .chat_ui
                .parked
                .get(&target.card)
                .map(Box::as_ref)
                .filter(|runtime| runtime.target == target),
        };
        let Some(runtime) = runtime else {
            return;
        };
        let Some(proof) = self
            .workspace_model
            .views
            .iter()
            .find_map(|view| match view.scope {
                crate::workspace_model::views::Scope::Channel(id)
                    if view.primary_chat() == Some(target.card)
                        && view.panes.iter().any(|pane| {
                            pane.id == target.card
                                && chat_can_name_pane(&runtime.session, &pane.kind)
                        }) =>
                {
                    Some((id, view.revision))
                }
                _ => None,
            })
        else {
            return;
        };
        let settled = self.durable.channels.iter().any(|channel| {
            channel.cards.contains(&target.card)
                && (channel.title_source == crate::model::ChannelTitleSource::Manual
                    && !channel.title.is_empty()
                    || channel.title == title && channel.title_source == source)
        });
        if (settled || self.suggest_channel_title(target.card, title, source))
            && let Some(observation) = self.chat_ui.channel_names.get_mut(&target)
        {
            observation.pending = false;
            observation.last_view = Some(proof);
        }
    }

    /// The target of the chat that names channel `id`, where this window
    /// runs it.
    fn channel_naming_chat(&self, id: crate::model::ChannelId) -> Option<Target> {
        let channel = self
            .durable
            .channels
            .iter()
            .find(|channel| channel.id == id)?;
        let card = self.channel_primary_chat(channel)?;
        match self.cards.get(&card) {
            Some(CardRuntime::Chat(runtime)) => Some(runtime.target),
            _ => self.chat_ui.parked.get(&card).map(|runtime| runtime.target),
        }
    }

    /// The name channel `id`'s conversation has given it, as this window's
    /// copy of that conversation knows it.
    pub(super) fn automatic_channel_name(&self, id: crate::model::ChannelId) -> Option<&str> {
        let target = self.channel_naming_chat(id)?;
        self.chat_ui
            .channel_names
            .get(&target)?
            .title
            .as_ref()
            .map(|(title, _)| title.as_str())
    }

    /// Lets the next refresh offer channel `id` its automatic name again,
    /// once its name was cleared here or in another window. A name offered
    /// at the channel's current view is otherwise never offered twice, and
    /// clearing a name leaves the view as it was.
    pub(super) fn offer_channel_name_again(&mut self, id: crate::model::ChannelId) {
        if let Some(target) = self.channel_naming_chat(id)
            && let Some(observation) = self.chat_ui.channel_names.get_mut(&target)
        {
            observation.last_view = None;
        }
    }

    /// Names an unnamed channel from the first prompt its primary chat
    /// delivered, and keeps that name as the chat's observation. The
    /// suggestion can be refused, as when the pane has not yet recorded its
    /// conversation; a chat on no screen reads no snapshot, so only the kept
    /// observation offers the name again at the channel's next view.
    pub(super) fn name_channel_from_prompt(
        &mut self,
        target: Target,
        prompt: &str,
        has_image: bool,
    ) {
        if !self.channel_lacks_name(target.card) {
            return;
        }
        let Some(title) =
            crate::workspace_model::channel_title_from_prompt_with_images(prompt, has_image)
        else {
            return;
        };
        if !self.chat_ui.channel_names.contains_key(&target) {
            self.chat_ui
                .channel_names
                .retain(|previous, _| previous.card != target.card);
        }
        let observation = self.chat_ui.channel_names.entry(target).or_default();
        // A name the conversation already reported is published by its own
        // observation.
        if observation.title.is_some() {
            return;
        }
        let source = crate::model::ChannelTitleSource::Prompt;
        observation.title = Some((title.clone(), source));
        observation.pending = true;
        self.publish_observed_channel_name(target, title, source);
    }

    pub(super) fn defer_channel_title_suggestion(
        &mut self,
        edit: &crate::workspace_model::ModelEdit,
    ) {
        let crate::workspace_model::ModelEdit::SuggestConversationTitle {
            id,
            card,
            expected_revision,
            title,
            source,
        } = edit
        else {
            return;
        };
        for (target, observation) in &mut self.chat_ui.channel_names {
            if target.card == *card
                && observation.last_view == Some((*id, *expected_revision))
                && observation
                    .title
                    .as_ref()
                    .is_some_and(|(current, kind)| current == title && kind == source)
            {
                observation.pending = true;
            }
        }
        // No task is emitted: a future genuine Wake or changed view proof
        // samples/adopts current metadata before another optional publication.
    }

    /// A title may precede its pane's first shared-view acknowledgement. Retry
    /// the retained candidate after projection, with the newly accepted proof.
    /// Whether a channel name observed from a conversation still waits to be
    /// published, which each complete reconciliation retries.
    pub(super) fn channel_title_suggestion_pending(&self) -> bool {
        self.chat_ui
            .channel_names
            .values()
            .any(|observation| observation.pending && observation.title.is_some())
    }

    /// Samples channel name suggestions and restores names held back for a
    /// channel's arrival, as the end of a reconciliation does.
    pub(super) fn refresh_channel_naming(&mut self) -> Task<Message> {
        let task = self.refresh_channel_title_suggestions();
        self.restore_channel_names();
        task
    }

    pub(super) fn refresh_channel_title_suggestions(&mut self) -> Task<Message> {
        if self.workspace_write_held() {
            return Task::none();
        }
        for target in self
            .chat_ui
            .channel_names
            .keys()
            .copied()
            .collect::<Vec<_>>()
        {
            if self.chat_runtime_mut(target).is_none() {
                self.chat_ui.channel_names.remove(&target);
            }
        }
        let proofs = self
            .workspace_model
            .views
            .iter()
            .filter_map(|view| match view.scope {
                crate::workspace_model::views::Scope::Channel(id) => {
                    view.primary_chat().map(|card| (card, (id, view.revision)))
                }
                _ => None,
            })
            .collect::<HashMap<_, _>>();
        // A refused original revision is never rewritten in the publisher.
        // A newly accepted projection can make a fresh suggestion from the
        // current runtime; unchanged proofs do not create a retry loop.
        let mut openings = Vec::new();
        for (card, proof) in &proofs {
            if !self.channel_needs_name(*card) {
                continue;
            }
            let runtime = match self.cards.get(card) {
                Some(CardRuntime::Chat(runtime)) => Some(runtime.as_ref()),
                _ => self.chat_ui.parked.get(card).map(Box::as_ref),
            };
            let Some(runtime) = runtime else {
                continue;
            };
            let target = runtime.target;
            if self
                .chat_ui
                .channel_names
                .get(&target)
                .is_some_and(|observation| observation.last_view == Some(*proof))
            {
                continue;
            }
            // A secondary conversation may have received its name while no
            // channel was eligible. Sample the current cached client snapshot
            // once at this new proof; do not wait for another provider wake.
            let Some(snapshot) = runtime.handle().map(|handle| handle.snapshot()) else {
                continue;
            };
            self.observe_channel_name(target, &snapshot);
            if let Some(observation) = self.chat_ui.channel_names.get_mut(&target) {
                observation.pending = observation.title.is_some();
                observation.last_view = Some(*proof);
            }
            // A pane that became a channel's primary chat, or a channel that
            // lost its name, may need its conversation's opening.
            openings.extend(self.request_opening_name(target));
        }
        let candidates = self
            .chat_ui
            .channel_names
            .iter()
            .filter_map(|(target, observation)| {
                observation
                    .pending
                    .then(|| observation.title.clone())
                    .flatten()
                    .map(|(title, source)| (*target, title, source))
            })
            .collect::<Vec<_>>();
        for (target, title, source) in candidates {
            if self.chat_runtime_mut(target).is_some() {
                self.publish_observed_channel_name(target, title, source);
            } else {
                self.chat_ui.channel_names.remove(&target);
            }
        }
        if openings.is_empty() {
            Task::none()
        } else {
            Task::batch(openings)
        }
    }

    /// Sends what each chat queued while an update held its turns, now that
    /// it no longer does.
    pub(super) fn dispatch_followups_held_for_update(&mut self) -> Task<Message> {
        let targets: Vec<_> = self
            .cards
            .values()
            .filter_map(|card| match card {
                CardRuntime::Chat(runtime) if !runtime.followups.is_empty() => Some(runtime.target),
                _ => None,
            })
            .collect();
        Task::batch(
            targets
                .into_iter()
                .map(|target| self.dispatch_queued(target)),
        )
    }

    /// Brings each open conversation's account of the update's hold in line
    /// with the update's latest state, for its queue to say why it waits.
    pub(super) fn sync_chat_update_holds(&mut self) {
        let held: HashSet<CardId> = self
            .cards
            .iter()
            .filter_map(|(card, runtime)| match runtime {
                CardRuntime::Chat(runtime) if self.update_holds_turns(runtime.session.id) => {
                    Some(*card)
                }
                _ => None,
            })
            .collect();
        for (card, runtime) in &mut self.cards {
            if let CardRuntime::Chat(runtime) = runtime {
                runtime.update_holds = held.contains(card);
            }
        }
    }

    /// Whether a confirmed update holds new turns in `target`'s
    /// conversation, so what is sent to it waits in its queue.
    fn chat_held_for_update(&mut self, target: Target) -> bool {
        self.chat_runtime_mut(target)
            .map(|runtime| runtime.session.id)
            .is_some_and(|id| self.update_holds_turns(id))
    }

    pub(super) fn set_chat_drop_hover(&mut self, target: Target, hovering: bool) {
        if let Some(runtime) = self.chat_runtime_mut(target) {
            runtime.drop_hover = hovering;
        }
    }

    fn chat_runtime_mut(&mut self, target: Target) -> Option<&mut Runtime> {
        match self.cards.get_mut(&target.card) {
            Some(CardRuntime::Chat(runtime)) if runtime.target == target => Some(runtime),
            _ => self
                .chat_ui
                .parked
                .get_mut(&target.card)
                .filter(|runtime| runtime.target == target)
                .map(Box::as_mut),
        }
    }
    /// Starts a draft's conversation for the message in its composer, which
    /// waits in the queue until the conversation can take it.
    ///
    /// The conversation starts under a new identity, so it never meets
    /// anything an earlier start of this card may have left in the daemon.
    fn start_chat_draft(&mut self, target: Target) -> Task<Message> {
        self.start_chat_draft_for_account(target, None)
    }

    fn start_chat_draft_for_account(
        &mut self,
        target: Target,
        account: Option<Account>,
    ) -> Task<Message> {
        self.start_chat_draft_on(target, account, draft_start_backend())
    }

    fn start_chat_draft_on(
        &mut self,
        target: Target,
        account: Option<Account>,
        backend: Option<(String, String, String)>,
    ) -> Task<Message> {
        if self.shared_views.reopening.is_some() {
            return self.decline_send(target, SendRefusal::WorkspaceReopening, WORKSPACE_REFUSAL);
        }
        if self.chat_start_pending(target.card) {
            let (reason, note) = self
                .chat_send_refusal(target)
                .unwrap_or_else(|| (SendRefusal::Starting, STARTING_REFUSAL.into()));
            return self.decline_send(target, reason, note);
        }
        if self.antigravity_account_recovery_required(target.card) {
            let note = self.account_home_recovery_note(target.card);
            return self.decline_send(target, SendRefusal::AccountRecoveryRequired, note);
        }
        if let Some((reason, note)) = self.chat_send_card_refusal(target.card) {
            return self.decline_send(target, reason, note);
        }
        if let Some(reason) = self.deleting_card_reason(target.card) {
            return self.decline_send(
                target,
                SendRefusal::WorkspaceRemoving,
                format!("{reason} This conversation can't start there."),
            );
        }
        if self.pane_transfer_pending(target.card) {
            return self.decline_send(target, SendRefusal::PaneMoving, PANE_MOVING);
        }
        let runtime = match self.cards.get(&target.card) {
            Some(CardRuntime::Chat(runtime)) if runtime.target == target => runtime,
            _ => return self.decline_send(target, SendRefusal::StaleComposer, STALE_COMPOSER),
        };
        if let Some((reason, note)) = runtime.draft_start_refusal() {
            return self.decline_send(target, reason, note);
        }
        let source = runtime.session.clone();
        let stored = match self.card_state(target.card).map(|state| &state.kind) {
            Some(CardKind::Chat(stored)) => stored.clone(),
            _ => {
                return self.decline_send(
                    target,
                    SendRefusal::StaleComposer,
                    "This pane no longer holds a chat. Nothing was started; copy your draft into a new chat and send it there.",
                );
            }
        };
        if stored != source {
            return self.resume_replaced_draft(target, stored);
        }
        if !source.is_unstarted() {
            return self.decline_send(target, SendRefusal::DraftAlreadyStarted, ALREADY_STARTED);
        }
        if self.shared_views.registry_unavailable {
            return self.decline_send(
                target,
                SendRefusal::WorkspaceUnavailable,
                FIRST_SEND_WORKSPACE_UNAVAILABLE,
            );
        }
        let Some(writer) = self.session.as_ref() else {
            SendRefusal::StorageUnavailable.record(target.card, target.generation);
            if let Some(runtime) = self.chat_card_runtime_mut(target) {
                runtime.error = Some(
                    "Session storage is unavailable. Nothing was started; your draft is retained."
                        .into(),
                );
            }
            return Task::none();
        };
        let writer_identity = Arc::downgrade(&writer.operation_store());
        // Every Send saves a fresh identity. An earlier attempt that did not
        // start was already returned to A behind its own write.
        let automatic_account = account.is_some();
        let verify_on_device = backend.is_some()
            && source
                .launch
                .recipe
                .environment
                .contains_key(REMEMBERED_DRAFT_PERMISSION);
        let mut candidate = match account.as_ref().filter(|_| !verify_on_device) {
            Some(account) => match Self::prepare_chat_draft_account(runtime, account, true) {
                Ok(session) => session,
                Err((reason, note)) => return self.decline_send(target, reason, note),
            },
            None => source.clone(),
        };
        candidate.id = TerminalId::new();
        let provider = candidate.launch.provider;
        let recipe = &mut candidate.launch.recipe;
        let mut verify_route = None;
        let mut verify_local = None;
        let mut expected_permission = None;
        if let Some(remembered) = recipe.environment.remove(REMEMBERED_DRAFT_PERMISSION) {
            if backend.is_some() {
                let preview = &runtime.draft_permission;
                if preview.checking_start.is_some() {
                    return Task::none();
                }
                let Some(allowed) = preview.device_allows_preference.filter(|_| {
                    preview.matches(provider, &source.launch.recipe) && preview.pending.is_none()
                }) else {
                    let note = if preview.pending.is_some() {
                        "Checking permission settings on the device. Your message is still in the composer."
                    } else {
                        "Choose a permission mode if the device can't verify the remembered one. Your message is still in the composer."
                    };
                    let check = self.read_draft_permission(target, true);
                    let kept =
                        self.decline_send(target, SendRefusal::DevicePermissionUnconfirmed, note);
                    return Task::batch([check, kept]);
                };
                if preview.mode.is_none() {
                    return self.decline_send(
                        target,
                        SendRefusal::DevicePermissionUnconfirmed,
                        "Choose a permission mode before sending. The device couldn't confirm a fallback for this draft.",
                    );
                }
                clear_draft_permission_override(recipe, provider);
                if let Some(account) = account {
                    let Some(shown) = preview.mode.clone() else {
                        return self.decline_send(
                            target,
                            SendRefusal::DevicePermissionUnconfirmed,
                            "The device couldn't confirm this draft's permission mode. Choose a mode before switching accounts.",
                        );
                    };
                    if let Err(error) = bind_chat_account(recipe, &account) {
                        return self.decline_send(
                            target,
                            SendRefusal::AccountLaunchSettings,
                            format!("Couldn't change accounts. Your message wasn't sent. {error}"),
                        );
                    }
                    verify_route = Some((shown, account));
                } else if allowed {
                    if preview.mode.as_deref() != Some(remembered.as_str()) {
                        return self.decline_send(target, SendRefusal::PermissionModeChanged, "The device's permission answer changed. Review the mode and send again.");
                    }
                    set_draft_permission_mode(recipe, provider, &remembered);
                } else if provider == Provider::Claude
                    && let Some(mode) = preview.mode.as_deref()
                    && draft_permission_modes(provider)
                        .iter()
                        .any(|offered| offered == mode)
                {
                    // The print transport does not adopt every interactive
                    // default. Pass the device's displayed choice explicitly.
                    set_draft_permission_mode(recipe, provider, mode);
                }
                expected_permission.clone_from(&preview.mode);
            } else {
                if runtime.draft_permission.checking_start.is_some() {
                    return Task::none();
                }
                let shown = runtime.chosen_permission_mode().map(str::to_owned);
                let requested = if account.is_some() {
                    let Some(shown_mode) = shown.clone() else {
                        let check = self.read_draft_permission(target, true);
                        let kept = self.decline_send(
                            target,
                            SendRefusal::PermissionModeChanged,
                            "The available account couldn't keep this draft's permission mode. Your message wasn’t sent.",
                        );
                        return Task::batch([check, kept]);
                    };
                    shown_mode
                } else {
                    remembered
                };
                clear_draft_permission_override(recipe, provider);
                verify_local = Some((shown, requested, account));
            }
        } else if backend.is_none()
            && automatic_account
            && provider == Provider::Claude
            && matches!(
                recipe_permission_mode(recipe, provider),
                PermissionPreview::ReadConfig
            )
        {
            if runtime.draft_permission.checking_start.is_some() {
                return Task::none();
            }
            let Some(shown) = runtime.chosen_permission_mode().map(str::to_owned) else {
                let check = self.read_draft_permission(target, true);
                let kept = self.decline_send(
                    target,
                    SendRefusal::PermissionModeChanged,
                    "Checking permission settings before switching accounts. Your message wasn’t sent.",
                );
                return Task::batch([check, kept]);
            };
            clear_draft_permission_override(recipe, provider);
            verify_local = Some((Some(shown.clone()), shown, account));
        }
        if verify_local.is_none()
            && verify_route.is_none()
            && automatic_account
            && matches!(provider, Provider::Claude | Provider::Codex)
            && matches!(
                recipe_permission_mode(recipe, provider),
                PermissionPreview::ReadConfig
            )
        {
            // The other account can have a different default. Check the
            // mode it started with before handing it the draft.
            expected_permission = runtime.chosen_permission_mode().map(str::to_owned);
        }
        if candidate.launch.provider == Provider::Antigravity {
            // Persist and send the same mode the composer shows. A later
            // settings edit, account route, or checkpoint delay cannot change it.
            let mode = runtime.chosen_permission_mode().unwrap_or(ANTIGRAVITY_ASK);
            if !chat::apply_native_permission_mode(
                &mut candidate.launch.recipe,
                candidate.launch.provider,
                mode,
            ) {
                return self.decline_send(
                    target,
                    SendRefusal::PermissionModeChanged,
                    "Choose a permission mode, then send again.",
                );
            }
            if mode != chat::ANTIGRAVITY_BYPASS {
                // This also requires the daemon that starts the chat to
                // understand the session review override. Older adapters
                // reject it before starting a provider with ambient policy.
                use crate::agent::antigravity::{
                    TERMINAL_REVIEW_SETTINGS, permission_insertion_index,
                };
                let arguments = &mut candidate.launch.recipe.arguments;
                let index = permission_insertion_index(arguments);
                arguments.splice(
                    index..index,
                    ["--settings".into(), TERMINAL_REVIEW_SETTINGS.into()],
                );
            }
        }
        // The start names the chosen model and effort; the started chat's
        // launch, which identity checks compare, keeps no draft choice.
        candidate.launch.draft_model = None;
        let text = runtime.composer.text();
        let skills = Self::draft_start_skills(runtime, automatic_account, backend.is_some());
        let resolved_text =
            completion::invocations(completion::from_leading_skill(&text, skills), skills)
                .into_owned();
        let attachments = runtime.attachments.clone();
        let model = runtime
            .snapshot
            .selected_model
            .clone()
            .map(|model| (model, runtime.snapshot.reasoning.clone()));
        let attempt = uuid::Uuid::new_v4();
        let pending = DraftStartCheckpoint {
            target,
            attempt,
            source: source.clone(),
            candidate: candidate.clone(),
            writer: writer_identity,
            registry: self.workspace_model.identity,
            scope: self.draft_start_scope(target.card),
            backend,
            revision: runtime.revision,
            text,
            resolved_text,
            attachments,
            model,
            expected_permission,
            automatic_account,
        };
        if let Some((shown, account)) = verify_route {
            return self.check_device_draft_start(pending, shown, account);
        }
        if let Some((shown, requested, account)) = verify_local {
            return self.check_local_draft_start(pending, shown, requested, account);
        }
        self.checkpoint_draft_start(pending)
    }

    fn checkpoint_draft_start(&mut self, pending: DraftStartCheckpoint) -> Task<Message> {
        let target = pending.target;
        let attempt = pending.attempt;
        let source = pending.source.id;
        let candidate = pending.candidate.clone();
        self.chat_ui.draft_checkpoints.insert(target.card, pending);
        self.chat_ui
            .phases
            .insert(target.card, Phase::SavingDraft { target });
        // The composer and public source are still A. The snapshot projection
        // contains the exact candidate B and the still-editable text/images.
        let snapshot = self.persistent_workspace();
        self.record_shared_chat_identities();
        // Exact replacement equality is idempotent when B already landed;
        // otherwise the original A identity must still match. This explicit
        // Send never re-arms unrelated quarantined workspace writes.
        let offer = self.snapshot_offer(snapshot, true);
        let writer = self.session.as_ref().expect("writer was checked above");
        let accepted = writer
            .offer_chat_identity(target.card, source, candidate, offer)
            .is_ok();
        self.snapshot_offer_answered(accepted);
        let receipt = self
            .session
            .as_ref()
            .expect("writer was checked above")
            .request_pane_flush(target.card);
        cosmic::task::future(async move {
            use crate::session::PaneSaveRefusal;
            // Only what this draft's own save needs can fail its start: a
            // refused write of some other pane leaves this one saved.
            let result = match receipt {
                Ok(receipt) => tokio::task::spawn_blocking(move || {
                    receipt
                        .recv_timeout(Duration::from_secs(30))
                        .map_err(|error| {
                            PaneSaveRefusal::Unsaved(match error {
                                std::sync::mpsc::RecvTimeoutError::Timeout => {
                                    "the save had not finished after 30 seconds. Send again to retry."
                                }
                                std::sync::mpsc::RecvTimeoutError::Disconnected => {
                                    "the save stopped before it finished. Send again to retry."
                                }
                            }
                            .into())
                        })?
                })
                .await
                .map_err(|_| {
                    PaneSaveRefusal::Unsaved(
                        "the save stopped before it finished. Send again to retry.".into(),
                    )
                })
                .and_then(|r| r),
                Err(error) => Err(error),
            };
            Message::ChatUi(Action::DraftStartCheckpointed(target, attempt, result))
        })
    }

    fn check_device_draft_start(
        &mut self,
        checkpoint: DraftStartCheckpoint,
        shown: String,
        account: Account,
    ) -> Task<Message> {
        let Some(runtime) = self.chat_card_runtime_mut(checkpoint.target) else {
            return Task::none();
        };
        runtime.draft_permission.checking_start = Some(checkpoint.attempt);
        let launch = checkpoint.candidate.launch.clone();
        let preference = shown.clone();
        cosmic::task::future(async move {
            let resolution = tokio::task::spawn_blocking(move || {
                cagents_conversation_history::remote::remembered_draft_permission(
                    launch, preference,
                )
            })
            .await
            .map_err(|error| error.to_string())
            .and_then(std::convert::identity);
            action(Action::DeviceDraftStartPermissionChecked(
                Box::new(DeviceDraftStartPermission {
                    checkpoint,
                    shown,
                    account,
                }),
                resolution,
            ))
        })
    }

    fn device_draft_start_permission_checked(
        &mut self,
        checked: DeviceDraftStartPermission,
        resolution: Result<cagents_conversation_history::wire::DraftPermissionResolution, String>,
    ) -> Task<Message> {
        let DeviceDraftStartPermission {
            mut checkpoint,
            shown,
            account,
        } = checked;
        let target = checkpoint.target;
        let Some(runtime) = self.chat_card_runtime_mut(target) else {
            return Task::none();
        };
        if runtime.draft_permission.checking_start != Some(checkpoint.attempt) {
            return Task::none();
        }
        runtime.draft_permission.checking_start = None;
        let same_permission = runtime.chosen_permission_mode() == Some(shown.as_str());
        if let Some(reason) = self.deleting_card_reason(target.card) {
            return self.decline_send(
                target,
                SendRefusal::WorkspaceRemoving,
                format!("{reason} This conversation can't start there."),
            );
        }
        if self.pane_transfer_pending(target.card) {
            return self.decline_send(target, SendRefusal::PaneMoving, PANE_MOVING);
        }
        if self.chat_start_pending(target.card) {
            let (reason, note) = self
                .chat_send_refusal(target)
                .unwrap_or_else(|| (SendRefusal::Starting, STARTING_REFUSAL.into()));
            return self.decline_send(target, reason, note);
        }
        if self.modal_is_open() {
            return self.decline_send(target, SendRefusal::DialogOpen, DIALOG_OPEN_REFUSAL);
        }
        if self.workspace_holds_chat_start(target.card) {
            return self.decline_send(target, SendRefusal::WaitingForWorkspace, WORKSPACE_REFUSAL);
        }
        if !same_permission {
            return self.decline_send(
                target,
                SendRefusal::PermissionModeChanged,
                "The permission mode changed during the device's permission check. Review it and send again.",
            );
        }
        if !self.draft_start_source_matches(&checkpoint)
            || !self.draft_start_context_matches(&checkpoint)
            || !self.draft_start_message_matches(&checkpoint)
        {
            return self.decline_send(
                target,
                SendRefusal::StaleComposer,
                "The draft changed during the device's permission check. Review it and send again.",
            );
        }
        // A fresher reading on another account cannot replace the one whose
        // permission mode was checked. Only this candidate must remain valid.
        let can_route = self
            .automatic_chat_source(target, PromptMode::Send)
            .is_some_and(|(source, runtime)| source.id() != account.id() && runtime.is_draft())
            && self.routing_account_available(&account);
        if !can_route {
            return self.decline_send(target, SendRefusal::AccountUnavailable, "The available account changed during the device's permission check. Send again to retry.");
        }
        let resolution = match resolution {
            Ok(resolution) => resolution,
            Err(error) => {
                tracing::warn!(%error, "could not check the Device account's draft permissions");
                return self.decline_send(target, SendRefusal::DevicePermissionUnconfirmed, "The device couldn't check the available account's permissions. Your message wasn't sent.");
            }
        };
        let provider = checkpoint.candidate.launch.provider;
        let effective = resolution.mode.as_deref();
        if !draft_permission_preserves_authority(provider, Some(&shown), effective)
            || (resolution.apply_remembered && effective != Some(shown.as_str()))
        {
            return self.decline_send(target, SendRefusal::PermissionModeChanged, "The available account couldn't keep this draft's permission mode. Your message wasn't sent.");
        }
        if let Some(mode) = effective
            && (resolution.apply_remembered || provider == Provider::Claude)
            && draft_permission_modes(provider)
                .iter()
                .any(|offered| offered == mode)
        {
            set_draft_permission_mode(&mut checkpoint.candidate.launch.recipe, provider, mode);
        }
        self.checkpoint_draft_start(checkpoint)
    }

    fn check_local_draft_start(
        &mut self,
        checkpoint: DraftStartCheckpoint,
        shown: Option<String>,
        requested: String,
        account: Option<Account>,
    ) -> Task<Message> {
        let Some(runtime) = self.chat_card_runtime_mut(checkpoint.target) else {
            return Task::none();
        };
        runtime.draft_permission.checking_start = Some(checkpoint.attempt);
        let provider = checkpoint.candidate.launch.provider;
        let recipe = checkpoint.candidate.launch.recipe.clone();
        let requested_for_worker = requested.clone();
        cosmic::task::future(async move {
            let resolution = tokio::task::spawn_blocking(move || {
                resolve_local_draft_permission(&recipe, provider, &requested_for_worker)
            })
            .await
            .unwrap_or(LocalDraftPermissionResolution {
                mode: None,
                apply_remembered: false,
                claude_configured_default: None,
            });
            action(Action::LocalDraftStartPermissionChecked(
                Box::new(LocalDraftStartPermission {
                    checkpoint,
                    shown,
                    requested,
                    account,
                }),
                resolution,
            ))
        })
    }

    fn local_draft_start_permission_checked(
        &mut self,
        checked: LocalDraftStartPermission,
        resolution: LocalDraftPermissionResolution,
    ) -> Task<Message> {
        let LocalDraftStartPermission {
            mut checkpoint,
            shown,
            requested,
            account,
        } = checked;
        let target = checkpoint.target;
        let Some(runtime) = self.chat_card_runtime_mut(target) else {
            return Task::none();
        };
        if runtime.draft_permission.checking_start != Some(checkpoint.attempt) {
            return Task::none();
        }
        runtime.draft_permission.checking_start = None;
        let same_permission = runtime.chosen_permission_mode() == shown.as_deref();
        if let Some(reason) = self.deleting_card_reason(target.card) {
            return self.decline_send(
                target,
                SendRefusal::WorkspaceRemoving,
                format!("{reason} This conversation can't start there."),
            );
        }
        if self.pane_transfer_pending(target.card) {
            return self.decline_send(target, SendRefusal::PaneMoving, PANE_MOVING);
        }
        if self.chat_start_pending(target.card) {
            let (reason, note) = self
                .chat_send_refusal(target)
                .unwrap_or_else(|| (SendRefusal::Starting, STARTING_REFUSAL.into()));
            return self.decline_send(target, reason, note);
        }
        if self.modal_is_open() {
            return self.decline_send(target, SendRefusal::DialogOpen, DIALOG_OPEN_REFUSAL);
        }
        if self.workspace_holds_chat_start(target.card) {
            return self.decline_send(target, SendRefusal::WaitingForWorkspace, WORKSPACE_REFUSAL);
        }
        if !same_permission {
            return self.decline_send(
                target,
                SendRefusal::PermissionModeChanged,
                "The permission mode changed while checking permission settings. Review it and send again.",
            );
        }
        if !self.draft_start_source_matches(&checkpoint)
            || !self.draft_start_context_matches(&checkpoint)
            || !self.draft_start_message_matches(&checkpoint)
        {
            return self.decline_send(
                target,
                SendRefusal::StaleComposer,
                "The draft changed while checking permission settings. Review it and send again.",
            );
        }
        if let Some(account) = &account {
            let can_route = self
                .automatic_chat_source(target, PromptMode::Send)
                .is_some_and(|(source, runtime)| source.id() != account.id() && runtime.is_draft())
                && self.routing_account_available(account);
            if !can_route {
                return self.decline_send(
                    target,
                    SendRefusal::AccountUnavailable,
                    "The available account changed while checking permission settings. Send again to retry.",
                );
            }
        }
        let provider = checkpoint.candidate.launch.provider;
        let effective = resolution.mode.as_deref();
        if let Some(shown_mode) = shown.as_deref() {
            if !draft_permission_preserves_authority(provider, Some(shown_mode), effective)
                || (resolution.apply_remembered && effective != Some(shown_mode))
            {
                let note = if account.is_some() {
                    "The available account couldn't keep this draft's permission mode. Your message wasn’t sent."
                } else {
                    "The account's permission policy changed. Choose a permission mode, then send again."
                };
                return self.decline_send(target, SendRefusal::PermissionModeChanged, note);
            }
        } else if !resolution.apply_remembered || effective != Some(requested.as_str()) {
            if let Some(runtime) = self.chat_card_runtime_mut(target) {
                runtime.draft_permission.pending = None;
                runtime.draft_permission.mode.clone_from(&resolution.mode);
                runtime.draft_permission.device_allows_preference =
                    Some(resolution.apply_remembered);
                Arc::make_mut(&mut runtime.snapshot)
                    .permission_mode
                    .clone_from(&resolution.mode);
            }
            return self.decline_send(
                target,
                SendRefusal::PermissionModeChanged,
                "The account's permission policy changed. Choose a permission mode, then send again.",
            );
        }
        if resolution.apply_remembered
            && let Some(mode) = effective
            && draft_permission_modes(provider)
                .iter()
                .any(|offered| offered == mode)
        {
            set_draft_permission_mode(&mut checkpoint.candidate.launch.recipe, provider, mode);
        } else {
            clear_draft_permission_override(&mut checkpoint.candidate.launch.recipe, provider);
            if provider == Provider::Claude
                && let Some(mode) = resolution.claude_configured_default.as_deref()
            {
                chat::apply_claude_permission_mode(&mut checkpoint.candidate.launch.recipe, mode);
            }
        }
        if checkpoint.automatic_account
            && matches!(provider, Provider::Claude | Provider::Codex)
            && matches!(
                recipe_permission_mode(&checkpoint.candidate.launch.recipe, provider),
                PermissionPreview::ReadConfig
            )
        {
            checkpoint.expected_permission = shown;
        }
        self.checkpoint_draft_start(checkpoint)
    }

    /// Says beside composer `target` why its message was not sent: a Send that
    /// does nothing looks like a broken composer.
    pub(super) fn decline_send(
        &mut self,
        target: Target,
        reason: SendRefusal,
        note: impl Into<String>,
    ) -> Task<Message> {
        reason.record(target.card, target.generation);
        if let Some(runtime) = self.chat_runtime_mut(target) {
            runtime.note_attempt(note);
        } else {
            let pane = self.pane_name(target.card);
            self.status = Some(TransientNotice::warning(format!(
                "Couldn’t send from {pane}. {}",
                note.into()
            )));
        }
        Task::none()
    }

    /// The conversation draft `target`'s card holds, when its composer was
    /// left on another.
    fn replaced_draft(&self, target: Target) -> Option<chat::Session> {
        let Some(CardRuntime::Chat(runtime)) = self.cards.get(&target.card) else {
            return None;
        };
        if runtime.target != target
            || !runtime.is_draft()
            || !runtime.choosing()
            || self.chat_start_pending(target.card)
        {
            return None;
        }
        match self.card_state(target.card).map(|state| &state.kind) {
            Some(CardKind::Chat(stored)) if stored != &runtime.session => Some(stored.clone()),
            _ => None,
        }
    }

    /// Brings draft `target` onto `stored`, the conversation its card holds,
    /// when the composer was left on another. Sending from the one it was left
    /// on can never succeed, and the reader may not have seen what replaced
    /// it, so the message stays in the composer for them to send.
    fn resume_replaced_draft(&mut self, target: Target, stored: chat::Session) -> Task<Message> {
        let card = target.card;
        if !stored.is_unstarted() {
            let declined =
                self.decline_send(target, SendRefusal::DraftAlreadyStarted, ALREADY_STARTED);
            if let Some(runtime) = self.chat_card_runtime_mut(target) {
                runtime.declined_started = true;
            }
            // Nothing is attached until the shared view holds the started
            // conversation too, so the notice mustn't promise another Send.
            let attached = self.attach_draft_started_elsewhere(card, &stored);
            return Task::batch([declined, attached]);
        }
        let declined = self.decline_send(target, SendRefusal::DraftReplaced, REPLACED_DRAFT);
        let same_draft = matches!(
            self.cards.get(&card),
            Some(CardRuntime::Chat(runtime)) if runtime.session.id == stored.id
        );
        if same_draft {
            let adopted = self.adopt_shared_draft_session(card, &stored);
            // Adopting another home clears the note with the launch's own.
            if let Some(runtime) = self.chat_card_runtime_mut(target) {
                runtime.note_attempt(REPLACED_DRAFT);
            }
            return Task::batch([declined, adopted]);
        }
        self.carry_unsent_chat(card, false);
        self.cards.remove(&card);
        let opened = self.open_chat_draft(card, stored);
        if let Some(CardRuntime::Chat(runtime)) = self.cards.get_mut(&card) {
            runtime.note_attempt(REPLACED_DRAFT);
        }
        // A Send that waited for dictation must not take the keyboard from
        // wherever the reader has gone since.
        let focus = if self.workspace.focused() == Some(card) {
            iced::widget::operation::focus(card_control_id(card, "chat-composer"))
                .map(cosmic::Action::App)
        } else {
            Task::none()
        };
        Task::batch([declined, opened, focus])
    }

    /// What a draft says when its first save failed: why, in terms of what
    /// the reader can do. When storage refused another pane, that pane is
    /// named, since changing or closing it is what lets this draft save. The
    /// storage rule itself is for diagnostics: the session writer logs it.
    pub(super) fn draft_start_save_failure(
        &self,
        card: CardId,
        error: &crate::session::PaneSaveRefusal,
    ) -> String {
        use crate::session::PaneSaveRefusal;
        const LEAD: &str =
            "The conversation could not be saved, so nothing was started. Your draft is retained.";
        match error {
            PaneSaveRefusal::Unsaved(reason) => {
                let mut letters = reason.chars();
                let reason = letters
                    .next()
                    .map(|first| first.to_uppercase().chain(letters).collect::<String>())
                    .unwrap_or_default();
                format!("{LEAD} {reason}")
            }
            // Storage would not move the pane to this conversation, as when
            // it holds another identity for it. Storage refuses that by rule
            // (never `Conflict`, which the writer retries itself), so neither
            // an edit of the draft nor Send or Retry save repairs it: each
            // offers storage the same move from the same identity. A new chat
            // starts from no identity at all, so nothing is moved. The
            // remedy comes first: the notice shows its first lines only.
            // The storage rule and category stay in the log: "saved state is
            // invalid" would suggest the reader's data is damaged.
            PaneSaveRefusal::Identity { .. } => format!(
                "{LEAD} Copy it into a new conversation and send it there. Storage won't let this pane start one, so sending here fails again."
            ),
            PaneSaveRefusal::Refused { pane, category, .. } => {
                let label = category.label();
                match pane {
                    Some(pane) if *pane == card => format!(
                        "{LEAD} Storage refused this pane's changes ({label}). Change the draft or its options, then send again."
                    ),
                    Some(pane) => {
                        let what = self.pane_notice_title(*pane).map_or_else(
                            || "another pane".to_owned(),
                            |title| format!("the pane \u{201c}{title}\u{201d}"),
                        );
                        format!(
                            "{LEAD} Storage refused changes to {what} ({label}). Close or change {what}, then send again."
                        )
                    }
                    None => format!(
                        "{LEAD} Storage refused the window's saved state ({label}). {}",
                        category.guidance()
                    ),
                }
            }
        }
    }

    /// A pane no other window can show, whose first send starts without a
    /// published descriptor. The daemon fences its resumes by its binding.
    pub(super) fn pane_is_private(&self, card: CardId) -> bool {
        !self.pane_is_shared(card)
            && (self.draft_start_scope(card).is_none()
                || self.durable.local_only_cards.contains(&card))
    }

    fn draft_start_scope(&self, card: CardId) -> Option<crate::workspace_model::views::Scope> {
        use crate::workspace_model::views::Scope;
        self.durable
            .channels
            .iter()
            .find(|channel| channel.cards.contains(&card))
            .map(|channel| Scope::Channel(channel.id))
            .or_else(|| {
                self.card_state(card)
                    .and_then(|state| self.card_worktree(state))
                    .and_then(|path| self.worktree_view_scope(path))
            })
    }

    fn restore_failed_draft_start_focus(
        &self,
        target: Target,
        source: &chat::Session,
    ) -> Task<Message> {
        let Some(CardRuntime::Chat(runtime)) = self.cards.get(&target.card) else {
            return Task::none();
        };
        if !self.refresh_ui.focused
            || !self.card_holds_keyboard(target.card)
            || runtime.target != target
            || runtime.session != *source
            || !runtime.choosing()
            || !runtime.session.is_unstarted()
            || !self.card_state(target.card).is_some_and(|state| {
                state.existence.is_open()
                    && matches!(&state.kind, CardKind::Chat(source) if source == &runtime.session)
            })
        {
            return Task::none();
        }
        // Saving temporarily replaces the editor. Restore it only if the
        // reader has not given the keyboard to another control meanwhile.
        workspace_widget::focus_after_loading(
            self.card_header_widget_id(target.card),
            card_control_id(target.card, "chat-composer"),
        )
        .map(cosmic::Action::App)
    }

    fn draft_start_source_matches(&self, pending: &DraftStartCheckpoint) -> bool {
        let target = pending.target;
        self.card_state(target.card).is_some_and(|card| {
            card.existence.is_open()
                && matches!(&card.kind, CardKind::Chat(source) if source == &pending.source)
        })
    }

    fn draft_start_context_matches(&self, pending: &DraftStartCheckpoint) -> bool {
        let target = pending.target;
        self.workspace_model.identity == pending.registry
            && self.draft_start_scope(target.card) == pending.scope
            && draft_start_backend() == pending.backend
            && self.session.as_ref().is_some_and(|writer| {
                pending
                    .writer
                    .ptr_eq(&Arc::downgrade(&writer.operation_store()))
            })
    }

    fn draft_start_skills(
        runtime: &Runtime,
        switching_account: bool,
        on_device: bool,
    ) -> &[chat::Skill] {
        if switching_account
            && !(on_device
                && runtime
                    .session
                    .launch
                    .recipe
                    .environment
                    .contains_key(REMEMBERED_DRAFT_PERMISSION))
        {
            // The local draft's skills were read from the previous account.
            &[]
        } else {
            &runtime.snapshot.skills
        }
    }

    fn draft_start_message_matches(&self, pending: &DraftStartCheckpoint) -> bool {
        let target = pending.target;
        self.cards.get(&target.card).is_some_and(|card| match card {
            CardRuntime::Chat(runtime)
                if runtime.target == target
                    && runtime.choosing()
                    && runtime.session == pending.source =>
            {
                let skills = Self::draft_start_skills(
                    runtime,
                    pending.automatic_account,
                    pending.backend.is_some(),
                );
                let resolved = completion::invocations(
                    completion::from_leading_skill(&runtime.composer.text(), skills),
                    skills,
                )
                .into_owned();
                runtime.revision == pending.revision
                    && runtime.composer.text() == pending.text
                    && runtime.attachments == pending.attachments
                    && runtime
                        .snapshot
                        .selected_model
                        .clone()
                        .map(|model| (model, runtime.snapshot.reasoning.clone()))
                        == pending.model
                    && resolved == pending.resolved_text
            }
            _ => false,
        })
    }

    fn draft_start_checkpointed(
        &mut self,
        target: Target,
        attempt: uuid::Uuid,
        result: Result<(), crate::session::PaneSaveRefusal>,
    ) -> Task<Message> {
        let Some(pending) = self.chat_ui.draft_checkpoints.get(&target.card) else {
            return Task::none();
        };
        if pending.target != target || pending.attempt != attempt {
            return Task::none();
        }
        if !matches!(self.chat_ui.phases.get(&target.card), Some(Phase::SavingDraft { target: active }) if *active == target)
        {
            // Its save outlived the phase that would have started it.
            self.release_draft_start_capture(target.card);
            return Task::none();
        }
        let source_matches = self.draft_start_source_matches(pending);
        let context_matches = self.draft_start_context_matches(pending);
        let creation_revoked =
            self.shared_chat_creation_revoked(target.card, pending.scope.as_ref());
        let message_matches = self.draft_start_message_matches(pending);
        let source = pending.source.clone();
        self.chat_ui.phases.remove(&target.card);
        if !source_matches || !context_matches {
            self.release_draft_start_capture(target.card);
            // Another window's launch options wait for this save's answer. The
            // composer adopts them now, or the next Send refuses a stale source.
            let adopted = self.adopt_stored_draft_session(target.card);
            let Some(runtime) = self.chat_card_runtime_mut(target) else {
                return adopted;
            };
            runtime.error = Some(if source_matches {
                "The workspace changed while saving. Nothing was started; your draft is retained, so send it again when ready.".into()
            } else {
                "This draft changed in another window while saving. Nothing was started; your draft is retained, so review it and send again.".into()
            });
            // The same draft keeps the keyboard; another conversation's reader
            // in this card owns its own.
            let shown = runtime.session.clone();
            let focus = if shown.id == source.id {
                self.restore_failed_draft_start_focus(target, &shown)
            } else {
                Task::none()
            };
            return Task::batch([adopted, focus]);
        }
        if creation_revoked {
            self.release_draft_start_capture(target.card);
            if let Some(runtime) = self.chat_card_runtime_mut(target) {
                runtime.error = Some("This pane was closed or its creation was refused. Nothing was started. Your draft is retained; copy it before closing this pane.".into());
            }
            return self.restore_failed_draft_start_focus(target, &source);
        }
        if self.shared_views.reopening.is_some()
            || !message_matches
            || self.modal_is_open()
            || (pending.automatic_account && self.update_prepared)
        {
            self.release_draft_start_capture(target.card);
            if let Some(runtime) = self.chat_card_runtime_mut(target) {
                runtime.error = Some("The draft or its workspace changed while saving. Nothing was started; review it and send again.".into());
            }
            return self.restore_failed_draft_start_focus(target, &source);
        }
        if let Err(error) = result {
            self.release_draft_start_capture(target.card);
            tracing::warn!(card = %target.card, %error, "First conversation checkpoint did not complete");
            let message = self.draft_start_save_failure(target.card, &error);
            if let Some(runtime) = self.chat_card_runtime_mut(target) {
                runtime.error = Some(message);
            }
            return self.restore_failed_draft_start_focus(target, &source);
        }
        let pending = self
            .chat_ui
            .draft_checkpoints
            .remove(&target.card)
            .expect("matching checkpoint");
        let allow_local =
            pending.scope.is_none() || self.durable.local_only_cards.contains(&target.card);
        let Some(runtime) = self.chat_card_runtime_mut(target) else {
            return Task::none();
        };
        runtime.preparation.clear_local();
        let attachments = runtime.take_attachments();
        let chosen = (
            runtime.snapshot.selected_model.clone(),
            runtime.snapshot.reasoning.clone(),
        );
        runtime.queued = Some(Queued {
            automatic_account: pending.automatic_account,
            prompt: prompt::LocalPrompt::new(pending.text, attachments),
            resolved_text: pending.resolved_text,
            model: pending.model,
            expected_permission: pending.expected_permission,
            device_draft_recipe: (pending.backend.is_some()
                && pending
                    .source
                    .launch
                    .recipe
                    .environment
                    .contains_key(REMEMBERED_DRAFT_PERMISSION))
            .then(|| pending.source.launch.recipe.clone()),
            draft: pending.candidate.clone(),
            shared_source: (!allow_local).then(|| CardKind::Chat(pending.source.clone())),
            chosen,
            since: None,
            rechecking: false,
            admission: None,
        });
        runtime.replace_edited_draft(text_editor::Content::new());
        runtime.error = None;
        runtime.view_refused = None;
        runtime.model_picker = None;
        runtime.close_account_picker();
        runtime.session = pending.candidate.clone();
        // The checkpoint saves the candidate here. Only the host's reservation
        // publishes it to the shared pane, together with its draft lineage.
        self.commit_chat_session(target.card, pending.candidate.clone());
        let pane_start = crate::terminal_ipc::PaneChatStart {
            registry: pending.registry,
            card: target.card,
            source: pending.source,
            allow_local,
        };
        if !pane_start.allow_local
            && let Some(scope) = &pending.scope
        {
            match self.first_send_admission(target.card, scope) {
                super::shared_views::FirstSendAdmission::Admitted => {}
                super::shared_views::FirstSendAdmission::Waiting => {
                    return self.hold_first_send(target, pane_start, scope.clone());
                }
                super::shared_views::FirstSendAdmission::Refused => {
                    return self.refuse_first_send(target, scope);
                }
            }
        }
        self.start_chat_with_admission(
            target.card,
            pending.candidate,
            chat::Intent::Start,
            None,
            false,
            None,
            Some(pane_start),
            None,
            false,
        )
    }

    pub(super) fn chat_update_resume_advanced(&self, card: CardId, point: &ResumePoint) -> bool {
        let runtime = match self.cards.get(&card) {
            Some(CardRuntime::Chat(runtime)) => Some(runtime),
            _ => self.chat_ui.parked.get(&card),
        };
        runtime.is_some_and(|runtime| {
            runtime.connected()
                && point.advanced_in(runtime.session.launch.provider, &runtime.latest_snapshot())
        })
    }

    /// Asks the conversation in `card` to pick up the work an update stopped,
    /// with `text`. The message is held like a queued follow-up, which the
    /// reader can see, change or take back, and goes out once the provider
    /// is ready and idle. A conversation whose provider stopped first takes
    /// the way back its pane offers, as pressing it would. `None` when the
    /// card cannot take a message.
    pub(super) fn resume_lost_work(
        &mut self,
        card: CardId,
        text: String,
        point: Option<ResumePoint>,
    ) -> Option<Task<Message>> {
        if !self.chat_takes_resume(card) {
            return None;
        }
        let waiting_for_workspace = self.workspace_holds_chat_start(card);
        let held = HeldUpdateResume { text, point };
        let starting = self.chat_start_pending(card);
        let fresh = self.chat_offers_fresh_conversation(card);
        match self.cards.get_mut(&card) {
            Some(CardRuntime::Chat(runtime)) if starting => {
                // What it attaches to says whether it takes the message.
                runtime.hold_update_resume(held);
                self.chat_ui
                    .resuming_on_attach
                    .insert(card, RESUME_RECOVERIES);
                self.persist();
                Some(Task::none())
            }
            Some(CardRuntime::Chat(runtime)) => {
                let readiness = runtime.readiness(false, fresh);
                runtime.hold_update_resume(held);
                let target = runtime.target;
                self.persist();
                Some(match readiness {
                    stopped::Readiness::Recovers(press) => {
                        if waiting_for_workspace {
                            self.chat_ui
                                .resuming_on_attach
                                .insert(card, RESUME_RECOVERIES);
                            Task::none()
                        } else {
                            self.chat_ui
                                .resuming_on_attach
                                .insert(card, RESUME_RECOVERIES - 1);
                            self.take_chat_recovery(target, press)
                        }
                    }
                    _ => self.dispatch_queued(target),
                })
            }
            _ => {
                self.chat_ui.held_for_start.insert(card, held);
                self.chat_ui
                    .resuming_on_attach
                    .insert(card, RESUME_RECOVERIES);
                self.persist();
                Some(if starting || waiting_for_workspace {
                    Task::none()
                } else {
                    self.reopen_stopped(card)
                })
            }
        }
    }

    fn resume_workspace_queued_recoveries(&mut self) -> Task<Message> {
        let cards = self
            .chat_ui
            .resuming_on_attach
            .keys()
            .copied()
            .collect::<Vec<_>>();
        Task::batch(
            cards
                .into_iter()
                .map(|card| match self.cards.get(&card) {
                    Some(CardRuntime::Chat(runtime)) => self.dispatch_queued(runtime.target),
                    _ if self.chat_ui.held_for_start.contains_key(&card)
                        && self.chat_takes_resume(card) =>
                    {
                        self.reopen_stopped(card)
                    }
                    _ => Task::none(),
                })
                .collect::<Vec<_>>(),
        )
    }

    /// Whether [`Self::resume_lost_work`] would take a message for `card`.
    pub(super) fn chat_takes_resume(&self, card: CardId) -> bool {
        // A pane still reopening a conversation is not saved until it starts
        // (see `persistent_workspace`), so a message held there would not
        // outlive the window closing first.
        if self.chat_closed_elsewhere(card) || self.reopen_pending(card) {
            return false;
        }
        let starting = self.chat_start_pending(card);
        match self.cards.get(&card) {
            // A draft has no conversation to resume.
            Some(CardRuntime::Chat(runtime)) if starting => !runtime.is_draft(),
            Some(CardRuntime::Chat(runtime)) => {
                runtime.readiness(false, self.chat_offers_fresh_conversation(card))
                    != stopped::Readiness::Cannot
            }
            _ => {
                starting
                    || self
                        .blocked_failure(card)
                        .is_some_and(|blocked| blocked.reopen.reopens())
            }
        }
    }

    /// Takes a stopped card's way back, as its pane's button would.
    fn take_chat_recovery(&mut self, target: Target, press: stopped::Press) -> Task<Message> {
        match press {
            stopped::Press::Reconnect => self.handle_chat_ui(Action::Reconnect(target)),
            stopped::Press::ResumeSaved => self.handle_chat_ui(Action::ResumeSaved(target)),
            stopped::Press::Reopen => self.reopen_stopped(target.card),
            stopped::Press::StartFresh | stopped::Press::SendAgain | stopped::Press::Close => {
                Task::none()
            }
        }
    }

    /// A recovered conversation may attach with a frozen page or have its
    /// history off screen. Recheck the provider's saved history at dispatch.
    pub(super) fn update_resume_dispatch_checked(
        &mut self,
        target: Target,
        turn: u64,
        checked: Vec<(u64, bool)>,
    ) -> Task<Message> {
        let Some(runtime) = self.chat_card_runtime_mut(target) else {
            return Task::none();
        };
        let mut advanced = Vec::new();
        for (id, continued) in checked {
            if let Some(guard) = runtime
                .resume_guards
                .iter_mut()
                .find(|guard| guard.id == id && guard.checked == Some((target, turn, false)))
            {
                guard.checked = Some((target, turn, true));
                if continued {
                    advanced.push(id);
                }
            }
        }
        if !advanced.is_empty() {
            runtime
                .followups
                .retain(|followup| !advanced.contains(&followup.id));
            let _ = runtime.present();
            self.persist();
        }
        self.dispatch_queued(target)
    }

    /// Takes the next step of sending a started draft's first message: its
    /// model, where one was chosen, and then the message.
    ///
    /// Nothing is sent before the provider says it takes commands, which the
    /// next snapshot to say so brings back here. A provider that cannot get
    /// that far says so by ending the conversation, which sends the card back
    /// to its draft with the reason. A model the conversation does not list is not
    /// waited for past [`MODEL_PATIENCE`]; the message is sent on the default
    /// instead, and the transcript says so.
    fn dispatch_queued(&mut self, target: Target) -> Task<Message> {
        let held = self.chat_ui.held_for_start.remove(&target.card);
        let prompts = self.chat_ui.held_for_update.remove(&target.card);
        let Some(runtime) = self.chat_card_runtime_mut(target) else {
            if let Some(held) = held {
                self.chat_ui.held_for_start.insert(target.card, held);
            }
            if let Some(prompts) = prompts {
                self.chat_ui.held_for_update.insert(target.card, prompts);
            }
            return Task::none();
        };
        if let Some(held) = held {
            runtime.hold_update_resume(held);
        }
        if let Some(prompts) = prompts {
            runtime.hold_update_prompts(prompts);
        }
        if runtime.discard_superseded_resumes() {
            if runtime.resume_guards.is_empty() {
                self.chat_ui.resuming_on_attach.remove(&target.card);
            }
            self.persist();
        }
        // A message to resume stopped work, held while its conversation
        // reopened, may find it reopened stopped: saved history read without
        // a provider, say. It then takes the pane's way back first. While
        // nothing can bring one back yet (its history still loading, say),
        // it waits for the change that can, as the message does.
        if !self.chat_start_pending(target.card)
            && self.chat_ui.resuming_on_attach.contains_key(&target.card)
        {
            let fresh = self.chat_offers_fresh_conversation(target.card);
            let readiness = self
                .chat_card_runtime_mut(target)
                .filter(|runtime| !runtime.followups.is_empty())
                .map(|runtime| runtime.readiness(false, fresh));
            match readiness {
                Some(stopped::Readiness::Cannot) => {}
                Some(stopped::Readiness::Recovers(press)) => {
                    if self.workspace_holds_chat_start(target.card) {
                        return Task::none();
                    }
                    if let Some(left) = self.chat_ui.resuming_on_attach.remove(&target.card)
                        && left > 1
                    {
                        self.chat_ui
                            .resuming_on_attach
                            .insert(target.card, left - 1);
                    }
                    return self.take_chat_recovery(target, press);
                }
                // Taken back, or it takes the message as it is.
                Some(stopped::Readiness::Takes) | None => {
                    self.chat_ui.resuming_on_attach.remove(&target.card);
                }
            }
        }
        // Held until a confirmed update is installed or given up, when the
        // update's own end dispatches it here or after the window reopens.
        if self.chat_held_for_update(target) {
            return Task::none();
        }
        let Some(runtime) = self.chat_card_runtime_mut(target) else {
            return Task::none();
        };
        let Some(handle) = runtime.handle().cloned() else {
            return Task::none();
        };
        if !runtime.commands.is_idle() || runtime.disconnected || runtime.resume_failed {
            return Task::none();
        }
        let latest = handle.snapshot();
        if latest.ready
            && !latest.busy
            && !latest.exited
            && runtime.commands.outgoing().next().is_none()
        {
            match runtime.settle_restored_prompts(target, &latest) {
                update_held::Settled::Unchanged => {}
                update_held::Settled::Waiting(task) => return task,
                update_held::Settled::Dropped => {
                    self.persist();
                    return self.dispatch_queued(target);
                }
            }
        } else if matches!(
            runtime.restored_wait,
            Some(update_held::RestoredWait::Publication { .. })
        ) {
            // Restored prompts are only waited for while nothing else
            // holds them: a turn that runs long is no reason to give up.
            runtime.restored_wait = None;
        }
        let Some(runtime) = self.chat_card_runtime_mut(target) else {
            return Task::none();
        };
        // Held follow-ups wait until a message just sent has shown, which
        // is when the turn it starts can be seen.
        if latest.ready
            && !latest.busy
            && !latest.exited
            && !(latest.history_loading && !runtime.resume_guards.is_empty())
            && !runtime.followups.is_empty()
            && runtime.commands.outgoing().next().is_none()
        {
            if !runtime.resume_guards.is_empty() {
                let turn = latest.turn_generation;
                let checks: Vec<_> = runtime
                    .resume_guards
                    .iter_mut()
                    .filter_map(|guard| {
                        if guard.checked.is_some_and(|(checked, generation, _)| {
                            checked == target && generation == turn
                        }) {
                            return None;
                        }
                        guard.checked = Some((target, turn, false));
                        Some((guard.id, guard.point.clone()))
                    })
                    .collect();
                if !checks.is_empty() {
                    let launch = runtime.session.launch.clone();
                    return super::update_resume::check_resume_dispatch(
                        target, turn, launch, checks,
                    );
                }
                if runtime
                    .resume_guards
                    .iter()
                    .any(|guard| guard.checked == Some((target, turn, false)))
                {
                    return Task::none();
                }
            }
            let (text, attachments) = runtime.combined_followups();
            // A queued message remains a prompt. Resolving it as an idle
            // slash command could discard everything combined after /compact.
            let command = match submission(&text, &latest, &attachments, PromptMode::Queue) {
                Ok(Command::Prompt {
                    text, attachments, ..
                }) => Command::Prompt {
                    text,
                    attachments,
                    mode: PromptMode::Send,
                },
                Ok(_) => unreachable!("queue submission always constructs a prompt"),
                Err(error) => {
                    // The follow-ups stay held until the reader changes
                    // them, and the composer says so for as long.
                    let ids: Vec<u64> = runtime.followups.iter().map(|f| f.id).collect();
                    let note = if ids.len() == 1 {
                        format!(
                            "Your waiting message can't be sent. {error} Take it back to change it."
                        )
                    } else {
                        format!(
                            "Your waiting messages can't be sent. {error} Take them back to change them."
                        )
                    };
                    runtime.note_standing(composer_note::Standing::Held(ids), note);
                    return Task::none();
                }
            };
            let ids = runtime
                .followups
                .iter()
                .map(|followup| followup.id)
                .collect();
            let message =
                commands::Outgoing::new(text, attachments, PromptMode::Send, &runtime.snapshot);
            return self.chat_send_step(
                target,
                command,
                Carrying::Followups(ids, message),
                None,
                LatestReader::Follow,
            );
        }
        let provider = runtime.session.launch.provider;
        let Some(queued) = runtime.queued.as_mut() else {
            return Task::none();
        };
        let snapshot = handle.snapshot();
        if snapshot.exited {
            // The error is the last the conversation reported, which is
            // not always why it stopped. A sign-in failure is why, and kept
            // in the provider's own words it offers the draft the sign-in
            // recovery a started conversation gets.
            let stopped = "The conversation stopped before it took the first message.";
            let error = match &snapshot.error {
                Some(error) if chat::requires_sign_in(provider, error) => error.clone(),
                Some(error) => format!("{stopped} Its last report: {error}"),
                None => stopped.to_owned(),
            };
            return self.revert_chat_draft(target, Some(error));
        }
        if !snapshot.ready {
            return Task::none();
        }
        if let Some(shown) = queued.expected_permission.as_deref() {
            let effective = snapshot.permission_mode.as_deref();
            if !draft_permission_preserves_authority(provider, Some(shown), effective) {
                let reason = if effective.is_some() {
                    "The provider started with a different permission mode. Review the mode and send again."
                } else {
                    "The provider couldn't confirm its permission mode. Your message is still in the composer."
                };
                return self.revert_chat_draft(target, Some(reason.into()));
            }
        }
        let waited = queued.since.get_or_insert_with(Instant::now).elapsed();
        if let Some((model, reasoning)) = queued.model.clone() {
            // ACP checks its current selection in the actor, where provider
            // updates can arrive ahead of the prompt.
            if !provider.speaks_acp()
                && snapshot.selected_model.as_ref() == Some(&model)
                && snapshot.reasoning == reasoning
            {
                queued.model = None;
            } else if let Some(listed) = snapshot.models.iter().find(|listed| listed.id == model) {
                // The ACP actor checks effort against the destination's
                // current catalog, which can change as it selects the model.
                let reasoning = if provider.speaks_acp() {
                    reasoning
                } else {
                    let reasoning =
                        reasoning.filter(|reasoning| listed.reasoning.contains(reasoning));
                    // A draft this message goes back to offers the effort it used.
                    if queued.chosen.0.as_ref() == Some(&model) {
                        queued.chosen.1.clone_from(&reasoning);
                    }
                    reasoning
                };
                return self.chat_send_step(
                    target,
                    Command::SetModel { model, reasoning },
                    Carrying::Nothing,
                    Some(QueuedStep::Model),
                    LatestReader::Follow,
                );
            } else if !snapshot.models.is_empty() || waited >= MODEL_PATIENCE {
                if provider.speaks_acp() {
                    return self.revert_chat_draft(
                        target,
                        Some(format!("This conversation does not offer {model}.")),
                    );
                }
                queued.model = None;
                // A draft this message goes back to offers what it ran on.
                queued.chosen = (None, None);
                runtime.note(format!(
                    "This conversation does not offer {model}, so this message will use its default model."
                ));
                self.reject_draft_model(provider, &model);
            } else {
                // The models it lists arrive in a later snapshot, which
                // brings this back; this is for the one that never comes.
                return queued.look_again(target, MODEL_PATIENCE - waited);
            }
        }
        let Some(runtime) = self.chat_card_runtime_mut(target) else {
            return Task::none();
        };
        let Some(queued) = runtime.queued.as_ref() else {
            return Task::none();
        };
        match submission(
            queued.submission_text(&snapshot),
            &snapshot,
            &queued.prompt.attachments,
            PromptMode::Send,
        ) {
            Ok(command) => self.chat_send_step(
                target,
                command,
                Carrying::Nothing,
                Some(QueuedStep::Prompt),
                LatestReader::Follow,
            ),
            Err(refusal) => self.revert_chat_draft(target, Some(refusal.into())),
        }
    }

    /// Carries on after a step of a queued first message was answered.
    ///
    /// ACP requires the chosen model before sending. If dispatch fails,
    /// return the message to its draft unless the transcript already shows
    /// the provider took it.
    fn queued_step_finished(
        &mut self,
        target: Target,
        step: QueuedStep,
        mut pending: commands::PendingCommand,
        result: Result<(), String>,
    ) -> Task<Message> {
        let Some(runtime) = self.chat_card_runtime_mut(target) else {
            return Task::none();
        };
        let provider = runtime.session.launch.provider;
        let Some(queued) = runtime.queued.as_mut() else {
            return Task::none();
        };
        let taken = match (step, result) {
            (QueuedStep::Model, Ok(())) => {
                queued.model = None;
                None
            }
            (QueuedStep::Model, Err(error)) if provider.speaks_acp() => {
                return self.revert_chat_draft(target, Some(error));
            }
            (QueuedStep::Model, Err(error)) => {
                let model = queued.model.take().map(|(model, _)| model);
                let name = model.as_deref().unwrap_or("the model");
                match chat::failure::DeliveryOutcome::parse(&error) {
                    // Claude did not take the request; the model itself may
                    // be fine, so it stays on offer.
                    // Whether the message itself is sent is reported apart.
                    Some(outcome) if outcome.unknown => runtime.note(format!(
                        "Claude hasn't confirmed the switch to {name} yet, so this message might not use it."
                    )),
                    Some(_) => runtime.note(format!(
                        "Claude didn't take the switch to {name}, so this message won't use it."
                    )),
                    None => {
                        tracing::warn!(%error, "a queued model choice was refused");
                        runtime.note(format!(
                            "{} couldn't be chosen, so this message won't use it.",
                            model.as_deref().unwrap_or("The model")
                        ));
                        if let Some(queued) = runtime.queued.as_mut() {
                            queued.chosen = (None, None);
                        }
                        if let Some(model) = model {
                            self.reject_draft_model(provider, &model);
                        }
                    }
                }
                None
            }
            (QueuedStep::Prompt, Ok(())) => Some(None),
            (QueuedStep::Prompt, Err(error))
                if provider == Provider::Omp
                    && error.starts_with(chat::failure::OMP_PROMPT_REFUSED) =>
            {
                let queued = runtime.queued.take().expect("first prompt still pending");
                runtime.restore_refused_omp_prompt(queued.prompt, pending.prompt_source.take());
                let _ = runtime.present();
                self.persist();
                return Task::none();
            }
            (QueuedStep::Prompt, Err(error)) => {
                // The conversation is new, so a message of the reader's in
                // it can only be this one.
                let arrived = runtime
                    .handle()
                    .is_some_and(|handle| handle.has_accepted_user_input());
                if !arrived
                    && !(provider == Provider::Omp
                        && chat::failure::DeliveryOutcome::parse(&error)
                            .is_some_and(|outcome| outcome.unknown))
                {
                    return self.revert_chat_draft(target, Some(error));
                }
                Some(Some(error))
            }
        };
        let Some(error) = taken else {
            return self.dispatch_queued(target);
        };
        let Some(runtime) = self.chat_card_runtime_mut(target) else {
            return Task::none();
        };
        let text = runtime
            .queued
            .take()
            .map(|queued| (queued.prompt.text().to_owned(), queued.prompt.attachments));
        let _ = runtime.present();
        let unconfirmed = provider == Provider::Omp
            && error.as_deref().is_some_and(|error| {
                chat::failure::DeliveryOutcome::parse(error).is_some_and(|outcome| outcome.unknown)
            });
        // A delivery report about a message that arrived anyway says
        // nothing more the reader can act on.
        if let Some(error) = error {
            match chat::failure::DeliveryOutcome::parse(&error) {
                Some(outcome) if outcome.unknown && provider == Provider::Omp => {
                    runtime.note(error);
                }
                None => runtime.note(format!(
                    "The first message arrived, but its sending reported: {error}"
                )),
                Some(_) => {}
            }
        }
        if let Some((text, attachments)) = text {
            if unconfirmed {
                if let Some(command) = pending.take_first_receipted_prompt() {
                    let mut outgoing = commands::Outgoing::new(
                        text,
                        attachments,
                        PromptMode::Send,
                        &runtime.snapshot,
                    );
                    outgoing.written = runtime.next_written;
                    runtime.next_written += 1;
                    runtime
                        .commands
                        .hold_unconfirmed(outgoing, command, false, None);
                    runtime.prepare_local_prompt();
                }
            } else {
                runtime.remember_with_attachments(text, attachments);
            }
        }
        runtime.refresh();
        if !unconfirmed && let Some((prompt, has_image)) = pending.first_prompt {
            self.name_channel_from_prompt(target, &prompt, has_image);
        }
        Task::none()
    }

    /// Returns a card whose conversation never took its first message to the
    /// draft it was started from, with the message back in the composer and
    /// `error` saying why, and gives up whatever the start left running.
    ///
    /// A conversation with nothing in it is not worth keeping, and a draft
    /// can be moved to another model, account or provider where the started
    /// conversation could not.
    fn revert_chat_draft(&mut self, target: Target, error: Option<String>) -> Task<Message> {
        let Some(provider) = self
            .chat_card_runtime_mut(target)
            .map(|runtime| runtime.session.launch.provider)
        else {
            return Task::none();
        };
        let mut snapshot = self.chat_draft_snapshot(provider);
        let Some(runtime) = self.chat_card_runtime_mut(target) else {
            return Task::none();
        };
        let Some(queued) = runtime.queued.as_ref() else {
            return Task::none();
        };
        let mut chosen = queued.chosen.clone();
        let shared_source = queued.shared_source.clone();
        let started = runtime.session.clone();
        if provider.speaks_acp()
            && let (Some(model), Some(effort), Some(handle)) =
                (&chosen.0, &chosen.1, runtime.handle())
        {
            let latest = handle.snapshot();
            if latest
                .reasoning_observed_at
                .as_ref()
                .is_some_and(|observed| observed.contains_key(model))
                && latest
                    .models
                    .iter()
                    .any(|listed| listed.id == *model && !listed.reasoning.contains(effort))
            {
                chosen.1 = None;
            }
        }
        let Some(mut draft) = runtime.unqueue() else {
            return Task::none();
        };
        if runtime.draft_model_chosen {
            // What the message went out on, which a refused model is not.
            draft_choice::set(&mut draft, &chosen);
        }
        (snapshot.selected_model, snapshot.reasoning) = chosen;
        let handle = match std::mem::replace(&mut runtime.connection, Connection::Draft) {
            Connection::Live(handle) => Some(handle),
            Connection::Draft | Connection::AwaitingAdmission | Connection::Connecting => None,
        };
        runtime.session = draft.clone();
        runtime.snapshot = Arc::new(snapshot);
        runtime.forget_transcript();
        let unsent = runtime.commands.abandon();
        runtime.commands.forget_unconfirmed();
        runtime.restore_outgoing(unsent);
        runtime.set_disconnected(false);
        runtime.error = error;
        runtime.refresh();
        self.observe_agent_activity_for_card(target.card, None);
        let Some(shared_source) = shared_source else {
            self.replace_chat_conversation(target.card, draft);
            return Task::batch([
                self.retire_chat(target.card, handle, Some(started)),
                self.load_draft_details(target),
            ]);
        };
        let retirement = self.chat_ui.next_target(target.card);
        self.chat_ui.first_send_rollbacks.insert(
            target.card,
            FirstSendRollback {
                target: retirement,
                composer: target,
                draft,
                started: started.clone(),
                shared_source,
            },
        );
        // Save the restored composer under the existing allocation. The
        // running descriptor stays in the shared view until teardown proves
        // the writer can accept the draft again.
        self.persist();
        self.end_chat_at(retirement, handle, Some(started), retire_conversation)
    }

    fn canonical_first_send_pane(&self, card: CardId) -> Option<&CardKind> {
        self.workspace_model.views.iter().find_map(|view| {
            view.panes
                .iter()
                .find(|pane| pane.id == card)
                .map(|pane| &pane.kind)
        })
    }

    /// A local candidate has no authority to replace the original shared
    /// draft. Put the composer and its saved identity back on the original
    /// draft, or follow the peer that changed the pane in the meantime.
    fn restore_unadmitted_first_send(&mut self, target: Target, source: CardKind) -> Task<Message> {
        let CardKind::Chat(source) = source else {
            return self.reconcile_shared_views();
        };
        let canonical = match self.canonical_first_send_pane(target.card) {
            Some(CardKind::Chat(shared)) if shared.id == source.id && shared.is_unstarted() => {
                shared.clone()
            }
            Some(_) => return self.reconcile_shared_views(),
            None => source.clone(),
        };
        let Some(runtime) = self.chat_card_runtime_mut(target) else {
            return Task::none();
        };
        runtime.session = source;
        self.replace_chat_conversation(target.card, canonical.clone());
        self.adopt_shared_draft_session(target.card, &canonical)
    }

    fn read_first_send_rollback(
        &self,
        target: Target,
        retired: bool,
        delay: Duration,
    ) -> Task<Message> {
        let scope = self.draft_start_scope(target.card);
        cosmic::task::future(async move {
            if !delay.is_zero() {
                tokio::time::sleep(delay).await;
            }
            let result =
                tokio::task::spawn_blocking(move || FirstSendWorkspace::read(target.card, scope))
                    .await
                    .map_err(|error| error.to_string())
                    .and_then(|result| result);
            Message::ChatUi(Action::FirstSendRollbackRead(target, retired, result))
        })
    }

    fn settle_first_send_rollback(&mut self, target: Target, retired: bool) -> Task<Message> {
        let Some(rollback) = self.chat_ui.first_send_rollbacks.remove(&target.card) else {
            return Task::none();
        };
        if !self.card_state(target.card).is_some_and(|state| {
            state.existence.is_open()
                && matches!(&state.kind, CardKind::Chat(session) if session.id == rollback.draft.id)
        }) || !matches!(self.cards.get(&target.card), Some(CardRuntime::Chat(runtime))
                if runtime.is_draft() && runtime.target == rollback.composer && runtime.session == rollback.draft)
        {
            return Task::none();
        }
        if retired
            && matches!(self.canonical_first_send_pane(target.card),
            Some(CardKind::Chat(shared)) if rollback.owns(shared))
        {
            if matches!(self.card_state(target.card).map(|state| &state.kind),
                Some(CardKind::Chat(saved)) if saved == &rollback.draft)
            {
                // An early Cancel can already have this draft locally while
                // the daemon holds the descriptor its start produced.
                self.persist();
            } else {
                self.replace_chat_conversation(target.card, rollback.draft);
            }
            return self.load_draft_details(rollback.composer);
        }
        self.restore_unadmitted_first_send(rollback.composer, rollback.shared_source)
    }

    /// Takes back a first message its conversation does not have yet.
    ///
    /// A start still under way is abandoned, which retires whatever it
    /// produces; a conversation that has started is given up, as one that
    /// never took its first message. A message already on its way cannot be
    /// taken back.
    fn cancel_queued(&mut self, target: Target) -> Task<Message> {
        let Some(runtime) = self.chat_card_runtime_mut(target) else {
            return Task::none();
        };
        let Some(queued) = &runtime.queued else {
            return Task::none();
        };
        if runtime
            .commands
            .iter()
            .any(|pending| pending.queued == Some(QueuedStep::Prompt))
        {
            return Task::none();
        }
        let kept_backup = queued.automatic_account
            && queued.device_draft_recipe.is_none()
            && queued.shared_source.is_none();
        if runtime.is_draft() {
            let shared_source = queued.shared_source.clone();
            let device_candidate = queued
                .device_draft_recipe
                .as_ref()
                .map(|_| queued.draft.clone());
            let draft = runtime.unqueue().expect("cancel has a queued draft");
            self.chat_ui.admission_holds.remove(&target.card);
            if let Some(Phase::Starting(attempt)) = self.chat_ui.phases.remove(&target.card)
                && attempt.reopening_admission.is_none()
            {
                self.chat_ui
                    .abandoned
                    .insert(attempt.target, attempt.session.clone());
                if let Some(shared_source) = shared_source {
                    self.chat_ui.first_send_rollbacks.insert(
                        target.card,
                        FirstSendRollback {
                            target: attempt.target,
                            composer: target,
                            draft,
                            started: attempt.session,
                            shared_source,
                        },
                    );
                    self.persist();
                    return Task::none();
                }
            }
            return match shared_source {
                Some(source) => self.restore_unadmitted_first_send(target, source),
                None => {
                    if device_candidate.is_some_and(|candidate| {
                        matches!(self.card_state(target.card).map(|state| &state.kind),
                            Some(CardKind::Chat(saved)) if saved == &candidate)
                    }) {
                        self.replace_chat_conversation(target.card, draft);
                        return self.adopt_stored_draft_session(target.card);
                    }
                    let stays_on_backup = kept_backup
                        && matches!(self.card_state(target.card).map(|state| &state.kind),
                            Some(CardKind::Chat(saved)) if saved == &draft);
                    let task = self.adopt_stored_draft_session(target.card);
                    if stays_on_backup {
                        self.note_cancelled_account_send(target);
                    }
                    task
                }
            };
        }
        let task = self.revert_chat_draft(target, None);
        if kept_backup {
            self.note_cancelled_account_send(target);
        }
        task
    }

    fn note_cancelled_account_send(&mut self, target: Target) {
        let Some(runtime) = self.chat_runtime(target) else {
            return;
        };
        let launch = &runtime.session.launch;
        let account = self
            .chat_account_name(launch.provider, &launch.recipe)
            .unwrap_or("another account")
            .to_owned();
        if let Some(runtime) = self.chat_runtime_mut(target) {
            runtime.note_attempt(format!(
                "Your message wasn’t sent. This conversation already moved to {account}."
            ));
        }
    }

    fn resume_history_navigation(&mut self, target: Target) -> Task<Message> {
        let Some(runtime) = self.chat_runtime_mut(target) else {
            return Task::none();
        };
        // A window that holds the item sought has answered the seek, so a
        // later one to the same item, after paging moved the window off it,
        // is sent again.
        let history = runtime.snapshot.history;
        if runtime.sought.is_some_and(|index| {
            index
                .checked_sub(history.before)
                .is_some_and(|offset| offset < runtime.window_items().count() as u64)
        }) {
            runtime.sought = None;
        }
        if !runtime.commands.is_idle()
            || runtime.queued.is_some()
            || runtime.disconnected
            || runtime.selected_subagent.is_some()
        {
            return Task::none();
        }
        let scroll = runtime.settled_history_scroll();
        let edge = runtime.scroll_memory.edge(None);
        // A hidden pane with follow-ups still receives updates. Otherwise
        // defer only the hold until it can see a fresh body, so it does not
        // prevent a page the reader already requested from finishing.
        if runtime.deferred_hold
            && (runtime.is_visible() || !runtime.followups.is_empty())
            && !runtime.presentation_evicted
        {
            let holding_live_window = matches!(
                runtime.deferred_page,
                None | Some(HistoryNavigation::EarlierEdge)
            ) && !runtime.window_held
                && !runtime.snapshot.has_later;
            // The acknowledgment itself can install a replacement. A visible
            // pane waits for its layout before interpreting the old position.
            if holding_live_window && scroll.is_none() && runtime.is_visible() {
                return Task::none();
            }
            runtime.deferred_hold = false;
            if holding_live_window {
                // A hidden pane never lays out the replacement, so its last
                // observation can only say whether the reader left the end.
                let left_end = scroll.map_or_else(
                    || !runtime.parent_scroll().at_bottom(),
                    |scroll| !scroll.at_bottom(),
                );
                if left_end {
                    if let Some(sought) = scroll.and_then(|scroll| runtime.history_index(scroll)) {
                        runtime.deferred_page = None;
                        return self.follow_into_history(target, sought);
                    }
                    if let Some(index) = runtime.live_window_end() {
                        return self.chat_send(target, Command::Seek { index }, false);
                    }
                }
            }
        }
        if scroll.is_none()
            && runtime
                .deferred_page
                .is_some_and(|page| page.needs_viewport(edge))
        {
            return Task::none();
        }
        let page = match runtime.deferred_page.take() {
            Some(page) => page,
            // A reader held at the start while its history is fetched is
            // what asks for the next page. A refresh, a reconnect or a
            // subagent read meanwhile can drop what was deferred; the reader
            // still waiting there resumes it.
            None if edge == Some(scroll::Edge::Start) => HistoryNavigation::Seek,
            // A reader can come to rest at the end of a held window without a
            // gesture saying so, when a page or a narrower layout brings it
            // to them. That end is the conversation's, as they were last
            // shown it, even where what arrived since was left out of a full
            // window. The next change they are told of has them follow it
            // again, so what arrived is loaded below them rather than left
            // as space to scroll into. A reader whose view is mostly the
            // space for earlier history, beside a window of a few short rows,
            // is going there instead.
            None if runtime.window_held
                && runtime.sought.is_none()
                && scroll.is_some_and(|scroll| {
                    scroll.at_bottom()
                        && matches!(
                            runtime.history_index(scroll),
                            None | Some(view::Sought::Latest)
                        )
                }) =>
            {
                return self.chat_send(target, Command::Refresh, false);
            }
            None => return Task::none(),
        };
        match page {
            HistoryNavigation::Latest if edge == Some(scroll::Edge::Latest) => {
                self.handle_chat_action(Action::Latest(target))
            }
            // The fetch survives Home, Find, or a wheel; its original snap does not.
            HistoryNavigation::Latest if runtime.needs_latest_history() => self.chat_send_step(
                target,
                Command::Refresh,
                Carrying::Nothing,
                None,
                LatestReader::Preserve,
            ),
            // Home since: the reader waits at the start instead.
            HistoryNavigation::Latest if edge != Some(scroll::Edge::Start) => Task::none(),
            HistoryNavigation::NewerEdge
                if scroll.is_some_and(view::Scroll::prefetch_later)
                    && runtime.snapshot.has_later =>
            {
                self.chat_send(target, Command::LoadLater, false)
            }
            HistoryNavigation::EarlierExplicit if runtime.snapshot.has_earlier => {
                self.chat_send(target, Command::LoadEarlier, false)
            }
            HistoryNavigation::EarlierEdge
                if scroll.is_some_and(view::Scroll::prefetch_earlier)
                    && runtime.snapshot.has_earlier =>
            {
                self.chat_send(target, Command::LoadEarlier, false)
            }
            HistoryNavigation::Seek | HistoryNavigation::ContinueSeek
                if runtime.snapshot.history_loading =>
            {
                runtime.deferred_page = Some(page);
                Task::none()
            }
            HistoryNavigation::Seek
            | HistoryNavigation::ContinueSeek
            | HistoryNavigation::Latest => {
                let sought = if edge == Some(scroll::Edge::Start) {
                    (runtime.snapshot.history.earlier() > 0).then(|| runtime.history_start())
                } else {
                    scroll.and_then(|scroll| runtime.history_index(scroll))
                };
                match sought {
                    Some(sought) => self.follow_into_history(target, sought),
                    None => Task::none(),
                }
            }
            _ => Task::none(),
        }
    }

    /// Brings the history the reader moved to, outside the loaded window,
    /// into it.
    fn follow_into_history(&mut self, target: Target, sought: view::Sought) -> Task<Message> {
        let Some(runtime) = self.chat_runtime_mut(target) else {
            return Task::none();
        };
        runtime.deferred_hold = false;
        match sought {
            view::Sought::Cached { index, at } => self.seek_history(target, index, Some(at)),
            // The provider hands history over a page at a time, back from
            // the oldest it has handed over. The window goes there, and each
            // page that arrives is followed by the next until it reaches the
            // reader, who waits in the space standing for it.
            view::Sought::Unfetched => {
                if !runtime.snapshot.has_earlier || runtime.earlier_page_failed {
                    return Task::none();
                }
                runtime.scroll_memory.release(scroll::Edge::Latest);
                runtime.scroll_memory.cancel_landing();
                if !runtime.commands.is_idle()
                    || runtime.queued.is_some()
                    || runtime.disconnected
                    || runtime.snapshot.history_loading
                {
                    runtime.deferred_page = Some(HistoryNavigation::Seek);
                    return Task::none();
                }
                runtime.deferred_page = Some(HistoryNavigation::ContinueSeek);
                if runtime.snapshot.history.before > 0 {
                    return self.seek_history(target, 0, None);
                }
                self.chat_send(target, Command::LoadEarlier, false)
            }
            // The reader at the conversation's start stays there, as Home
            // keeps them, while the window moves to its first item: the
            // space standing for unloaded history above them is gone once
            // it is all loaded, and nothing else would place them.
            view::Sought::Start => {
                runtime
                    .scroll_memory
                    .request_edge(runtime.selected_subagent.as_deref(), scroll::Edge::Start);
                let start = runtime.history_start();
                self.follow_into_history(target, start)
            }
            // The reader at the conversation's end is at its newest history,
            // as End takes them there.
            view::Sought::Latest => self.handle_chat_action(Action::Latest(target)),
        }
    }

    /// Scrolls `session`'s open conversation to the transcript item `item`,
    /// when its loaded window holds that item; whether it did.
    pub(super) fn reveal_transcript_item(
        &mut self,
        session: TerminalId,
        item: &str,
    ) -> Option<Task<Message>> {
        let (target, index) = self.cards.values().find_map(|runtime| {
            let CardRuntime::Chat(runtime) = runtime else {
                return None;
            };
            if runtime.session.id != session {
                return None;
            }
            let offset = runtime.window_items().position(|row| {
                let id = runtime.snapshot.items[row].id.as_str();
                chat::TranscriptPart::parse(id).map_or(id, |part| part.item) == item
            })?;
            Some((
                runtime.target,
                runtime.snapshot.history.before + u64::try_from(offset).ok()?,
            ))
        })?;
        Some(self.seek_history(target, index, Some(0.0)))
    }

    /// Moves the transcript window to the conversation's item at `index`,
    /// unless that is where it is already being moved.
    fn seek_history(&mut self, target: Target, index: u64, landing: Option<f32>) -> Task<Message> {
        let Some(runtime) = self.chat_runtime_mut(target) else {
            return Task::none();
        };
        runtime.scroll_memory.release(scroll::Edge::Latest);
        if !runtime.commands.is_idle()
            || runtime.queued.is_some()
            || runtime.disconnected
            || runtime.snapshot.history_loading
        {
            // A provider page can insert items ahead of an index. Recompute
            // it from the reader's position after the page arrives.
            runtime.scroll_memory.cancel_landing();
            runtime.deferred_page = Some(HistoryNavigation::Seek);
            return Task::none();
        }
        if let Some(at) = landing {
            runtime.scroll_memory.land(index, at);
            if runtime.deferred_page == Some(HistoryNavigation::ContinueSeek) {
                runtime.deferred_page = None;
            }
        }
        if runtime.sought == Some(index) {
            return Task::none();
        }
        runtime.sought = Some(index);
        self.chat_send(target, Command::Seek { index }, false)
    }

    fn chat_send(&mut self, target: Target, command: Command, clear_draft: bool) -> Task<Message> {
        let carrying = if clear_draft {
            Carrying::Draft
        } else {
            Carrying::Nothing
        };
        self.chat_send_step(target, command, carrying, None, LatestReader::Follow)
    }
    /// Sends `command`, which is `step` of a queued first message where that
    /// is given.
    fn chat_send_step(
        &mut self,
        target: Target,
        command: Command,
        carrying: Carrying,
        step: Option<QueuedStep>,
        latest_reader: LatestReader,
    ) -> Task<Message> {
        self.enqueue_chat_command(target, command, carrying, step, latest_reader)
            .unwrap_or_else(Task::none)
    }

    /// Wakes a silently parked conversation and queues `pending` to run once
    /// the resumed provider is live and ready.
    pub(super) fn wake_parked_chat(
        &mut self,
        target: Target,
        pending: IdleResumeAction,
    ) -> Task<Message> {
        if self.chat_start_pending(target.card) {
            return Task::none();
        }
        let reconnect = self.handle_chat_ui(Action::Reconnect(target));
        if let Some(Phase::Starting(attempt)) = self.chat_ui.phases.get(&target.card)
            && attempt.intent == chat::Intent::Resume
        {
            let attempted = attempt.target;
            if let Some(runtime) = self.chat_runtime_mut(target) {
                runtime.idle_resume = Some((attempted, pending));
            }
        }
        reconnect
    }

    fn dispatch_idle_resume(&mut self, target: Target, pending: IdleResumeAction) -> Task<Message> {
        match pending {
            IdleResumeAction::Submit { revision, mode } => {
                let same_draft = self
                    .chat_runtime(target)
                    .is_some_and(|runtime| runtime.revision == revision);
                if same_draft {
                    self.handle_chat_ui(Action::Submit(target, mode))
                } else {
                    Task::none()
                }
            }
            IdleResumeAction::PermissionMode { mode, remember } => {
                if let Some(runtime) = self.chat_runtime_mut(target) {
                    runtime.mode_to_remember = remember.then(|| mode.clone());
                }
                self.chat_send(target, Command::SetPermissionMode { mode }, false)
            }
            IdleResumeAction::Command(command) => {
                self.handle_chat_ui(Action::Command(target, command))
            }
        }
    }

    /// Sends a model or permission `command` chosen in `target`'s pane, or
    /// says at its composer why the conversation can't take it now.
    fn send_chat_choice(&mut self, target: Target, command: Command) -> Task<Message> {
        if let Some(refusal) = self.chat_choice_refusal(target, &command) {
            if let Some(runtime) = self.chat_runtime_mut(target) {
                // The picker it was chosen in closes, so the note shows.
                match command {
                    Command::SetPermissionMode { .. } => runtime.permission_picker = false,
                    _ => runtime.model_picker = None,
                }
                runtime.note_attempt(refusal);
            }
            return Task::none();
        }
        if self
            .chat_runtime(target)
            .is_some_and(Runtime::can_send_after_idle_resume)
        {
            return self.wake_parked_chat(target, IdleResumeAction::Command(command));
        }
        self.chat_send(target, command, false)
    }

    /// Why a started conversation can't take this choice, including how to
    /// reconnect when the pane offers a way back.
    fn chat_choice_refusal(&self, target: Target, command: &Command) -> Option<String> {
        let runtime = self.chat_runtime(target)?;
        let permissions = matches!(command, Command::SetPermissionMode { .. });
        let what = if permissions {
            "its permissions"
        } else {
            "the model"
        };
        if runtime.queued.is_some() {
            return Some(format!(
                "Your first message is still being sent. Change {what} after it."
            ));
        }
        if runtime.disconnected
            || runtime.handle().is_none()
            || (permissions && runtime.provider_stopped() && !runtime.silently_parked())
        {
            let fresh = self.chat_offers_fresh_conversation(target.card);
            return Some(match runtime.way_back("choose again", fresh) {
                Some(step) => step,
                None if runtime.provider_stopped() => format!(
                    "{} stopped, and this tab can't start it again, so {what} can't change here.",
                    runtime.session.launch.provider.label()
                ),
                None => format!(
                    "This conversation isn't connected, so {what} can't change until it is."
                ),
            });
        }
        if permissions {
            if runtime.snapshot.read_only_reason.is_some() {
                return Some(
                    "This conversation is read-only here, so its permissions can't change.".into(),
                );
            }
            if runtime.permission_change_waits_for_turn() {
                return Some(runtime.permission_change_turn_refusal());
            }
        }
        None
    }

    fn enqueue_chat_command(
        &mut self,
        target: Target,
        command: Command,
        carrying: Carrying,
        step: Option<QueuedStep>,
        latest_reader: LatestReader,
    ) -> Option<Task<Message>> {
        if self.chat_start_pending(target.card) || self.chat_closed_elsewhere(target.card) {
            return None;
        }
        let runtime = self.chat_runtime_mut(target)?;
        // The last snapshot can still advertise provider controls after a
        // failed resume. Keep local draft edits and history navigation
        // available without sending work to the stopped actor.
        if (runtime.provider_stopped() || runtime.snapshot.read_only_reason.is_some())
            && matches!(
                &command,
                Command::Prompt { .. }
                    | Command::Slash { .. }
                    | Command::Compact
                    | Command::RefreshPermissions
                    | Command::SetPermissionMode { .. }
                    | Command::UpdatePermissionSettings { .. }
                    | Command::DismissPermissionDenial { .. }
                    | Command::Answer { .. }
                    | Command::RemoveQueued { .. }
                    | Command::StartQueued { .. }
                    | Command::SendQueuedNow
            )
        {
            return None;
        }
        // A queued first message goes out ahead of anything else, and
        // nothing is sent past it while it waits. Anything else given while
        // a command is on its way waits behind it, in order.
        if runtime.disconnected
            || (runtime.queued.is_some() != step.is_some())
            || (step.is_some() && !runtime.commands.is_idle())
        {
            return None;
        }
        let handle = runtime.handle().cloned()?;
        if let Command::Answer {
            request_id, action, ..
        } = &command
            && !runtime.snapshot.requests.iter().any(|request| {
                &request.id == request_id
                    && request.actions.iter().any(|choice| &choice.id == action)
            })
        {
            return None;
        }
        if runtime.commands.repeats(&command) {
            return None;
        }
        if command == Command::LoadEarlier
            && (runtime.selected_subagent.is_some()
                || !runtime.snapshot.has_earlier
                || runtime.snapshot.history_loading
                || runtime.page_request.is_some())
        {
            return None;
        }
        if command == Command::LoadLater
            && (runtime.selected_subagent.is_some()
                || !runtime.snapshot.has_later
                || runtime.snapshot.history_loading
                || runtime.page_request.is_some())
        {
            return None;
        }
        // The ACK confirms dispatch, not arrival of the newest history.
        // Coalesce repeated gestures while that same navigation is in flight.
        if command == Command::Refresh
            && runtime
                .page_request
                .is_some_and(|(page, _)| page == view::Page::Latest)
        {
            return None;
        }
        runtime.next_command = runtime.next_command.wrapping_add(1);
        let id = runtime.next_command;
        let mut pending = commands::PendingCommand::new(id, &command);
        pending.queued = step;
        if runtime.session.launch.provider == Provider::Omp
            && matches!(command, Command::Prompt { .. })
        {
            let source = handle.session();
            pending.prompt_source = Some(Runtime::recovery_source(
                &source,
                source.launch.session_id.as_deref(),
            ));
            if step == Some(QueuedStep::Prompt) && command.awaits_prompt_receipt(Provider::Omp) {
                pending.keep_first_receipted_prompt(&command);
            }
        }
        match command {
            Command::Seek { .. } => runtime.window_held = true,
            Command::Refresh => runtime.window_held = false,
            _ => {}
        }
        if pending.page.is_some() || pending.seeks() {
            runtime.deferred_hold = false;
        }
        if let Some(page) = pending.page {
            if page == view::Page::Latest {
                match latest_reader {
                    LatestReader::Follow => runtime
                        .scroll_memory
                        .request_edge(None, scroll::Edge::Latest),
                    LatestReader::Preserve => {}
                }
                runtime
                    .scroll_memory
                    .preserve_refresh(id, runtime.snapshot.generation);
            }
            runtime.page_request = Some((page, runtime.snapshot.generation));
            match page {
                view::Page::Earlier => {
                    runtime.earlier_page_failed = false;
                    runtime.earlier_asked = Some(runtime.parent_scroll().content())
                }
                view::Page::Newer | view::Page::Latest => {
                    runtime.later_asked = Some(runtime.parent_scroll().content())
                }
            }
        }
        match carrying {
            Carrying::Nothing => {}
            Carrying::Followups(ids, message) => pending.carry_followups(ids, message),
            Carrying::Again(outgoing) => {
                pending.outgoing = Some(outgoing);
                runtime.prepare_local_prompt();
            }
            Carrying::Draft => {
                // The message leaves the composer now, for where it is going,
                // rather than when the provider answers: the reader can write
                // the next one meanwhile, and one the provider refuses comes
                // back with the reason.
                let text = runtime.composer.text().trim_end().to_owned();
                let attachments = runtime.take_attachments();
                runtime.finish_history_walk_after_send(&attachments);
                let mode = match &command {
                    Command::Prompt { mode, .. } => *mode,
                    _ => PromptMode::Send,
                };
                let mut outgoing =
                    commands::Outgoing::new(text, attachments, mode, &runtime.snapshot);
                outgoing.written = runtime.next_written;
                runtime.next_written += 1;
                pending.outgoing = Some(outgoing);
                runtime.prepare_local_prompt();
            }
        }
        runtime.error = None;
        let snapshot = runtime.snapshot.clone();
        let effect = runtime
            .commands
            .push(pending, command, &snapshot)
            .map_or_else(Task::none, |dispatch| {
                run_chat_command(target, dispatch, Some(handle))
            });
        // The command queue owns `id` as soon as push returns, even when
        // dispatch waits behind a command already in flight.
        Some(effect)
    }

    /// Sends the next command waiting behind one the provider has answered.
    fn next_chat_command(&mut self, target: Target) -> Task<Message> {
        let Some(runtime) = self.chat_runtime_mut(target) else {
            return Task::none();
        };
        let snapshot = runtime.snapshot.clone();
        let Some(dispatch) = runtime.commands.next(&snapshot) else {
            return Task::none();
        };
        let handle = runtime.handle().cloned().filter(|_| !runtime.disconnected);
        if runtime.presentation_evicted || handle.is_none() {
            runtime.commands.forget_draft_position();
        }
        run_chat_command(target, dispatch, handle)
    }
    /// [`Self::handle_chat_ui`] for the update loop, which also answers how
    /// much of the workspace projection the action changed.
    ///
    /// A visible streaming conversation brings several actions per
    /// presentation: its wake, then the layouts, prose and Find work the new
    /// text starts. Each confines itself to the conversation's own runtime
    /// unless it changes the facts [`ProjectionInputs`] holds, so it reports
    /// [`Projection::Unchanged`] then, rather than rebuilding every card's
    /// sidebar row and chrome. `None` leaves the update's own choice.
    pub(super) fn update_chat_ui(&mut self, action: Action) -> (Task<Message>, Option<Projection>) {
        let Some(scope) = action.local_scope() else {
            return (self.handle_chat_ui(action), None);
        };
        let before = ProjectionInputs::capture(self, scope);
        let task = self.handle_chat_ui(action);
        let projection = before.projection(&ProjectionInputs::capture(self, scope));
        (task, Some(projection))
    }

    fn current_completed_queue_target(&self, target: Target, receipt: &CompletedChatQueue) -> bool {
        self.card_state(target.card).is_some_and(|card| {
            card.existence.is_open()
                && match &card.kind {
                    CardKind::Chat(current) => receipt.matches(current),
                    CardKind::Terminal(_) => self.chat_ui.parked.contains_key(&target.card),
                    _ => false,
                }
        }) && match self.cards.get(&target.card) {
            Some(CardRuntime::Chat(runtime)) => Some(runtime),
            _ => self.chat_ui.parked.get(&target.card),
        }
        .is_some_and(|runtime| {
            runtime.target == target
                && runtime.reopening.is_none()
                && receipt.matches(&runtime.session)
        })
    }

    fn take_completed_chat_queues(
        &mut self,
        target: Target,
        session: &chat::Session,
    ) -> Vec<CompletedChatQueue> {
        self.chat_ui
            .completed_queues
            .remove(&target.card)
            .filter(|pending| pending.target == target)
            .map_or_else(Vec::new, |pending| {
                pending
                    .receipts
                    .into_iter()
                    .filter(|receipt| receipt.matches(session))
                    .collect()
            })
    }

    fn failed_start_completed_chat_queues(&mut self, target: Target) -> Task<Message> {
        let Some(Phase::Starting(attempt)) =
            self.chat_ui.phases.get(&target.card).filter(
                |phase| matches!(phase, Phase::Starting(attempt) if attempt.target == target),
            )
        else {
            return Task::none();
        };
        let source = attempt.session.clone();
        if !self.card_state(target.card).is_some_and(|card| {
            card.existence.is_open()
                && matches!(&card.kind, CardKind::Chat(current) if *current == source)
        }) {
            return Task::none();
        }
        self.materialize_replica_snapshot();
        let receipts = self.take_completed_chat_queues(target, &source);
        self.restore_completed_chat_queues(target.card, receipts, false)
    }

    /// One composer insertion preserves receipt order. Each receipt still has
    /// its own exact checkpoint and archive release.
    fn restore_completed_chat_queues(
        &mut self,
        card: CardId,
        receipts: Vec<CompletedChatQueue>,
        current_attached: bool,
    ) -> Task<Message> {
        let Some(source) = receipts.first().map(|receipt| receipt.source.id) else {
            return Task::none();
        };
        let runtime = match self.cards.get(&card) {
            Some(CardRuntime::Chat(runtime)) => Some(runtime),
            _ => self.chat_ui.parked.get(&card),
        };
        if runtime.is_some_and(|runtime| runtime.session.id != source) {
            return Task::none();
        }

        let complete_current = current_attached && receipts.iter().any(|receipt| receipt.current);
        let mut messages = Vec::new();
        let mut releases = Vec::new();
        let mut delivery = RecoveredDelivery::Undelivered;
        for receipt in receipts {
            let Some(key) = receipt.key else {
                continue;
            };
            let ids = receipt
                .messages
                .iter()
                .map(|message| message.id.clone())
                .collect();
            if !self.returned_chat_queue(card, key) {
                if RecoveredDelivery::for_provider_exit(receipt.source.launch.provider)
                    == RecoveredDelivery::Uncertain
                {
                    delivery = RecoveredDelivery::Uncertain;
                }
                messages.extend(receipt.messages);
                self.checkpoint_returned_chat_queue(card, key, card);
            }
            releases.push((receipt.source, key, ids));
        }

        let runtime = match self.cards.get_mut(&card) {
            Some(CardRuntime::Chat(runtime)) => Some(runtime),
            _ => self.chat_ui.parked.get_mut(&card),
        };
        if let Some(runtime) = runtime {
            let snapshot = runtime.latest_snapshot();
            runtime.restore_confirmed_queue(&snapshot, &messages, delivery);
            runtime.complete_exit_queue |= complete_current;
        } else {
            self.restore_saved_exit_queue(card, source, &messages, delivery);
        }
        if complete_current {
            self.chat_ui.waiting.remove(&card);
        }
        self.persist();
        Task::batch(releases.into_iter().map(|(source, key, ids)| {
            self.release_completed_queue_after_save(card, card, source, key, ids)
        }))
    }

    pub(super) fn release_completed_queue_after_save(
        &self,
        recipient: CardId,
        origin: CardId,
        source: chat::Session,
        key: ExitedQueueKey,
        ids: Vec<String>,
    ) -> Task<Message> {
        let Some(writer) = self.session.as_ref() else {
            return Task::none();
        };
        let Ok(receipt) = writer.request_pane_flush(recipient) else {
            return Task::none();
        };
        let store = writer.operation_store();
        // The queue came over `origin`'s connection, so its daemon keeps it,
        // even once `origin` has closed. One whose device nothing records any
        // more keeps it until that daemon is next asked.
        let endpoint = self.card_close_endpoint(origin);
        iced::Task::future(async move {
            let _ = tokio::task::spawn_blocking(move || {
                if !matches!(receipt.recv(), Ok(Ok(())))
                    || !matches!(store.has_returned_chat_queue(origin, key), Ok(true))
                {
                    return;
                }
                let release = endpoint
                    .ok()
                    .and_then(|endpoint| endpoint.socket_path().ok())
                    .and_then(|socket| crate::control::ControlClient::connect(&socket).ok())
                    .map(|mut client| client.commit_exited_chat_queue(source, ids));
                if let Some(Err(error)) = release {
                    tracing::debug!(%error, "Could not release the saved completed chat queue");
                }
            })
            .await;
        })
        .discard()
    }

    /// A fully decoded receipt comes from the daemon's completed actor. The
    /// presentation snapshot can still show an older queue when it arrives.
    fn restore_authenticated_chat_exit_queue(
        &mut self,
        card: CardId,
        source: TerminalId,
        provider: Provider,
        messages: &[chat::QueuedMessage],
    ) {
        let key = completed_queue_key(source, messages);
        let returned = key.is_some_and(|key| self.returned_chat_queue(card, key));
        let complete = messages.iter().all(|message| message.editable);
        let delivery = RecoveredDelivery::for_provider_exit(provider);
        let runtime = match self.cards.get_mut(&card) {
            Some(CardRuntime::Chat(runtime)) => Some(runtime),
            _ => self.chat_ui.parked.get_mut(&card),
        };
        if let Some(runtime) = runtime {
            if runtime.session.id != source {
                return;
            }
            if !returned {
                let snapshot = runtime.latest_snapshot();
                runtime.restore_confirmed_queue(&snapshot, messages, delivery);
            }
            runtime.complete_exit_queue |= complete || returned;
        } else if !returned {
            self.restore_saved_exit_queue(card, source, messages, delivery);
        }
        if complete || returned {
            self.chat_ui.waiting.remove(&card);
        }
        if !returned && let Some(key) = key {
            self.checkpoint_returned_chat_queue(card, key, card);
        }
        // Save the recovered composer before Ready or a later close can
        // change the original descriptor.
        self.persist();
    }

    /// Opens a link clicked in chat: in pane `source`, when it was, so a
    /// file link names that pane's computer's file.
    fn open_chat_url(&mut self, source: Option<CardId>, raw: &str) -> Task<Message> {
        match Url::parse(raw) {
            Ok(url) if matches!(url.scheme(), "https" | "http" | "file") => {
                self.open_clicked_link_from(source, url)
            }
            _ => {
                self.status = Some(TransientNotice::error(
                    "Only explicit HTTP, HTTPS, and local file links can be opened from chat.",
                ));
                Task::none()
            }
        }
    }

    pub(super) fn handle_chat_ui(&mut self, action: Action) -> Task<Message> {
        if let Some(target) = action
            .mutation_target()
            .or_else(|| action.submission_target())
            && self.chat_runtime_mut(target).is_some()
            && let Some(open) = self.open_automation_pane_for_input(target.card, || {
                super::automation_pane::Interaction::Chat(Box::new(action.clone()))
            })
        {
            return open;
        }
        let task = self.apply_chat_ui_action(action);
        self.unfold_emptied_queues();
        task
    }

    /// Opens each folded queue that has emptied, whatever emptied it: the
    /// provider's listing, a take-back or a send, so that the next message
    /// is not hidden as it arrives.
    fn unfold_emptied_queues(&mut self) {
        if self.chat_ui.folded_queues.is_empty() {
            return;
        }
        let folded = std::mem::take(&mut self.chat_ui.folded_queues);
        self.chat_ui.folded_queues = folded
            .into_iter()
            .filter(|target| {
                self.chat_runtime_mut(*target).is_some_and(|runtime| {
                    runtime.unfold_emptied_queue();
                    runtime.queue_collapsed
                })
            })
            .collect();
    }

    pub(super) fn keep_automation_composer_edit(
        &mut self,
        action: Action,
        allow_async_paste: bool,
    ) -> Option<Task<Message>> {
        // The old window may already be typing while the registry changes.
        // Keep local composer edits without acting on the retired handle.
        // An imminent reattachment also invalidates any pending paste job.
        let local = match &action {
            Action::Composer(_, text_editor::Action::Edit(text_editor::Edit::Paste(text))) => {
                allow_async_paste
                    || self
                        .chat_ui
                        .copied_images
                        .as_ref()
                        .is_none_or(|copied| copied.carried(text).is_empty())
            }
            Action::Composer(_, edit) => edit.is_edit(),
            Action::ComposerUndo(..) => true,
            Action::Paste(..) => allow_async_paste,
            _ => false,
        };
        local.then(|| self.apply_chat_ui_action(action))
    }

    fn apply_chat_ui_action(&mut self, action: Action) -> Task<Message> {
        // A refusal said since the last update answers the draft as it is.
        self.settle_composer_notes();
        if matches!(action, Action::ReopeningReady(..)) {
            return self.handle_chat_ui_inner(action);
        }
        if self.workspace_write_held() {
            let completing = match &action {
                Action::Ready(target, ready)
                    if self.chat_ui.attempt(target.card).is_some_and(|attempt| {
                        attempt.target == *target
                            && attempt
                                .recovery
                                .as_ref()
                                .is_some_and(|recovery| recovery.submit.is_none())
                    }) && ready.0.lock().is_ok_and(|result| {
                        matches!(result.as_ref(), Some(Err(failure))
                            if failure.recovery == chat::Recovery::NotAdmitted
                                && failure.message == crate::workspace_model::WORKSPACE_WRITER_UNAVAILABLE)
                    }) =>
                {
                    // An explicit recovery refused at admission has no
                    // candidate to publish once the writer returns.
                    None
                }
                Action::Ready(target, _) | Action::ReadyAfterExitedQueue(target, ..)
                    if self
                        .chat_ui
                        .attempt(target.card)
                        .is_some_and(|attempt| attempt.target == *target) =>
                {
                    Some(*target)
                }
                Action::ReturnedLocally(target, _) | Action::HandoffFinished(target, Ok(_))
                    if matches!(self.chat_ui.phases.get(&target.card),
                        Some(Phase::Returning { target: pending, close_requested: false, .. }) if pending == target) =>
                {
                    Some(*target)
                }
                _ => None,
            };
            if let Some(target) = completing {
                self.defer_chat_transition_until_writable(target, action);
                return Task::none();
            }
        }
        // A queued click on a retired child cannot select Main or move focus.
        if let Action::SelectSubagent(target, Some(id)) = &action
            && self.chat_runtime_mut(*target).is_none_or(|runtime| {
                !runtime
                    .snapshot
                    .subagents
                    .iter()
                    .any(|agent| &agent.id == id)
            })
        {
            return Task::none();
        }
        let closed_refresh = match &action {
            Action::Ready(target, _) | Action::ReadyAfterExitedQueue(target, ..) => Some(*target),
            _ => None,
        };
        // A choice returns the keyboard to the composer it was made for.
        // A press outside leaves it where the press put it, and Escape
        // returns it to the picker's opener (`DismissPicker`).
        let restore = match &action {
            Action::SelectSubagent(target, _)
            | Action::ChooseAccount(target, _)
            | Action::DraftModel(target, _, _)
            | Action::Model(target, _)
            | Action::Reasoning(target, _, _)
            | Action::PermissionMode(target, _) => {
                self.cards.get(&target.card).and_then(|card| match card {
                    CardRuntime::Chat(runtime)
                        if runtime.target == *target
                            && (runtime.picker_keyboard || runtime.model_picker.is_some()) =>
                    {
                        Some(*target)
                    }
                    _ => None,
                })
            }
            _ => None,
        };
        let mutation = match &action {
            Action::PastedImage(job, ..) => Some(job.target()),
            Action::PastedText(job, ..) | Action::PasteRefused(job, ..) => Some(job.target()),
            Action::PastedPlainText(input, ..) => Some(input.id().target().into()),
            Action::ImageSaved(job, ..) => Some(job.target()),
            Action::AttachmentsPrepared(job, ..) | Action::DropPrepared(job, ..) => {
                Some(job.target())
            }
            Action::HistoryOlder(target) | Action::HistoryNewer(target) => Some(*target),
            Action::Submit(target, _)
            | Action::RoutingUsageReady(target, _)
            | Action::RoutingUsageTimedOut(target, _)
            | Action::SubmitDraftWithPermission(target, ..) => Some(*target),
            _ => action.mutation_target(),
        };
        let recovery_target = match &action {
            Action::CommandFinished(target, ..) | Action::ProviderParkedBeforeSend(target, _) => {
                Some(*target)
            }
            _ => mutation,
        };
        let insertion_before = mutation.filter(|target| {
            self.chat_runtime_mut(*target)
                .is_some_and(|runtime| runtime.attachment_inserts.count() != 0)
        });
        let file_suggestions = match &action {
            Action::Composer(target, event)
                if !matches!(event, text_editor::Action::Scroll { .. }) =>
            {
                Some(*target)
            }
            Action::ComposerCursor(target, _)
            | Action::ComposerUp(target)
            | Action::ComposerUndo(target, _)
            | Action::HistoryOlder(target)
            | Action::HistoryNewer(target)
            | Action::AppendProviderDraft(target)
            | Action::AcceptSuggestion(target, _) => Some(*target),
            _ => None,
        }
        .map(|target| {
            // Only a failed listing needs to distinguish reopening from edits.
            let word = self
                .chat_runtime_mut(target)
                .filter(|runtime| {
                    runtime.is_visible() && runtime.file_suggestion_failure().is_some()
                })
                .and_then(|runtime| runtime.file_completion_word());
            (target, word)
        });
        let failed_start_cleanup = match &action {
            Action::Ready(target, ready)
                if self.chat_ui.completed_queues.contains_key(&target.card)
                    && ready
                        .0
                        .lock()
                        .is_ok_and(|result| result.as_ref().is_some_and(Result::is_err)) =>
            {
                self.failed_start_completed_chat_queues(*target)
            }
            _ => Task::none(),
        };
        // How a start on a conversation that is reconnecting by itself
        // failed, read before the handler takes the answer.
        let reattach_answer = match &action {
            Action::Ready(target, ready) if self.chat_ui.reattach.tracks(target.card) => Some((
                *target,
                ready.0.lock().ok().and_then(|result| {
                    result
                        .as_ref()
                        .and_then(|result| result.as_ref().err())
                        .map(|failure| failure.recovery)
                }),
                self.chat_ui
                    .attempt(target.card)
                    .is_some_and(|attempt| attempt.target == *target),
            )),
            _ => None,
        };
        let task = Task::batch([failed_start_cleanup, self.handle_chat_ui_inner(action)]);
        let task = if let Some(target) = recovery_target
            && self.chat_runtime_mut(target).is_some()
            && self.checkpoint_card_recovered_prompts(target.card)
        {
            Task::batch([task, self.save_snapshot_soon()])
        } else {
            task
        };
        let task = match reattach_answer {
            Some((target, refused, current)) => Task::batch([
                task,
                self.reattach_answered(target, refused, current, Instant::now()),
            ]),
            None => task,
        };
        let task = match insertion_before {
            Some(target)
                if self
                    .chat_runtime_mut(target)
                    .is_some_and(|runtime| runtime.attachment_inserts.count() == 0) =>
            {
                Task::batch([task, self.adopt_stored_draft_session(target.card)])
            }
            _ => task,
        };
        let task = match file_suggestions {
            Some((target, word)) => {
                Task::batch([task, self.refresh_file_suggestions(target, word)])
            }
            None => task,
        };
        self.reconcile_chat_failure_presentations();
        // A refusal said in this update answers the draft as it left it.
        self.settle_composer_notes();
        if let Some(target) = closed_refresh {
            self.sync_closed_chat_draft(target.card);
            if !matches!(self.chat_ui.phases.get(&target.card),
                Some(Phase::Starting(attempt)) if attempt.target == target)
                && self
                    .chat_ui
                    .completed_queues
                    .get(&target.card)
                    .is_some_and(|pending| pending.target == target)
            {
                self.chat_ui.completed_queues.remove(&target.card);
            }
        }
        if let Some(target) = restore
            && let Some(runtime) = self.chat_runtime_mut(target)
            && !runtime.account_picker
            && !runtime.permission_picker
            && runtime.model_picker.is_none()
        {
            runtime.picker_keyboard = false;
            return Task::batch([
                task,
                iced::widget::operation::focus(card_control_id(target.card, "chat-composer"))
                    .map(cosmic::Action::App),
            ]);
        }
        task
    }

    /// Ties each refusal said during an update to the draft it left (see
    /// [`Runtime::settle_composer_note`]).
    fn settle_composer_notes(&mut self) {
        let shown = self.cards.values_mut().filter_map(|card| match card {
            CardRuntime::Chat(runtime) => Some(runtime.as_mut()),
            _ => None,
        });
        let parked = self.chat_ui.parked.values_mut().map(Box::as_mut);
        for runtime in shown.chain(parked) {
            runtime.settle_composer_note();
        }
    }

    pub(super) fn reconcile_chat_failure_presentations(&mut self) {
        for card in self.cards.values_mut() {
            if let CardRuntime::Chat(runtime) = card
                && runtime.visible.load(Ordering::Relaxed)
            {
                runtime.reconcile_failure_ui();
            }
        }
    }

    fn handle_chat_ui_inner(&mut self, action: Action) -> Task<Message> {
        if let Some(card) = action.starts_session()
            && self.workspace_holds_chat_start(card)
        {
            self.say_in_chat(card, WORKSPACE_HOLDS_START);
            return Task::none();
        }
        if self.chat_submit_blocked(&action) {
            return Task::none();
        }
        if let Some(target) = action.settings_choice()
            && self.workspace_write_held()
            && self.pane_is_shared(target.card)
            && self
                .chat_runtime_mut(target)
                .is_some_and(|runtime| runtime.is_draft())
        {
            self.refuse_chat_workspace_write(target.card);
            return Task::none();
        }
        let focus = if let Action::Switch(card) = &action {
            self.workspace
                .focus(*card)
                .ok()
                .map(|update| self.apply_viewport(update, true, DurableChange::None))
        } else {
            None
        };
        let action = self.handle_chat_action(action);
        Task::batch(focus.into_iter().chain(std::iter::once(action)))
    }
    /// The reads of `runtime`'s transcript images, and of its draft's
    /// thumbnails while it is shown. A pane on another device than the
    /// window's primary reads none of them here, and each says why.
    fn chat_image_subscriptions(runtime: &Runtime) -> Vec<Subscription<Message>> {
        // The answer the last device check recorded: no update between it
        // and this can have moved the pane.
        let elsewhere = runtime.files_elsewhere.as_deref();
        let mut subscriptions = images::subscriptions(runtime, elsewhere);
        if runtime.visible.load(Ordering::Relaxed) {
            subscriptions.extend(runtime.thumbnails.subscriptions(runtime.target, elsewhere));
        }
        subscriptions
    }

    /// Has each conversation whose pane changed device since it was last
    /// looked at read again what it read or refused under the other: a
    /// pane refused as elsewhere shows its images once it is found to be
    /// the primary's, as the primary named by its own ID is after its
    /// handshake, and one that moved away keeps nothing read here.
    pub(super) fn reconcile_chat_file_devices(&mut self) -> Option<Task<Message>> {
        // With one device every pane is the primary's, as it was.
        if self.shows_one_device()
            && !self.cards.values().any(
                |runtime| matches!(runtime, CardRuntime::Chat(runtime) if runtime.files_elsewhere.is_some()),
            )
        {
            return None;
        }
        // Each device's name is looked up once a pass, however many panes
        // it holds; comparing it still notices a renamed device.
        let mut names: Vec<(crate::device::DeviceKey, String)> = Vec::new();
        let mut moved: Vec<(CardId, Option<String>)> = Vec::new();
        for (card, runtime) in &self.cards {
            let CardRuntime::Chat(runtime) = runtime else {
                continue;
            };
            let elsewhere = match self.card_elsewhere_device(*card) {
                None => None,
                Some(device) => {
                    let index = match names.iter().position(|(named, _)| *named == device) {
                        Some(index) => index,
                        None => {
                            names.push((device, super::device_refusals::computer_name(device)));
                            names.len() - 1
                        }
                    };
                    Some(names[index].1.as_str())
                }
            };
            if elsewhere != runtime.files_elsewhere.as_deref() {
                moved.push((*card, elsewhere.map(str::to_owned)));
            }
        }
        if moved.is_empty() {
            return None;
        }
        let mut tasks = Vec::with_capacity(moved.len());
        for (card, elsewhere) in moved {
            if let Some(CardRuntime::Chat(runtime)) = self.cards.get_mut(&card) {
                images::files_moved(runtime, elsewhere);
                // An `@` word being typed is answered for the pane's
                // device now.
                let target = runtime.target;
                tasks.push(self.refresh_file_suggestions(target, None));
            }
        }
        Some(Task::batch(tasks))
    }
    /// Answers a preview `action` for a pane on `on`, another computer than
    /// the window's primary, as failed, so its card says why instead of
    /// loading for ever.
    fn refuse_preview_elsewhere(&mut self, action: Action, on: &str) -> Task<Message> {
        match action {
            Action::LoadFigure(target, id) => self
                .chat_runtime_mut(target)
                .map_or_else(Task::none, |runtime| {
                    images::figure::refuse(runtime, id, &images_elsewhere(on))
                }),
            Action::ProbeFigures(target) => self
                .chat_runtime_mut(target)
                .map_or_else(Task::none, |runtime| {
                    images::figure::refuse_gathered(runtime, &images_elsewhere(on))
                }),
            Action::LoadPagePreview(target, id, dark) => self
                .chat_runtime_mut(target)
                .map_or_else(Task::none, |runtime| {
                    page_previews::refuse(runtime, id, dark, &page_elsewhere(on))
                }),
            _ => Task::none(),
        }
    }
    fn handle_chat_action(&mut self, action: Action) -> Task<Message> {
        if let Some(target) = action.device_files_target() {
            if let Action::Attach(_) = action {
                // Said under the composer, as the draft's other attachment
                // refusals are.
                if let Some(device) = self.card_elsewhere_device(target.card) {
                    if let Some(runtime) = self.chat_card_runtime_mut(target) {
                        runtime.note_attempt(super::device_refusals::elsewhere_notice(device));
                    }
                    return Task::none();
                }
            } else if self.refuse_card_elsewhere(target.card) {
                return Task::none();
            }
        }
        // A conversation connected on another device shows figures and
        // pages kept there; each is answered as one that can't be shown
        // here, rather than read from this computer.
        if let Some(target) = action.preview_read_target()
            && let Some(device) = self.card_elsewhere_device(target.card)
        {
            return self
                .refuse_preview_elsewhere(action, &super::device_refusals::computer_name(device));
        }
        if let Some(target) = action.settings_choice()
            && let Some(note) = self.chat_settings_unavailable(target.card)
        {
            if let Some(runtime) = self.chat_card_runtime_mut(target) {
                match action {
                    Action::ChooseAccount(..) => runtime.close_account_picker(),
                    Action::PermissionMode(..) => {
                        runtime.permission_picker = false;
                        runtime.composer_actions = false;
                    }
                    _ => runtime.model_picker = None,
                }
                runtime.note_attempt(note);
            }
            return Task::none();
        }
        if let Some(target) = action.mutation_target()
            && (self.chat_awaiting_admission(target.card)
                || self.chat_start_pending(target.card)
                || self
                    .card_state(target.card)
                    .is_none_or(|state| !state.existence.is_open()))
        {
            return Task::none();
        }
        if let Some(card) = action.starts_session()
            && (self.chat_awaiting_admission(card)
                || self.chat_closed_elsewhere(card)
                || self.refuse_chat_for_deleting_card(card))
        {
            return Task::none();
        }
        match action {
            Action::UpdateRecoveryAnswered(answer) => {
                return self.update_recovery_answered(answer);
            }
            Action::UpdateRecoveryDue => return self.update_recovery_due(),
            Action::ReattachDue(due) => return self.reattach_due(due, Instant::now()),
            Action::UpdateRecoveryReady => return self.release_update_recovery(),
            Action::SendAgain(target) => {
                if self.workspace_holds_chat_start(target.card) {
                    return Task::none();
                }
                let Some(runtime) = self.chat_runtime_mut(target) else {
                    return Task::none();
                };
                if !runtime.update_restore_released() {
                    return Task::none();
                }
                // Pressed with nothing to send, it still lets the refusal go.
                runtime.release_start_block();
                return self.handle_chat_ui_inner(Action::Submit(target, PromptMode::Send));
            }
            Action::ReopenStopped(card) => return self.reopen_stopped(card),
            Action::CopyClosedDraft(target, revision) => {
                return self.copy_closed_chat_draft(target, revision);
            }
            Action::DiscardClosedDraft(target, revision) => {
                return self.discard_closed_chat_draft(target, revision);
            }
            Action::PreparationAvailable => {
                for card in self.cards.values_mut() {
                    if let CardRuntime::Chat(runtime) = card {
                        runtime.resume_preparation();
                    }
                }
            }
            // Only a redraw, which every update brings.
            Action::MathRendered | Action::EditPreviewsRead => {}
            Action::FlowAvailable => {
                let targets: Vec<_> = self
                    .cards
                    .values()
                    .filter_map(|card| match card {
                        CardRuntime::Chat(runtime) if runtime.visible.load(Ordering::Relaxed) => {
                            Some(runtime.target)
                        }
                        _ => None,
                    })
                    .collect();
                let mut tasks = Vec::new();
                for target in targets {
                    for request in flow_layout::deferred_requests(target) {
                        tasks.push(self.handle_chat_action(Action::FlowRequest(target, request)));
                    }
                }
                return Task::batch(tasks);
            }
            Action::FlowRequest(target, request) => {
                if self.chat_runtime_mut(target).is_some()
                    && let Some(entry) = flow_layout::find(target, &request)
                {
                    match flow_layout::run(target, request.clone()) {
                        Ok(task) => return task,
                        Err(epoch) => entry.borrow_mut().defer(&request, epoch),
                    }
                }
            }
            Action::FlowReady(target, request, ready) => {
                if let Some(runtime) = self.chat_runtime_mut(target)
                    && let Some(entry) = flow_layout::find(target, &request)
                    && entry.borrow_mut().complete(&request, ready)
                {
                    let owns_request = |cached: &CachedItem| {
                        cached.flow_cache.find(request.id).is_some()
                            || cached
                                .tool_input
                                .iter()
                                .chain(cached.tool_output.iter())
                                .chain(cached.patches.iter())
                                .any(|tool| tool.flow_cache.find(request.id).is_some())
                    };
                    let parent_keys: Vec<String> = runtime
                        .cache
                        .iter()
                        .filter(|(_, cached)| owns_request(cached))
                        .map(|(key, _)| key.clone())
                        .collect();
                    if !parent_keys.is_empty() {
                        runtime.ensure_cache_synced();
                        let cache = runtime.cache.edit();
                        for key in &parent_keys {
                            if let Some(cached) = cache.get_mut(key) {
                                cached.revision = CachedItem::next_revision();
                                cached.flow_revision = cached.revision;
                            }
                        }
                        let mut dirty = runtime.dirty_transcript_items.borrow_mut();
                        let mut found_all = true;
                        for key in &parent_keys {
                            let mut matched = false;
                            for (index, item) in runtime.snapshot.items.iter().enumerate() {
                                if row_cache_key(&runtime.parent_cache_keys, item) == key.as_str() {
                                    dirty.mark_item(index);
                                    matched = true;
                                }
                            }
                            if !matched {
                                found_all = false;
                            }
                        }
                        if !found_all {
                            dirty.mark_all();
                        }
                        drop(dirty);
                        runtime.mark_cache_synced();
                    }
                    for cached in runtime.child_cache.values_mut().chain(
                        runtime
                            .kept_children
                            .iter_mut()
                            .flat_map(|child| child.cache.values_mut()),
                    ) {
                        if owns_request(cached) {
                            cached.revision = CachedItem::next_revision();
                            cached.flow_revision = cached.revision;
                        }
                    }
                    let bump_local = |local: &mut prompt::LocalPrompt| {
                        if local.presentation.flow.find(request.id).is_some() {
                            local.presentation.revision =
                                local.presentation.revision.wrapping_add(1);
                        }
                    };
                    if let Some(queued) = runtime.queued.as_mut() {
                        bump_local(&mut queued.prompt);
                    }
                    for outgoing in runtime.commands.outgoing_mut() {
                        bump_local(&mut outgoing.prompt);
                    }
                    for unconfirmed in runtime.commands.unconfirmed_mut() {
                        bump_local(&mut unconfirmed.outgoing.prompt);
                    }
                }
                return self.resume_current_find(target, true);
            }

            Action::LocalPromptPrepared(target, run, ready) => {
                if let Some(runtime) = self.chat_runtime_mut(target) {
                    runtime.refresh();
                    if runtime.visible.load(Ordering::Relaxed)
                        && let Some(source) =
                            runtime.local_prompt().map(|prompt| prompt.source.clone())
                        && let Some(prepared) = runtime
                            .preparation
                            .accept_local(target, run, &source, ready)
                        && let Some(prompt) = runtime.local_prompt_mut()
                    {
                        prepared.install_local(&mut prompt.presentation);
                        runtime.presentation_revision =
                            runtime.presentation_revision.wrapping_add(1);
                        runtime.find_navigation.changed_document();
                    }
                }
            }
            Action::MarkdownPrepared(target, id, run, ready) => {
                if let Some(runtime) = self.chat_runtime_mut(target) {
                    runtime.markdown_prepared(target, &id, run, ready);
                }
                return self.resume_current_find(target, true);
            }
            Action::RetryMarkdown(target) => {
                if let Some(runtime) = self.chat_runtime_mut(target)
                    && runtime.visible.load(Ordering::Relaxed)
                {
                    runtime.refresh();
                    runtime.preparation.retry();
                    runtime.prepare_local_prompt();
                    let snapshot = runtime.snapshot.clone();
                    runtime.prepare_transcript_cache(&snapshot);
                    runtime.refresh_find();
                }
            }
            Action::DraftModel(target, provider, model) => {
                return self.choose_draft_model(target, provider, model);
            }
            Action::ChooseAccount(target, id) => {
                return self.choose_chat_account(target, id);
            }
            Action::NewChatOnAvailableAccount(target) => {
                return self.new_chat_on_available_account(target);
            }
            Action::RecoverAccount(card, id) => return self.recover_chat_account(card, id),
            Action::RestoreAccount(card) => return self.restore_chat_account(card),
            Action::AccountRestored(card, request, result) => {
                return self.chat_account_restored(card, request, result.map(|home| *home));
            }
            Action::OpeningName(card, conversation, result) => {
                return self.opening_name_read(card, conversation, result);
            }
            Action::RetryOpeningName(card, conversation, due) => {
                return self.retry_opening_name(card, conversation, due, Instant::now());
            }
            Action::DraftPermissionResolved(target, read, reading) => {
                let starting = self.chat_start_pending(target.card);
                if let Some(runtime) = self.chat_card_runtime_mut(target)
                    && runtime.is_draft()
                    && runtime.draft_permission.pending == Some(read)
                    && runtime.draft_permission.matches(
                        runtime.session.launch.provider,
                        &runtime.session.launch.recipe,
                    )
                {
                    runtime.draft_permission.pending = None;
                    // A paste, final dictated words, or an in-flight start
                    // permission check may still be under way. Their Send keeps
                    // the mode it already showed.
                    let freeze = runtime.draft_permission.checking_start.is_some()
                        || ((runtime.session.launch.provider == Provider::Antigravity
                            || runtime.inherits_remembered_draft_permission())
                            && (starting
                                || runtime.attachment_inserts.admission.has_pending_send()
                                || runtime.has_deferred_dictation_send()));
                    if !freeze {
                        let (mode, allowed) = match reading {
                            DraftPermissionReading::Preview(mode) => (mode, None),
                            DraftPermissionReading::Device(resolution) => {
                                (resolution.mode, Some(resolution.apply_remembered))
                            }
                        };
                        runtime.draft_permission.device_allows_preference = allowed;
                        runtime.draft_permission.mode.clone_from(&mode);
                        if runtime.snapshot.permission_mode != mode {
                            Arc::make_mut(&mut runtime.snapshot).permission_mode = mode;
                        }
                    }
                }
            }
            Action::RefreshDraftPermissions => return self.refresh_draft_permissions(),
            Action::DraftSkills(target, launch, skills) => {
                if let Some(runtime) = self.chat_card_runtime_mut(target)
                    && runtime.is_draft()
                    && draft_choice::same_launch(&runtime.session.launch, &launch)
                    && let Some(skills) = skills
                {
                    Arc::make_mut(&mut runtime.snapshot).skills = skills;
                    runtime.completion.restart(true);
                }
            }
            Action::AccountPicker(target, open) => {
                // A sole account is shown for its usage, with no picker.
                let listed = if open {
                    self.chat_runtime_mut(target)
                        .map(|runtime| {
                            (
                                runtime.session.launch.provider,
                                runtime.session.launch.recipe.clone(),
                            )
                        })
                        .and_then(|(provider, recipe)| {
                            self.chat_accounts(provider, &recipe)
                                .filter(|accounts| accounts.choosable)
                                .map(|accounts| accounts.choices.len())
                        })
                } else {
                    None
                };
                let Some(runtime) = self.chat_runtime_mut(target) else {
                    return Task::none();
                };
                runtime.close_footer_menus();
                runtime.picker_keyboard = false;
                runtime.picker_opener = None;
                runtime.account_picker = listed.is_some() && runtime.choosing();
                runtime.model_picker = None;
                runtime.permission_picker = false;
                // A reopened search starts empty, as the model picker's does.
                runtime.account_query = listed
                    .filter(|count| runtime.account_picker && *count > ACCOUNTS_WITHOUT_SEARCH)
                    .map(|_| String::new());
                if runtime.account_query.is_some() {
                    // The field takes focus with the popup, however it
                    // opened, and the arrows walk from it into the list.
                    runtime.picker_keyboard = true;
                    runtime.picker_focus = 0;
                    return widget::text_input::focus(card_control_id(
                        target.card,
                        ACCOUNT_SEARCH_CONTROL,
                    ))
                    .map(cosmic::Action::App);
                }
            }
            Action::AccountQuery(target, query) => {
                if let Some(runtime) = self.chat_runtime_mut(target)
                    && runtime.account_picker
                    && let Some(current) = runtime.account_query.as_mut()
                {
                    *current = query;
                    // Typing happens in the field, which leads the arrows'
                    // walk through what it now finds, and the best match
                    // Enter takes is the list's first row.
                    runtime.picker_focus = 0;
                    return iced::widget::operation::snap_to(
                        card_control_id(target.card, ACCOUNT_LIST),
                        iced::widget::scrollable::RelativeOffset::START,
                    )
                    .map(cosmic::Action::App);
                }
            }
            Action::DispatchQueued(target) => {
                if let Some(runtime) = self.chat_runtime_mut(target) {
                    if let Some(queued) = runtime.queued.as_mut() {
                        queued.rechecking = false;
                    }
                    if let Some(update_held::RestoredWait::Publication { rechecking, .. }) =
                        runtime.restored_wait.as_mut()
                    {
                        *rechecking = false;
                    }
                }
                return self.dispatch_queued(target);
            }
            Action::RestoredPromptHistory(target, id, delivered) => {
                let Some(dropped) = self
                    .chat_card_runtime_mut(target)
                    .and_then(|runtime| runtime.accept_restored_history(id, delivered))
                else {
                    return Task::none();
                };
                if dropped {
                    self.persist();
                }
                return self.dispatch_queued(target);
            }
            Action::CancelQueued(target) => return self.cancel_queued(target),
            Action::RetryRefusedView(target) => return self.retry_refused_view_send(target),
            Action::Switch(card) => {
                if let Some(reason) = self.chat_switch_blocker(card) {
                    self.status = Some(
                        if self.chat_start_pending(card) || self.pending_terminal_spawn(card) {
                            TransientNotice::warning(reason.into_owned())
                        } else {
                            TransientNotice::error(reason.into_owned())
                        },
                    );
                    return Task::none();
                }
                if let Some(mut runtime) = self.chat_ui.parked.remove(&card) {
                    if let Some(terminal) = runtime.session.terminal.as_ref()
                        && let Some(origin) =
                            self.terminal_return_draft(terminal.id, Some(&runtime.session))
                    {
                        Arc::make_mut(&mut self.durable)
                            .kept_chat_drafts
                            .remove(&origin);
                    }
                    runtime.show(true);
                    runtime.refresh();
                    // Its labels missed whatever changed while it was parked.
                    runtime.pull_request_labels_built_from = None;
                    let session = runtime.session.clone();
                    if let Some(CardRuntime::Terminal(terminal)) =
                        self.cards.insert(card, CardRuntime::Chat(runtime))
                    {
                        self.retire_switched_terminal(terminal, &session);
                    }
                    self.commit_chat_session(card, session);
                    return Task::none();
                }
                match self.card_state(card).map(|state| &state.kind) {
                    Some(CardKind::Terminal(terminal)) => {
                        let source = terminal.continuity.live_proof();
                        let session = match conversion(terminal) {
                            Ok(session) => session,
                            Err(error) => {
                                self.status = Some(TransientNotice::error(error));
                                return Task::none();
                            }
                        };
                        if source.is_none() && !session.owns_codex_listener() {
                            // Nothing is running, so there is nothing to take
                            // over and no handoff to authorize: the same
                            // configuration opens a new conversation natively.
                            // Refusing here rejected the one case that needs no
                            // live process, which left a stopped agent terminal
                            // with no way into the chat at all.
                            //
                            // The new conversation opens as a card of its own
                            // beside the stopped terminal. It is not the
                            // terminal converted in place: a conversion is only
                            // ever the exact handoff of one conversation, and
                            // saved state refuses any other. Nor does it take
                            // the terminal's place, because the terminal still
                            // relaunches the conversation it ran, which would
                            // otherwise be lost in one click. That thread is
                            // deliberately not joined, because joining an
                            // existing thread means joining whichever process
                            // holds it and no process holds this one.
                            let Some(recipe) =
                                crate::model::agent_recovery::fresh_recipe(&session.launch.recipe)
                            else {
                                self.status = Some(TransientNotice::error(
                                    "This terminal's launch options cannot be reused for a native conversation.",
                                ));
                                return Task::none();
                            };
                            // A terminal still starting may yet run its agent,
                            // and then switches to chat as that agent.
                            if self.pending_terminal_spawn(card) {
                                self.status = Some(TransientNotice::warning(
                                    "This terminal is still starting. Switch once it has started or stopped.",
                                ));
                                return Task::none();
                            }
                            let terminal = terminal.id;
                            let draft_from =
                                self.reclaim_stopped_terminal_draft(card, terminal, &session);
                            let unrestricted = bypasses_approvals(&recipe);
                            let fresh = chat::Session {
                                native_continuity: Default::default(),
                                owned_codex_listener: None,
                                id: crate::model::TerminalId::new(),
                                launch: chat::Launch {
                                    recipe,
                                    session_id: None,
                                    ..session.launch
                                },
                                proof: None,
                                terminal: None,
                            };
                            self.status = Some(TransientNotice::warning(if unrestricted {
                                "This terminal's agent is not running, so a new conversation was opened beside it, with this terminal's approvals and sandbox left off."
                            } else {
                                "This terminal's agent is not running, so a new conversation was opened beside it."
                            }));
                            return self.insert_chat_card(fresh, Some(card), draft_from);
                        }
                        // The daemon reattaches its exact managed thread automatically.
                        // Unmanaged terminals are never matched by directory or recency.
                        let terminate = session.launch.provider != Provider::Codex;
                        return self.start_chat(
                            card,
                            session,
                            chat::Intent::Start,
                            source,
                            terminate,
                        );
                    }
                    Some(CardKind::Chat(_)) => {
                        if self
                            .card_state(card)
                            .is_none_or(|state| !state.existence.is_open())
                        {
                            return Task::none();
                        }
                        // Only a connected conversation with a confirmed
                        // identity can ask the daemon for its exact terminal;
                        // every other card still has a terminal to become.
                        let named = |runtime: &Runtime| {
                            runtime
                                .handle()
                                .is_some_and(|handle| handle.snapshot().session_id.is_some())
                        };
                        let runtime = match self.cards.get(&card) {
                            Some(CardRuntime::Chat(runtime))
                                if runtime.connected() && named(runtime) =>
                            {
                                runtime
                            }
                            Some(CardRuntime::Chat(runtime))
                                if runtime.transition_blocker().is_some() =>
                            {
                                self.status =
                                    runtime.transition_blocker().map(TransientNotice::error);
                                return Task::none();
                            }
                            _ => return self.return_chat_locally(card),
                        };
                        if let Some(reason) = runtime.handoff_blocker() {
                            self.status = Some(TransientNotice::error(reason));
                            return Task::none();
                        }
                        let Some(handle) = runtime.handle().cloned() else {
                            return Task::none();
                        };
                        let mut session = runtime.session.clone();
                        session.launch.session_id = handle.snapshot().session_id.clone();
                        let terminal = match return_terminal(&session) {
                            Ok(terminal) => terminal,
                            Err(error) => {
                                self.status = Some(TransientNotice::error(error));
                                return Task::none();
                            }
                        };
                        let target = runtime.target;
                        let _ = terminal;
                        self.forget_routing_send(card);
                        self.chat_ui.deferred_pane_resumes.remove(&card);
                        self.chat_ui.phases.insert(
                            target.card,
                            Phase::Returning {
                                target,
                                local: None,
                                close_requested: false,
                            },
                        );
                        return cosmic::task::future(async move {
                            let result =
                                tokio::task::spawn_blocking(move || handle.return_terminal())
                                    .await
                                    .map_err(|error| chat::StartFailure::from(error.to_string()))
                                    .and_then(|result| result);
                            Message::ChatUi(Action::HandoffFinished(target, result.map(Box::new)))
                        });
                    }
                    _ => return Task::none(),
                }
            }
            Action::RetainedCopyCommitted(card, result) => {
                if let Err(error) = result {
                    self.status = Some(TransientNotice::error(format!(
                        "The saved draft copy could not be stored: {error}. Keep this window open and retry saving."
                    )));
                } else if !self
                    .card_state(card)
                    .is_some_and(|state| state.existence.is_open())
                {
                    // An explicit disposal may have followed the checkpoint.
                    // Its ordinary snapshot remains the latest intention.
                    self.persist();
                }
                return Task::none();
            }
            Action::UpgradeCommitted(target, ready, result) => {
                match result {
                    Ok(()) => {
                        if let Some(Phase::Starting(attempt)) =
                            self.chat_ui.phases.get_mut(&target.card)
                            && attempt.target == target
                        {
                            attempt.upgrade_committed = true;
                        }
                    }
                    Err(failure) => {
                        // The upgraded actor keeps the card's own chat ID, so
                        // it is the conversation the card still names: it is
                        // let go, not closed, and a retry reconnects to it.
                        drop(ready.fail(format!(
                            "The upgraded conversation was not saved: {failure}. Its saved identity is retained; retry to reconnect."
                        )));
                    }
                }
                return self.dispatch(Message::ChatUi(Action::Ready(target, ready)));
            }
            Action::ReopeningCommitted(target, result) => {
                return self.finish_reopening_chat_checkpoint(target, result);
            }
            Action::ReopeningExpired(deadline) => {
                return self.expire_reopening_chats(deadline);
            }
            Action::ResumeCommitted(target, ready, result) => {
                match result {
                    Ok(()) => {
                        if let Some(Phase::Starting(attempt)) =
                            self.chat_ui.phases.get_mut(&target.card)
                            && attempt.target == target
                        {
                            attempt.resume_committed = true;
                        }
                    }
                    Err(failure) => {
                        // The successor runs under a new chat ID that the card
                        // may not name, so it is closed rather than left running
                        // beside the conversation the card still names. Nothing
                        // was sent to it, so closing it loses nothing; were the
                        // rebind in fact committed, the card reopens the closed
                        // successor from its saved history.
                        let started = ready.fail(format!(
                            "The reopened conversation was not saved: {failure}. Its saved identity is retained; retry to reopen it."
                        ));
                        let retire = started.map_or_else(Task::none, |handle| {
                            self.retire_chat(target.card, Some(handle), None)
                        });
                        return Task::batch([
                            retire,
                            self.dispatch(Message::ChatUi(Action::Ready(target, ready))),
                        ]);
                    }
                }
                return self.dispatch(Message::ChatUi(Action::Ready(target, ready)));
            }
            Action::AccountCommitted(target, ready, result) => {
                match result {
                    Ok(()) => {
                        if let Some(Phase::Starting(attempt)) =
                            self.chat_ui.phases.get_mut(&target.card)
                            && attempt.target == target
                            && let Some(recovery) = &mut attempt.recovery
                        {
                            recovery.committed = true;
                        }
                    }
                    Err(failure) => {
                        // The failed start then closes the replacement by its
                        // chat ID, as for any account recovery that failed.
                        drop(ready.fail(format!(
                            "The account change was not saved: {failure}. The original conversation is retained."
                        )));
                    }
                }
                return self.dispatch(Message::ChatUi(Action::Ready(target, ready)));
            }
            Action::DraftStartCheckpointed(target, attempt, result) => {
                return self.draft_start_checkpointed(target, attempt, result);
            }
            Action::HistoryResumeCheckpointed(target, attempt, result) => {
                return self.history_resume_checkpointed(target, attempt, result);
            }
            Action::DeviceDraftStartPermissionChecked(checked, result) => {
                return self.device_draft_start_permission_checked(*checked, result);
            }
            Action::LocalDraftStartPermissionChecked(checked, result) => {
                return self.local_draft_start_permission_checked(*checked, result);
            }
            Action::ReadyAfterExitedQueue(target, source, messages, ready) => {
                if matches!(self.chat_ui.phases.get(&target.card),
                    Some(Phase::Starting(attempt)) if attempt.target == target)
                {
                    self.materialize_replica_snapshot();
                }
                let cleanup = match (
                    self.chat_ui.phases.get(&target.card),
                    self.card_state(target.card),
                ) {
                    (Some(Phase::Starting(attempt)), Some(card))
                        if attempt.target == target
                            && attempt.session.id == source
                            && card.existence.is_open()
                            && matches!(&card.kind, CardKind::Chat(session) if *session == attempt.session) =>
                    {
                        // A standalone Start reads a completed direct actor
                        // before replacing it. Retained-helper retirement has
                        // its own lifetime and never releases that archive here.
                        let archive_source =
                            (matches!(attempt.intent, chat::Intent::Start | chat::Intent::Resume)
                                && !matches!(
                                    attempt.session.native_continuity,
                                    chat::NativeContinuity::RetainedClaudeActor { .. }
                                ))
                            .then(|| attempt.session.clone());
                        self.restore_authenticated_chat_exit_queue(
                            target.card,
                            source,
                            attempt.session.launch.provider,
                            &messages,
                        );
                        archive_source
                            .zip(completed_queue_key(source, &messages))
                            .map_or_else(Task::none, |(session, key)| {
                                self.release_completed_queue_after_save(
                                    target.card,
                                    target.card,
                                    session,
                                    key,
                                    messages.iter().map(|message| message.id.clone()).collect(),
                                )
                            })
                    }
                    _ => Task::none(),
                };
                return Task::batch([cleanup, self.handle_chat_ui(Action::Ready(target, ready))]);
            }
            Action::ReopeningReady(target, ready) => {
                let result = ready.0.lock().ok().and_then(|mut ready| ready.take());
                return result.map_or_else(Task::none, |result| {
                    self.finish_reopening_chat(target, result)
                });
            }
            Action::Ready(target, ready) => {
                let result = ready.0.lock().ok().and_then(|mut ready| ready.take());
                let Some(result) = result else {
                    return Task::none();
                };
                if let Some(session) = self.chat_ui.abandoned.remove(&target) {
                    // The card was closed while this start was in flight.
                    // Whatever the start produced is given up now; a failed
                    // start is still checked against the inventory, because a
                    // lost reply is not proof the daemon started nothing.
                    if let Some(rollback) = self.chat_ui.first_send_rollbacks.get_mut(&target.card)
                        && rollback.target == target
                    {
                        if let Ok(handle) = &result {
                            rollback.started = handle.session();
                        }
                        return self.end_chat_at(
                            target,
                            result.ok(),
                            Some(session),
                            retire_conversation,
                        );
                    }
                    return self.retire_chat(target.card, result.ok(), Some(session));
                }
                // Drain replica-only debt while the current start phase still
                // supplies the snapshot's admission projection. Recovery below
                // can commit identity authority without a complete snapshot.
                if matches!(self.chat_ui.phases.get(&target.card),
                    Some(Phase::Starting(attempt)) if attempt.target == target)
                {
                    self.materialize_replica_snapshot();
                }
                let Some(Phase::Starting(mut attempt)) = self
                    .chat_ui
                    .finish(target, |phase| matches!(phase, Phase::Starting(_)))
                else {
                    return Task::none();
                };
                let (account_source, account_committed, automatic_submit) = match attempt
                    .recovery
                    .take()
                {
                    Some(recovery) => (Some(recovery.source), recovery.committed, recovery.submit),
                    None => (None, false, None),
                };
                let upgrade = result
                    .as_ref()
                    .ok()
                    .and_then(|handle| handle.authenticated_upgrade_recovery());
                let resumed_source = result
                    .as_ref()
                    .ok()
                    .and_then(|handle| handle.resumed_from())
                    .cloned();
                if !self.card_state(target.card).is_some_and(|card| {
                    card.existence.is_open()
                        && match &card.kind {
                            CardKind::Chat(session) => {
                                attempt.shared_attachment.as_ref().map_or_else(
                                    || {
                                        account_source
                                            .as_ref()
                                            .or(upgrade.map(|recovery| recovery.source()))
                                            .or(resumed_source.as_ref())
                                            .map_or(session.id == attempt.session.id, |source| {
                                                session == source
                                                    || upgrade.is_some_and(|recovery| {
                                                        // The workspace can publish the exact
                                                        // successor before this reply arrives.
                                                        source == recovery.source()
                                                            && session == recovery.replacement()
                                                    })
                                            })
                                    },
                                    |attachment| session == attachment.session(),
                                )
                            }
                            CardKind::Terminal(session) => {
                                attempt.session.terminal.as_ref().is_some_and(|source| {
                                    source.id == session.id && source.launch == session.launch
                                })
                            }
                            _ => false,
                        }
                }) {
                    if let Some(attachment) = &attempt.shared_attachment {
                        // A late handle can only detach. The new projection
                        // must qualify independently before using this draft.
                        drop(result);
                        let retained =
                            self.retain_shared_upgrade_source(target.card, attachment.session());
                        self.persist();
                        return retained.0;
                    }
                    let terminal_changed = self.card_state(target.card).is_some_and(|card| {
                        card.existence.is_open()
                            && matches!(&card.kind, CardKind::Terminal(current)
                                if attempt.session.terminal.as_ref().is_some_and(|source|
                                    source.id != current.id || source.launch != current.launch))
                    });
                    // The conversation may have started, but this card can no longer
                    // hold it. Leaving it alone left a daemon writer and its
                    // provider process running with nothing on screen able to
                    // reach them, so the start is undone here.
                    let cleanup = match result {
                        Ok(handle) if self.shared_views.attached.contains(&target.card) => {
                            // This was an attachment to a daemon-owned shared actor.
                            // A peer removing its pane only detaches this client.
                            drop(handle);
                            Task::none()
                        }
                        Ok(handle) => self.retire_chat(target.card, Some(handle), None),
                        Err(_) => {
                            // A winning peer may have gained proof while this start was
                            // pending. Finish the attachment its model edge deferred.
                            self.adopt_stored_draft_session(target.card)
                        }
                    };
                    if terminal_changed {
                        return Task::batch([
                            cleanup,
                            self.drain_terminal(target.card, 0),
                            self.report_switch_failed(
                                target.card,
                                "The terminal changed while connecting. Try switching again.",
                                chat::Recovery::Retry,
                            ),
                        ]);
                    }
                    return cleanup;
                }
                self.startup_gate.initial_panes.settled(
                    target.card,
                    attempt
                        .shared_attachment
                        .as_ref()
                        .map_or(attempt.session.id, |attachment| attachment.session().id),
                );
                let result = match &attempt.shared_attachment {
                    Some(SharedChatAttachment::Reissued(canonical)) => result.and_then(|handle| {
                        if handle.session() != *canonical
                            || handle.proof() != canonical.proof
                            || handle.snapshot().session_id != canonical.launch.session_id
                        {
                            return Err(
                                "The daemon did not confirm the reissued conversation.".into()
                            );
                        }
                        Ok(handle)
                    }),
                    _ => result,
                };
                if result.is_err() && attempt.shared_attachment.is_some() {
                    // Unproved lineage cannot bind the saved Content to the
                    // canonical actor. Keep it as an inert copy and leave
                    // reconnection explicit; no provider restart is authorized.
                    if let Some(CardRuntime::Chat(runtime)) = self.cards.get_mut(&target.card) {
                        runtime.connection = Connection::AwaitingAdmission;
                    }
                    if let Some(pane) = self
                        .workspace_model
                        .views
                        .iter()
                        .flat_map(|view| &view.panes)
                        .find(|pane| {
                            pane.id == target.card
                                && matches!(&pane.kind, CardKind::Chat(session)
                                if Some(session) == attempt.shared_attachment.as_ref().map(SharedChatAttachment::session))
                        })
                        .cloned()
                    {
                        let retained = self.retain_unresolved_shared_upgrade(&pane);
                        self.persist();
                        return retained.0;
                    }
                    return Task::none();
                }
                // The card never learned its conversation, but its open agent
                // did: the provider named the thread after the card's
                // descriptor was written. The card takes that exact ID and
                // reopens the conversation instead of reporting it lost. An
                // account recovery's own start is not redirected.
                if let Err(failure) = &result
                    && account_source.is_none()
                    && failure.recovery == chat::Recovery::Fresh
                    && let Some(named) = self.open_agent_conversation(target.card, &attempt.session)
                {
                    tracing::info!(card = %target.card, "reopening the conversation the card's agent names");
                    if let Some(state) = self.card_state_mut(target.card) {
                        state.kind = CardKind::Chat(named.clone());
                    }
                    self.persist();
                    return self.start_chat(target.card, named, attempt.intent, None, false);
                }
                let result =
                    result.map_err(|failure| self.explain_missing_provider(target.card, failure));
                match result {
                    Ok(handle) => {
                        if let Some(SharedChatAttachment::Upgrade(canonical)) =
                            &attempt.shared_attachment
                            && handle.upgrade_recovery().is_none_or(|(source, resolved)| {
                                source != &attempt.session || resolved != canonical
                            })
                        {
                            self.status = Some(TransientNotice::error(
                                "The shared conversation did not confirm its saved upgrade lineage.",
                            ));
                            return Task::none();
                        }
                        if let Some(recovery) = handle.authenticated_upgrade_recovery() {
                            let source = recovery.source();
                            let resolved = recovery.replacement();
                            let replacement = handle.session();
                            if account_source.is_some()
                                || source != &attempt.session
                                || &replacement != resolved
                                || !recovery.validate()
                                || handle.snapshot().session_id != replacement.launch.session_id
                            {
                                self.status = Some(TransientNotice::error(
                                    "The provider did not confirm the exact upgraded conversation. Its saved identity is retained.",
                                ));
                                return Task::none();
                            }
                            if !attempt.upgrade_committed {
                                let receipt = self
                                    .session
                                    .as_ref()
                                    .ok_or_else(|| {
                                        crate::session::ChatRebindError::Failed(
                                            "Session storage is unavailable".into(),
                                        )
                                    })
                                    .and_then(|writer| {
                                        writer.rebind_authenticated_chat_upgrade(
                                            target.card,
                                            recovery.clone(),
                                        )
                                    });
                                self.chat_ui
                                    .phases
                                    .insert(target.card, Phase::Starting(attempt));
                                let ready = Ready(Arc::new(Mutex::new(Some(Ok(handle)))));
                                return cosmic::task::future(async move {
                                    let result = rebind_receipt(receipt)
                                        .await
                                        .map_err(|error| error.to_string());
                                    Message::ChatUi(Action::UpgradeCommitted(target, ready, result))
                                });
                            }
                        }
                        if let Some(source) = &resumed_source {
                            let replacement = handle.session();
                            if account_source.is_some()
                                || source != &attempt.session
                                || !chat::is_retained_resume_commit(source, &replacement)
                                // A successor started on a saved conversation
                                // names it in its first snapshot; one that the
                                // daemon proved has none starts its own.
                                || replacement.launch.session_id.as_ref().is_some_and(|id| {
                                    handle.snapshot().session_id.as_ref() != Some(id)
                                })
                            {
                                self.status = Some(TransientNotice::error(
                                    "The reopened conversation did not match the saved one. Its saved identity is retained.",
                                ));
                                return self.retire_chat(target.card, Some(handle), None);
                            }
                            if !attempt.resume_committed {
                                let receipt = self
                                    .session
                                    .as_ref()
                                    .ok_or_else(|| {
                                        crate::session::ChatRebindError::Failed(
                                            "Session storage is unavailable".into(),
                                        )
                                    })
                                    .and_then(|writer| {
                                        writer.rebind_chat_resume(
                                            target.card,
                                            source.clone(),
                                            replacement,
                                        )
                                    });
                                self.chat_ui
                                    .phases
                                    .insert(target.card, Phase::Starting(attempt));
                                let ready = Ready(Arc::new(Mutex::new(Some(Ok(handle)))));
                                return cosmic::task::future(async move {
                                    let result = rebind_receipt(receipt)
                                        .await
                                        .map_err(|error| error.to_string());
                                    Message::ChatUi(Action::ResumeCommitted(target, ready, result))
                                });
                            }
                        }
                        if let Some(source) = &account_source {
                            let replacement = handle.session();
                            if !chat::is_account_recovery(source, &replacement)
                                || handle.snapshot().session_id != source.launch.session_id
                            {
                                self.status = Some(TransientNotice::error(
                                    "The provider did not confirm the saved conversation. Its original account and identity are retained.",
                                ));
                                return self.retire_chat(target.card, Some(handle), None);
                            }
                            if !account_committed {
                                attempt.recovery = Some(AccountRecovery {
                                    source: source.clone(),
                                    committed: false,
                                    submit: automatic_submit,
                                });
                                self.chat_ui
                                    .phases
                                    .insert(target.card, Phase::Starting(attempt));
                                let receipt = self
                                    .session
                                    .as_ref()
                                    .ok_or_else(|| {
                                        crate::session::ChatRebindError::Failed(
                                            "Session storage is unavailable".into(),
                                        )
                                    })
                                    .and_then(|writer| {
                                        writer.rebind_chat_account(
                                            target.card,
                                            source.clone(),
                                            replacement,
                                        )
                                    });
                                let ready = Ready(Arc::new(Mutex::new(Some(Ok(handle)))));
                                return cosmic::task::future(async move {
                                    let result = rebind_receipt(receipt)
                                        .await
                                        .map_err(|error| error.to_string());
                                    Message::ChatUi(Action::AccountCommitted(target, ready, result))
                                });
                            }
                        }
                        if attempt.shared_attachment.is_some() {
                            Arc::make_mut(&mut self.durable)
                                .pending_chat_admissions
                                .remove(&target.card);
                        }
                        self.chat_ui.fresh_offers.remove(&target.card);
                        self.chat_ui.blocked_starts.remove(&target.card);
                        self.chat_ui.removed_accounts.remove(&target.card);
                        self.chat_ui.restorable_accounts.remove(&target.card);
                        let mut session = handle.session();
                        session.proof = handle.proof();
                        let completed = self.take_completed_chat_queues(target, &session);
                        let completed_here = completed.iter().any(|receipt| receipt.current);
                        let snapshot = handle.snapshot();
                        self.reclaim_terminal_return_draft(target.card, &attempt.session, &session);
                        // A saved proof names the daemon that hosted the
                        // conversation. Another daemon started its provider
                        // afresh, with none of the queue the last one held.
                        let other_daemon = attempt.session.proof.is_none()
                            || attempt.session.proof != session.proof;
                        let saved = self
                            .chat_ui
                            .waiting
                            .remove(&target.card)
                            .unwrap_or_default();
                        // A queue saved under an earlier daemon than the one
                        // this conversation last connected through is older
                        // than that connection: a build that keeps no queue
                        // ran in between, and the queue is no longer news.
                        // What a close stopped while its provider still held it
                        // is held nowhere now, and comes back with the reopened
                        // conversation unless the conversation shows it arrived.
                        let stopped_in_place = saved.stopped && attempt.session.id == session.id;
                        let (mut waiting, stopped) = if saved.stopped {
                            (Vec::new(), saved.messages)
                        } else if saved.host.is_some() && saved.host == attempt.session.proof {
                            (saved.messages, Vec::new())
                        } else {
                            (Vec::new(), Vec::new())
                        };
                        let channel_name = self.observe_channel_name(target, &snapshot);
                        let title = channel_name.as_ref().map(|(title, _)| title.clone());
                        let activity =
                            Activity::new(session.launch.provider, handle.take_activity());
                        handle.take_observed();
                        let visible = self.workspace.visibility(target.card)
                            == Some(VisibilityClass::Visible);
                        if let Some(CardRuntime::Chat(runtime)) = self.cards.get_mut(&target.card) {
                            // A provider that ended took its queue with it,
                            // whichever daemon starts the next one.
                            let previous = runtime.latest_snapshot();
                            if previous.exited
                                || runtime.resume_failed
                                || other_daemon
                                || resumed_source.is_some()
                            {
                                for message in runtime.waiting_messages_in(&previous) {
                                    if !waiting.iter().any(|saved| saved.id == message.id) {
                                        waiting.push(message);
                                    }
                                }
                            } else {
                                waiting.clear();
                            }
                            runtime.preparation.clear();
                            runtime.forget_local_presentations();
                            if runtime.retains_source_body() {
                                // The validated successor owns a new source,
                                // even if its generation and item IDs repeat.
                                runtime.warm = None;
                                runtime.release_transcript_caches();
                            }
                            runtime.retarget(target);
                            runtime.changes.reconnected();
                            runtime.connection = Connection::Live(handle);
                            runtime.model_picker = None;
                            runtime.close_account_picker();
                            if runtime.session.id != session.id {
                                runtime.restored_queue = None;
                            }
                            runtime.complete_exit_queue = false;
                            let previous_session =
                                std::mem::replace(&mut runtime.session, session.clone());
                            runtime.set_disconnected(false);
                            // Whatever the old handle was still sending may
                            // or may not have arrived. It comes back to the
                            // composer, which lets go of it if the
                            // conversation shows it did.
                            let after = runtime.commands.reconnecting_draft_position();
                            let unsent = runtime.commands.abandon();
                            if !unsent.is_empty() {
                                runtime.restore_outgoing(unsent);
                                if let Some(after) = after {
                                    runtime.await_reconnected_draft_echo(&previous_session, after);
                                }
                            }
                            // Request generations belong to the old handle. A
                            // restarted daemon can begin again at generation 1.
                            runtime.page_request = None;
                            runtime.deferred_page = None;
                            runtime.earlier_page_failed = false;
                            // A seek the old handle took may never have
                            // reached the daemon, so the same one is sent
                            // again rather than awaited.
                            runtime.sought = None;
                            runtime.earlier_asked = None;
                            runtime.later_asked = None;
                            runtime.error = None;
                            runtime.capacity_refusal = None;
                            runtime.resume_failed = false;
                            if attempt.intent == chat::Intent::Resume || !snapshot.exited {
                                runtime.terminal_handoff_stopped = false;
                            }
                            runtime.start_blocked = None;
                            runtime.logical_prose.release();
                            runtime.resume_source_pinned = false;
                            runtime.load_recovered_prompts(&self.durable.recovered_chat_prompts);
                            runtime.show(visible);
                            // Show the new connection's state at once, as a
                            // new runtime does, rather than the ended one's
                            // until the next publication: a resumed card must
                            // not offer Resume again in between.
                            runtime.refresh();
                        } else {
                            let mut runtime = Runtime::new(
                                target,
                                session.clone(),
                                Connection::Live(handle),
                                visible,
                                self.settings.syntax_theme(),
                            );
                            // Whatever was typed before this card last left the
                            // chat surface comes back with it.
                            self.restore_saved_draft(target.card, &mut runtime);
                            // Prompts an update held were written before
                            // anything this window can send here, so they
                            // are queued before anything can be.
                            if let Some(prompts) = self.chat_ui.held_for_update.remove(&target.card)
                            {
                                runtime.hold_update_prompts(prompts);
                            }
                            runtime.tool_groups_expanded = self.settings.chat_expand_tool_groups;
                            runtime.show(visible);
                            if let Some(CardRuntime::Terminal(terminal)) = self
                                .cards
                                .insert(target.card, CardRuntime::Chat(Box::new(runtime)))
                            {
                                self.retire_switched_terminal(terminal, &session);
                            }
                            // The same daemon still hosts the provider that
                            // held the saved queue, and lists what it holds.
                            if !other_daemon && resumed_source.is_none() {
                                waiting.clear();
                            }
                        }
                        // What the new provider lists is still waiting there,
                        // and what its history shows sent has arrived. The
                        // rest may never have reached the agent, or may have
                        // just before the last one went: either way it is the
                        // reader's to send again, edit or discard.
                        for message in stopped {
                            if !waiting.iter().any(|saved| saved.id == message.id) {
                                waiting.push(message);
                            }
                        }
                        let waiting = if completed_here && attempt.session.id == session.id {
                            Vec::new()
                        } else {
                            waiting.retain(|message| {
                                !completed.iter().any(|receipt| {
                                    receipt
                                        .messages
                                        .iter()
                                        .any(|returned| returned.id == message.id)
                                })
                            });
                            unaccounted(&snapshot, waiting)
                        };
                        let mut restored_waiting = !waiting.is_empty();
                        let mut draft_echo_settled = false;
                        if let Some(CardRuntime::Chat(runtime)) = self.cards.get_mut(&target.card) {
                            draft_echo_settled = std::mem::take(&mut runtime.draft_echo_settled);
                            if stopped_in_place {
                                restored_waiting |= runtime.restore_confirmed_queue(
                                    &snapshot,
                                    &waiting,
                                    RecoveredDelivery::Uncertain,
                                );
                            } else {
                                runtime.restore_waiting(waiting);
                            }
                            if !completed_here {
                                restored_waiting |= runtime.restore_exited_queue();
                            }
                        }
                        if let Some(CardRuntime::Chat(runtime)) = self.cards.get(&target.card) {
                            session = runtime.session.clone();
                        }
                        if matches!(
                            attempt.intent,
                            chat::Intent::Start | chat::Intent::RestoreExisting
                        ) && self.saved_history_resume_matches(target.card, &attempt.session)
                            && session.id == attempt.session.id
                            && session.launch.session_id == attempt.session.launch.session_id
                            && session.native_continuity.retains_provider()
                            && session
                                .proof
                                .as_ref()
                                .is_some_and(HostSessionProof::is_complete)
                            && snapshot.read_only_reason.is_none()
                        {
                            // Only a confirmed provider replacement turns the
                            // saved reader back into an ordinary conversation.
                            Arc::make_mut(&mut self.durable)
                                .history_chat_readers
                                .remove(&target.card);
                        }
                        let confirmed_idle_resume = !snapshot.exited
                            && (resumed_source.is_some()
                                || (attempt.intent == chat::Intent::Resume
                                    && session.id == attempt.session.id
                                    && snapshot.session_id == attempt.session.launch.session_id));
                        self.chat_ui.explicit_starts.remove(&target.card);
                        self.resolve_notice(NoticeKey::ChatAttach(target.card));
                        if account_source.is_some()
                            || resumed_source.is_some()
                            || attempt.shared_attachment.is_some()
                        {
                            // Shared projection may already hold the canonical
                            // descriptor. Still save the confirmed draft and
                            // removal of its pending marker after the receipt.
                            self.install_chat_session(target.card, session.clone());
                            self.persist();
                        } else {
                            self.commit_chat_session(target.card, session);
                        }
                        let queue_cleanup =
                            self.restore_completed_chat_queues(target.card, completed, true);
                        // The draft that now holds them and the queue saved
                        // without them are written together.
                        if title.is_some_and(|title| self.apply_reported_title(target.card, title))
                            || restored_waiting
                            || draft_echo_settled
                        {
                            self.persist();
                        }
                        if let Some((name, source)) = channel_name {
                            self.publish_observed_channel_name(target, name, source);
                        }
                        let opening_name =
                            self.request_opening_name(target).unwrap_or_else(Task::none);
                        let activity = match self.cards.get(&target.card) {
                            Some(CardRuntime::Chat(runtime)) => {
                                runtime.observed_activity(activity.state)
                            }
                            _ => activity,
                        };
                        self.observe_agent_activity_for_card(target.card, Some(activity));
                        // The client may have cached a limit or agent addresses
                        // before it attached, or their wakes were discarded while
                        // startup was pending. Read both from the installed handle
                        // once the sidebar's activity entry exists.
                        if let Some(CardRuntime::Chat(runtime)) = self.cards.get_mut(&target.card)
                            && let Some(handle) = runtime.handle().cloned()
                        {
                            runtime.usage_limit = handle.limit();
                            runtime.set_agent_addresses(handle.agent_addresses());
                            self.sidebar_state
                                .set_card_limited(target.card, runtime.usage_limit.is_some());
                            self.sidebar_state
                                .set_card_schedule(target.card, handle.schedule());
                        }
                        // A new request can reject before its first Changed
                        // wake reaches this window. Historical reopen alone
                        // does not manufacture a fresh limit occurrence.
                        if matches!(
                            attempt.intent,
                            chat::Intent::Start | chat::Intent::RetryStart | chat::Intent::Resume
                        ) && let Some(CardRuntime::Chat(runtime)) =
                            self.cards.get_mut(&target.card)
                            && matches!(
                                runtime.session.launch.provider,
                                Provider::Claude | Provider::Codex
                            )
                            && runtime.failure_ui.active_account_limit()
                        {
                            runtime.limit_refresh_pending = true;
                        }
                        let limits = self.refresh_chat_limit_accounts();
                        // Reports that raced the attachment woke nothing.
                        let usage = self.take_chat_account_usage(target);
                        let cancelled = automatic_submit.as_ref().and_then(|send| send.cancelled);
                        // Cancelling while the switch waited closed this
                        // connection's sending side, so the daemon ends it
                        // after this answer. The conversation is attached
                        // again over a new one, as Reconnect would, rather
                        // than reported as a lost connection.
                        let reattach = cancelled == Some(Cancelled::WhileWaiting);
                        let disconnect = attempt.disconnect.filter(|_| !reattach).or_else(|| {
                            let handle = self.chat_runtime_mut(target)?.handle()?;
                            (!reattach && !handle.is_connected())
                                .then(|| "Conversation connection closed".into())
                        });
                        // Use the ordinary disconnect path after installing
                        // the handle and any complete queue receipts, before
                        // trying to send the draft on that handle.
                        let disconnected = disconnect.is_some() || reattach;
                        let disconnect_task = disconnect.map_or_else(Task::none, |error| {
                            self.handle_chat_ui_inner(Action::Wake(
                                target,
                                Wake::Disconnected(error),
                            ))
                        });
                        if cancelled.is_some() {
                            // The switch went ahead before the person's
                            // cancel reached it. The conversation stays on
                            // the account that now holds it; only the send
                            // is taken back.
                            self.note_cancelled_account_send(target);
                        }
                        let idle_resume_action = match self.cards.get_mut(&target.card) {
                            Some(CardRuntime::Chat(runtime))
                                if confirmed_idle_resume && !disconnected =>
                            {
                                let matches = runtime
                                    .idle_resume
                                    .as_ref()
                                    .is_some_and(|(attempt_target, _)| *attempt_target == target);
                                if !matches {
                                    runtime.idle_resume = None;
                                    None
                                } else if runtime.snapshot.ready {
                                    runtime.idle_resume.take().map(|(_, pending)| pending)
                                } else {
                                    // Wait for the resumed provider's first ready Wake::Changed.
                                    None
                                }
                            }
                            Some(CardRuntime::Chat(runtime)) => {
                                runtime.idle_resume = None;
                                None
                            }
                            _ => None,
                        };
                        let automatic_mode = automatic_submit
                            .filter(|send| !disconnected && send.cancelled.is_none())
                            .and_then(|send| self.automatic_send_after_switch(target, send));
                        let submitted = if let Some(mode) = automatic_mode {
                            self.handle_chat_ui(Action::Submit(target, mode))
                        } else if let Some(pending) = idle_resume_action {
                            self.dispatch_idle_resume(target, pending)
                        } else {
                            Task::none()
                        };
                        // The focused pane's input takes the keyboard once it
                        // is drawn, unless the person chose another control
                        // while it attached. An attachment that finishes
                        // behind another pane leaves the keyboard with the
                        // one in use.
                        if self.workspace.focused() == Some(target.card) {
                            self.keyboard_owed = Some(target.card);
                        }
                        let restored_queue = self.check_saved_reopened_queue_scope(target.card);
                        if reattach {
                            // What would go over this connection goes over
                            // the next one, once it is attached.
                            let session = match self.cards.get(&target.card) {
                                Some(CardRuntime::Chat(runtime)) => Some(runtime.session.clone()),
                                _ => None,
                            };
                            let attach = session.map_or_else(Task::none, |session| {
                                self.start_chat(
                                    target.card,
                                    session,
                                    chat::Intent::Restore,
                                    None,
                                    false,
                                )
                            });
                            // A pane held for a reopen attaches with it.
                            // Any other that can't attach now is left to
                            // the window's own reconnecting, as after any
                            // lost connection.
                            let lost = if self.chat_start_pending(target.card)
                                || self.holds_reopen(target.card)
                            {
                                Task::none()
                            } else {
                                self.handle_chat_ui_inner(Action::Wake(
                                    target,
                                    Wake::Disconnected("Conversation connection closed".into()),
                                ))
                            };
                            return Task::batch([
                                self.observe_update_resume_advance(target.card),
                                self.check_update_resume_history(),
                                usage,
                                limits,
                                opening_name,
                                restored_queue,
                                queue_cleanup,
                                attach,
                                lost,
                            ]);
                        }
                        return Task::batch([
                            self.observe_update_resume_advance(target.card),
                            self.check_update_resume_history(),
                            submitted,
                            disconnect_task,
                            usage,
                            limits,
                            opening_name,
                            restored_queue,
                            queue_cleanup,
                            self.list_chat_models(target.card),
                            self.dispatch_queued(target),
                            self.show_refusal_on_reopen(target.card),
                        ]);
                    }
                    Err(failure)
                        if matches!(
                            self.cards.get(&target.card),
                            Some(CardRuntime::Chat(runtime)) if runtime.is_draft()
                        ) =>
                    {
                        // A draft whose first message could not start it
                        // stays a draft, with the message back where it was
                        // written. Whatever the start left in the daemon is
                        // given up, since a lost answer is not proof it
                        // started nothing; the next send starts afresh under
                        // an identity of its own.
                        // Each refusal follows the reader's own send, so
                        // each one asks for its account to be restored.
                        let account_refused =
                            matches!(failure.recovery, chat::Recovery::Account(_))
                                && attempt.session.launch.provider == Provider::Antigravity
                                && chat_account_home(&attempt.session).is_some();
                        if account_refused {
                            // The local account list can still be catching up
                            // with the daemon's refusal.
                            self.chat_ui.removed_accounts.insert(target.card);
                        }
                        let needs_link = account_refused
                            && !self.chat_account_is_listed(
                                Provider::Antigravity,
                                &attempt.session.launch.recipe,
                            );
                        let mut returning = None;
                        if let Some(CardRuntime::Chat(runtime)) = self.cards.get_mut(&target.card) {
                            returning = runtime.queued.as_ref().and_then(|queued| {
                                queued
                                    .shared_source
                                    .clone()
                                    .map(|source| (runtime.target, queued.draft.clone(), source))
                            });
                            runtime.unqueue();
                            runtime.capacity_refusal = (failure.recovery
                                == chat::Recovery::Capacity)
                                .then(|| failure.message.clone());
                            runtime.start_blocked = blocked_recovery::Reopen::of(failure.recovery);
                            // The relink controls explain this refusal and
                            // disappear when the home becomes available again.
                            runtime.error = (!needs_link).then_some(failure.message);
                        }
                        let retire = if let Some((composer, draft, shared_source)) = returning {
                            self.chat_ui.first_send_rollbacks.insert(
                                target.card,
                                FirstSendRollback {
                                    target,
                                    composer,
                                    draft,
                                    started: attempt.session.clone(),
                                    shared_source,
                                },
                            );
                            self.persist();
                            self.end_chat_at(
                                target,
                                None,
                                Some(attempt.session.clone()),
                                retire_conversation,
                            )
                        } else {
                            self.retire_chat(target.card, None, Some(attempt.session.clone()))
                        };
                        let restore = match failure.recovery {
                            chat::Recovery::Account(removed) => self.offer_chat_account_restore(
                                target.card,
                                &attempt.session,
                                removed,
                                true,
                            ),
                            chat::Recovery::UpdateRecovery => self.update_refused(),
                            _ => Task::none(),
                        };
                        return Task::batch([retire, restore]);
                    }
                    Err(failure)
                        if failure.recovery == chat::Recovery::AccountSwitchSourceClosed
                            && automatic_submit.is_some()
                            && account_source.is_some() =>
                    {
                        // The daemon proved the original stopped and refused
                        // before the alternate provider started. Resume from
                        // the original descriptor without the switch's submit.
                        let source = account_source.expect("checked account switch source");
                        if let Some(CardRuntime::Chat(runtime)) = self.cards.get_mut(&target.card) {
                            runtime.refresh();
                            runtime.session = source.clone();
                            runtime.resume_failed = true;
                            runtime.error = Some(failure.message);
                        }
                        return self.start_chat(
                            target.card,
                            source,
                            chat::Intent::Resume,
                            None,
                            false,
                        );
                    }
                    Err(failure)
                        if matches!(
                            failure.recovery,
                            chat::Recovery::Busy
                                | chat::Recovery::Unresponsive
                                | chat::Recovery::Unreached
                                | chat::Recovery::NotAdmitted
                        ) && account_source.is_some()
                            && automatic_submit.is_some() =>
                    {
                        // The daemon never admitted the automatic switch, so
                        // nothing moved: the conversation is still on its own
                        // account and the candidate never started, so there
                        // is nothing to retire and no account to restore.
                        // A send the person cancelled was withdrawn as they
                        // asked, and needs no explanation.
                        tracing::info!(card = %target.card, recovery = ?failure.recovery, reason = %failure.message, "the daemon did not admit an automatic account switch");
                        let cancelled = automatic_submit
                            .as_ref()
                            .is_some_and(|send| send.cancelled.is_some());
                        self.keep_unswitched_conversation(
                            target.card,
                            (!cancelled).then_some(&failure),
                        );
                        return Task::none();
                    }
                    Err(failure)
                        if failure.recovery == chat::Recovery::NotAdmitted
                            && account_source.is_some()
                            && automatic_submit.is_none() =>
                    {
                        // A refused recovery never started a candidate. Keep
                        // the original account problem and its recovery controls.
                        let note = if failure.message
                            == crate::workspace_model::WORKSPACE_WRITER_UNAVAILABLE
                        {
                            WAITING_FOR_WORKSPACE
                        } else {
                            &failure.message
                        };
                        self.say_in_chat(target.card, note);
                        return Task::none();
                    }
                    Err(failure)
                        if failure.recovery == chat::Recovery::Fresh
                            && attempt.session.launch.session_id.is_none()
                            && attempt.session.terminal.is_none()
                            && matches!(
                                self.card_state(target.card).map(|state| &state.kind),
                                Some(CardKind::Chat(_))
                            )
                            // An agent ran there, and giving up its card
                            // would end the agent and its conversation.
                            && !self.chat_runs_as_open_agent(target.card, &attempt.session)
                            // Nobody asked for this attempt, so it may not
                            // take the pane's transcript away either.
                            && !self.chat_ui.reattach.attaching(target) =>
                    {
                        // A conversation its provider never named, and that
                        // no CLI terminal of the reader's holds, has nothing
                        // to resume, so there is nothing to ask the reader
                        // about: the card opens as a draft, as it would have
                        // if nothing had started it. Chats opened before a
                        // first message started anything come back this way
                        // after an update.
                        // Nothing is left to reopen, so an earlier report
                        // that reopening failed no longer applies.
                        self.resolve_notice(NoticeKey::ChatAttach(target.card));
                        let mut draft = attempt.session.clone();
                        draft.reset_owned_codex_listener();
                        draft.proof = None;
                        self.chat_ui.fresh_offers.remove(&target.card);
                        self.chat_forget(target.card);
                        self.replace_chat_conversation(target.card, draft.clone());
                        let skills = self.open_chat_draft(target.card, draft);
                        return Task::batch([
                            skills,
                            self.end_chat(
                                target.card,
                                None,
                                Some(attempt.session),
                                give_up_failed_start,
                            ),
                        ]);
                    }
                    Err(mut failure) => {
                        // Starting over would give up the agent's card, so its
                        // conversation is refused for good, with Close to end it.
                        let unnamed_agent = failure.recovery == chat::Recovery::Fresh
                            && attempt.session.launch.session_id.is_none()
                            && self.chat_runs_as_open_agent(target.card, &attempt.session);
                        if unnamed_agent {
                            failure.recovery = chat::Recovery::Blocked;
                            failure.message = unnamed_agent_conversation(&attempt.session);
                        }
                        let blocked = if unnamed_agent {
                            Some(blocked_recovery::Reopen::UnnamedAgent)
                        } else {
                            blocked_recovery::Reopen::of(failure.recovery)
                        };
                        let mut running = Task::none();
                        let update_refused =
                            blocked == Some(blocked_recovery::Reopen::UpdateRecovery);
                        if let Some(reopen) = blocked {
                            self.chat_ui.blocked_starts.insert(
                                target.card,
                                blocked_recovery::BlockedStart {
                                    source: attempt.session.clone(),
                                    reopen,
                                    liveness: Default::default(),
                                },
                            );
                            if unnamed_agent {
                                running = self.ask_unnamed_agent_running(
                                    target.card,
                                    attempt.session.clone(),
                                );
                            }
                        } else {
                            self.chat_ui.blocked_starts.remove(&target.card);
                        }
                        let account_removed =
                            matches!(failure.recovery, chat::Recovery::Account(_))
                                || account_source.is_some();
                        if account_removed {
                            self.chat_ui.removed_accounts.insert(target.card);
                        }
                        let restore_account = match failure.recovery {
                            chat::Recovery::Account(removed) if account_source.is_none() => {
                                Some(removed)
                            }
                            _ => None,
                        };
                        // A card that cannot resume has to say what refused it
                        // and offer the action that answers that refusal, so
                        // the classification travels with the message rather
                        // than being re-guessed from its wording.
                        if failure.recovery == chat::Recovery::Fresh {
                            self.chat_ui.fresh_offers.insert(target.card);
                        } else {
                            self.chat_ui.fresh_offers.remove(&target.card);
                        }
                        let switch_notice = if let Some(CardRuntime::Chat(runtime)) =
                            self.cards.get_mut(&target.card)
                        {
                            runtime.capacity_refusal = (failure.recovery
                                == chat::Recovery::Capacity)
                                .then(|| failure.message.clone());
                            runtime.error = Some(failure.message);
                            runtime.start_blocked = blocked;
                            // A resume that failed leaves its card where it
                            // was, stopped with its conversation kept, so it
                            // tries again. Reconnecting instead would look for
                            // the actor the resume may already have ended.
                            runtime.resume_failed = attempt.intent == chat::Intent::Resume
                                && runtime.resumes_in_place();
                            runtime
                                .idle_resume
                                .take_if(|(attempt_target, _)| *attempt_target == target);
                            runtime.set_disconnected(!runtime.resume_failed);
                            self.observe_agent_activity_for_card(target.card, None);
                            Task::none()
                        } else if matches!(
                            self.card_state(target.card).map(|state| &state.kind),
                            Some(CardKind::Chat(_))
                        ) {
                            if failure.recovery == chat::Recovery::Capacity {
                                self.chat_ui.capacity_offers.insert(target.card);
                            } else {
                                self.chat_ui.capacity_offers.remove(&target.card);
                            }
                            self.fail_runtime_with(
                                target.card,
                                failure.message.clone(),
                                terminal_failure::Failure::ChatStart {
                                    source: Box::new(attempt.session.clone()),
                                    message: failure.message.clone(),
                                },
                            );
                            if update_refused
                                || blocked.is_some_and(blocked_recovery::Reopen::reopens)
                            {
                                // The pane says what the update did to it and
                                // offers what works now, so an error that it
                                // could not reopen would only alarm.
                                self.resolve_notice(NoticeKey::ChatAttach(target.card));
                            } else {
                                // The notice says what the reader lost in their
                                // terms; the pane keeps the daemon's reason, and
                                // the attempt that succeeds withdraws the notice.
                                let pane = self
                                    .notice_pane_name(target.card)
                                    .unwrap_or_else(|| "a conversation".to_owned());
                                // A launch that names no conversation had none to
                                // reopen: starting it is what failed.
                                // An agent's conversation that ran is reopened,
                                // even though it was never named.
                                let verb = if attempt.intent == chat::Intent::Start
                                    && attempt.session.launch.session_id.is_none()
                                    && !unnamed_agent
                                {
                                    "start"
                                } else {
                                    "reopen"
                                };
                                self.status = Some(
                                    TransientNotice::error(format!("Could not {verb} {pane}."))
                                        .with_details(failure.message)
                                        .with_key(NoticeKey::ChatAttach(target.card)),
                                );
                            }
                            Task::none()
                        } else {
                            // Failed recognition/attachment must never replace or
                            // tear down the user's still-running terminal.
                            self.report_switch_failed(
                                target.card,
                                failure.message,
                                failure.recovery,
                            )
                        };
                        let cleanup = if account_source.is_some() {
                            self.retire_chat(target.card, None, Some(attempt.session.clone()))
                        } else {
                            Task::none()
                        };
                        // A start that lost the shared pane to a conversation
                        // another window began shows that conversation, not
                        // the refused one, whose only action would close it.
                        let moved_on = self
                            .workspace_model
                            .views
                            .iter()
                            .flat_map(|view| &view.panes)
                            .any(|pane| {
                                pane.id == target.card
                                    && matches!(&pane.kind, CardKind::Chat(canonical)
                                        if self.chat_shows_replaced_conversation(target.card, canonical))
                            });
                        // A superseded attempt cannot restore its account on
                        // behalf of the conversation this pane now holds.
                        let restore = if !moved_on && let Some(removed) = restore_account {
                            self.offer_chat_account_restore(
                                target.card,
                                &attempt.session,
                                removed,
                                false,
                            )
                        } else {
                            Task::none()
                        };
                        return Task::batch([
                            self.drain_terminal(target.card, 0),
                            if moved_on {
                                self.reconcile_shared_views()
                            } else {
                                Task::none()
                            },
                            cleanup,
                            running,
                            if update_refused && !moved_on {
                                self.update_refused()
                            } else {
                                Task::none()
                            },
                            switch_notice,
                            if account_removed {
                                self.reload_registry()
                            } else {
                                Task::none()
                            },
                            restore,
                        ]);
                    }
                }
            }
            Action::ChatCloseAccepted(target, handoff) => {
                return self.background_close_accepted(target, handoff);
            }
            Action::ChatCloseOutcome(target, receipt, outcome) => {
                return self.background_close_outcome(target, receipt, outcome);
            }
            Action::ChatCloseAcknowledgementsFinished {
                attempted,
                acknowledged,
                retry,
            } => {
                return self.chat_close_acknowledgements_finished(attempted, acknowledged, retry);
            }
            Action::RetryChatCloseAcknowledgements => {
                self.chat_ui.chat_close_acknowledgements_pending = false;
                return self.acknowledge_saved_chat_closes();
            }
            Action::Retired(target, result) => {
                if self.chat_ui.background_closes.contains_key(&target) {
                    return self.background_close_finished(target, result);
                }
                if !self.chat_ui.retiring.remove(&target) {
                    return Task::none();
                }
                let retired = result.is_ok();
                if let Err(error) = result {
                    self.status = Some(TransientNotice::error(format!(
                        "A conversation this app gave up could not be confirmed stopped: {error}"
                    )));
                }
                if self
                    .chat_ui
                    .first_send_rollbacks
                    .get(&target.card)
                    .is_some_and(|rollback| rollback.target == target)
                {
                    // Retirement uses a different connection from the model observer.
                    // Its reply can arrive before the reservation reaches this window.
                    return self.read_first_send_rollback(target, retired, Duration::ZERO);
                }
            }
            Action::FirstSendRollbackRead(target, retired, result) => {
                if !self
                    .chat_ui
                    .first_send_rollbacks
                    .get(&target.card)
                    .is_some_and(|rollback| rollback.target == target)
                {
                    return Task::none();
                }
                let observed = match result {
                    Ok(observed) if self.workspace_model.observes_registry(observed.registry()) => {
                        observed
                    }
                    Ok(_) => {
                        return self.read_first_send_rollback(
                            target,
                            retired,
                            Duration::from_secs(5),
                        );
                    }
                    Err(error) => {
                        tracing::debug!(card = %target.card, %error, "Waiting for the shared pane after a retired first send");
                        return self.read_first_send_rollback(
                            target,
                            retired,
                            Duration::from_secs(5),
                        );
                    }
                };
                // Adopt the verified view while the hold still masks the
                // local draft. Its revision becomes the basis of our edit.
                let projected = match observed {
                    FirstSendWorkspace::View(_, changes) => {
                        self.install_edge_views(changes, false);
                        self.reconcile_shared_views()
                    }
                    FirstSendWorkspace::Snapshot(model) => self.apply_workspace_model_update(
                        super::workspace_model_sync::ModelUpdate::Read(*model),
                    ),
                };
                return Task::batch([projected, self.settle_first_send_rollback(target, retired)]);
            }
            Action::ReturnedLocally(target, result) => {
                let Some(Phase::Returning {
                    local:
                        Some(LocalReturn {
                            session,
                            launch,
                            resumes,
                        }),
                    close_requested: close,
                    ..
                }) = self.chat_ui.finish(target, |phase| {
                    matches!(phase, Phase::Returning { local: Some(_), .. })
                })
                else {
                    return Task::none();
                };
                let card = target.card;
                let Some(CardKind::Chat(saved)) = self
                    .card_state(card)
                    .filter(|state| state.existence.is_open())
                    .map(|state| &state.kind)
                else {
                    return Task::none();
                };
                if saved != &session && !background_close::only_confirms(saved, &session) {
                    if !session.is_unstarted() || !saved.is_unstarted() || saved.id != session.id {
                        return Task::none();
                    }
                    // Projection saved the peer's draft options while the
                    // return still owned the old launch. Its receipt releases
                    // that hold, so the composer can use the saved options.
                    let saved = saved.clone();
                    let adopted = self.adopt_shared_draft_session(card, &saved);
                    let settled = if close {
                        // The queued Close owns only the source the window had
                        // captured before the return. Do not capture it again.
                        if self.require_captured_shared_removal(card) {
                            self.reserve_chat_removal(card)
                                .and_then(|_| self.commit_card_removal(card, None))
                                .unwrap_or_else(Task::none)
                        } else {
                            Task::none()
                        }
                    } else {
                        self.report_return_failed(
                            card,
                            "The draft's settings changed. Try opening it in a terminal again."
                                .into(),
                        )
                    };
                    return Task::batch([adopted, settled]);
                }
                // The chat stays whenever its conversation is still running
                // somewhere a new terminal must not compete with: in the CLI
                // the daemon keeps, or, for a resume, in an actor that may
                // still be holding it. A new shell shares nothing with the
                // actor, so it goes ahead while the actor is given up again,
                // which reports if it still cannot be confirmed.
                let (kept, retry) = match result {
                    Ok(()) => (None, Task::none()),
                    Err(ReturnRefused::SourceLive) => (
                        Some(
                            "This conversation's CLI is still running. Reconnect the chat to return to it."
                                .to_owned(),
                        ),
                        Task::none(),
                    ),
                    Err(ReturnRefused::Unconfirmed(error)) if resumes => (Some(error), Task::none()),
                    Err(ReturnRefused::Unconfirmed(_)) => {
                        (None, self.retire_chat(card, None, Some(session)))
                    }
                };
                if let Some(error) = kept {
                    self.reread_chat_activity(target);
                    // A close asked for meanwhile goes ahead, so the pane the
                    // refusal would point back to is leaving anyway.
                    if close {
                        return self.begin_chat_close(card);
                    }
                    return self.report_return_failed(card, error);
                }
                if !self
                    .card_state(card)
                    .is_some_and(|state| state.existence.is_open())
                {
                    return retry;
                }
                // Closed while returning: no terminal is started only to be
                // stopped again.
                if close {
                    return Task::batch([
                        retry,
                        self.remove_chat_card(card, None).unwrap_or_else(Task::none),
                    ]);
                }
                // The terminal takes the chat's place in its strip, so it can
                // only be placed while that strip is the one on screen.
                if !self.workspace.order().any(|id| id == card) {
                    self.status = Some(TransientNotice::warning(
                        "The chat has stopped. Return to it and switch again to open its terminal.",
                    ));
                    return retry;
                }
                let removal = self
                    .remove_chat_card(card, Some(launch))
                    .unwrap_or_else(Task::none);
                return Task::batch([retry, removal]);
            }
            Action::UpdatesAcknowledged(target, result, report_error) => {
                if report_error
                    && let Some(runtime) = self.chat_runtime_mut(target)
                    && let Err(error) = result
                {
                    runtime.error = Some(error);
                }
            }
            Action::Wake(target, wake) => {
                let wake = match wake {
                    Wake::CompletedQueue {
                        source,
                        messages,
                        current,
                    } => {
                        let Some(receipt) = CompletedChatQueue::new(*source, messages, current)
                        else {
                            return Task::none();
                        };
                        if self.current_completed_queue_target(target, &receipt)
                            || self.reopening_completed_queue_target(target, &receipt)
                        {
                            return self.restore_completed_chat_queues(
                                target.card,
                                vec![receipt],
                                true,
                            );
                        }
                        if matches!(self.chat_ui.phases.get(&target.card),
                            Some(Phase::Starting(attempt)) if attempt.target == target
                                && attempt.reopening_admission.is_none())
                        {
                            self.chat_ui
                                .completed_queues
                                .entry(target.card)
                                .or_insert_with(|| PendingCompletedChatQueues {
                                    target,
                                    receipts: Vec::new(),
                                })
                                .push(receipt);
                        }
                        return Task::none();
                    }
                    Wake::SideAnswer(answer) => {
                        self.side_answered(target, answer);
                        return Task::none();
                    }
                    wake => wake,
                };
                if let Some(started) = self.chat_ui.peer_started.get(&target.card)
                    && self.chat_ui.draft_models.contains_key(&target.card)
                    && self.chat_runtime(target).is_some_and(|runtime| {
                        runtime.session.id == *started
                            && runtime
                                .handle()
                                .is_some_and(|handle| handle.has_accepted_user_input())
                    })
                {
                    self.chat_ui.draft_models.remove(&target.card);
                }
                // Ready refreshes the new handle. An early disconnect
                // carries a reason the handle's liveness cannot recover.
                if self.chat_start_pending(target.card) {
                    if let Wake::Disconnected(error) = wake {
                        if let Some(Phase::Starting(attempt)) =
                            self.chat_ui.phases.get_mut(&target.card)
                            && attempt.target == target
                        {
                            attempt.disconnect.get_or_insert(error);
                        }
                        return Task::none();
                    }
                    // The account reports go unread, as the recipe may already
                    // name the account the conversation is moving to, but
                    // not left queued: the queue wakes the surface only when
                    // it fills from empty, so reports left behind would keep
                    // every later one on this connection from waking it.
                    if matches!(wake, Wake::AccountUsage)
                        && let Some(handle) = self
                            .chat_runtime_mut(target)
                            .and_then(|runtime| runtime.handle())
                    {
                        handle.take_account_usage();
                    }
                    return Task::none();
                }
                // Before the runtime is borrowed, as the account it reports
                // on belongs to the whole window.
                if matches!(wake, Wake::AccountUsage) {
                    return self.take_chat_account_usage(target);
                }
                let needs_name = self.channel_needs_name(target.card);
                if let Some(runtime) = self.chat_ui.parked.get_mut(&target.card)
                    && runtime.target == target
                {
                    let current = match runtime.handle() {
                        Some(handle) if matches!(wake, Wake::Changed) => Some(handle.snapshot()),
                        _ => None,
                    };
                    // A queue that changes off screen is saved as it changes.
                    let mut queue_changed = false;
                    if let Some(snapshot) = &current {
                        let ids = snapshot.queued_messages.iter().map(|message| &message.id);
                        if !ids.clone().eq(runtime.parked_queue.iter()) {
                            runtime.parked_queue = ids.cloned().collect();
                            queue_changed = true;
                        }
                    }
                    if let Wake::Disconnected(error) = wake {
                        runtime
                            .idle_resume
                            .take_if(|(attempt_target, _)| *attempt_target == target);
                        runtime.set_disconnected(true);
                        runtime.error = Some(error);
                        runtime.side_question_lost();
                    }
                    if let Some((name, source)) = current
                        .filter(|_| needs_name)
                        .and_then(|snapshot| self.observe_channel_name(target, &snapshot))
                    {
                        self.publish_observed_channel_name(target, name, source);
                    }
                    if queue_changed {
                        if let Some(CardKind::Terminal(terminal)) =
                            self.card_state(target.card).map(|state| &state.kind)
                        {
                            self.keep_chat_on_terminal_return(target.card, terminal.id, None);
                        }
                        self.persist();
                    }
                    return self.observe_update_resume_advance(target.card);
                }
                let Some(runtime) = self.chat_runtime_mut(target) else {
                    return Task::none();
                };
                // Wakes come only from a live connection.
                let Some(handle) = runtime.handle().cloned() else {
                    return Task::none();
                };
                if runtime.reopening.is_some()
                    && (matches!(wake, Wake::Disconnected(_))
                        || handle.session() != runtime.session)
                {
                    // Losing an attach-only reader cannot authorize a new actor.
                    return self.reopening_chat_disconnected(target.card);
                }
                runtime.refresh_session();
                let lost = matches!(wake, Wake::Disconnected(_));
                match wake {
                    Wake::ExitedQueue(..) | Wake::CompletedQueue { .. } => return Task::none(),
                    Wake::Changed => {
                        let before = Arc::clone(&runtime.snapshot);
                        let previous_limit = runtime.failure_ui.limit_occurrence;
                        let rehydrating = runtime.presentation_evicted;
                        let refresh_part =
                            crate::ui_trace::part(crate::ui_trace::Phase::Update, "wake refresh");
                        runtime.refresh();
                        let draft_echo_settled = std::mem::take(&mut runtime.draft_echo_settled);
                        drop(refresh_part);
                        let rest_part =
                            crate::ui_trace::part(crate::ui_trace::Phase::Update, "wake rest");
                        // An exit can be reported after what answered the
                        // last send, as the daemon reports one that happened
                        // while it was busy only once it is free. Sending
                        // again no longer applies: the provider's own report
                        // and the way back to it stand instead.
                        if runtime.snapshot.exited
                            && runtime
                                .error
                                .as_deref()
                                .is_some_and(chat::failure::answers_one_send)
                        {
                            runtime.error = None;
                        }
                        if runtime.snapshot.exited {
                            runtime.side_question_stopped();
                        }
                        let settle_part =
                            crate::ui_trace::part(crate::ui_trace::Phase::Update, "wake settle");
                        let settled = runtime.settle_streaming_answer();
                        drop(settle_part);
                        // First hydration can load historical provider errors
                        // never classified in this window. Current Snapshot/
                        // Local rejection handoff is recorded by refresh itself.
                        let new_limit =
                            !rehydrating && runtime.failure_ui.limit_occurrence != previous_limit;
                        runtime.limit_refresh_pending |= new_limit
                            && runtime.visible.load(Ordering::Relaxed)
                            && matches!(
                                runtime.session.launch.provider,
                                Provider::Claude | Provider::Codex
                            );
                        // What the provider holds is saved as it changes, so a
                        // queue outlives a provider that goes with the computer.
                        let restored_waiting = runtime.restore_exited_queue();
                        let queue_changed =
                            before.queued_messages != runtime.snapshot.queued_messages;
                        let deferred_idle_resume =
                            if runtime.snapshot.exited || runtime.disconnected {
                                runtime
                                    .idle_resume
                                    .take_if(|(attempt_target, _)| *attempt_target == target);
                                None
                            } else if runtime.snapshot.ready {
                                runtime
                                    .idle_resume
                                    .take_if(|(attempt_target, _)| *attempt_target == target)
                                    .map(|(_, pending)| pending)
                            } else {
                                None
                            };
                        let fork = if runtime.fork_requested
                            && runtime.snapshot.forked != runtime.fork_seen
                        {
                            runtime.fork_requested = false;
                            runtime.fork_seen = runtime.snapshot.forked.clone();
                            runtime.snapshot.forked.as_ref().and_then(|id| {
                                let mut fork = runtime.session.clone();
                                fork.reset_owned_codex_listener();
                                fork.id = TerminalId::new();
                                fork.proof = None;
                                fork.terminal = None;
                                fork.launch.session_id = Some(id.clone());
                                fork.launch.recipe = fork.launch.terminal_recipe()?;
                                Some(fork)
                            })
                        } else {
                            None
                        };
                        let activity = runtime.observed_activity(handle.take_activity());
                        let previous = std::mem::replace(&mut runtime.usage_limit, handle.limit());
                        let reported_limit =
                            previous != runtime.usage_limit && runtime.usage_limit.is_some();
                        runtime.set_agent_addresses(handle.agent_addresses());
                        let limited = runtime.usage_limit.is_some();
                        let session = runtime.session.clone();
                        let snapshot = handle.snapshot();
                        // Pane names use the same bounded observation cache as
                        // channel names, including secondary conversations. Only
                        // the current primary may publish a channel suggestion.
                        let observed_name = self.observe_channel_name(target, &snapshot);
                        let title = observed_name.as_ref().map(|(title, _)| title.clone());
                        if needs_name && let Some((name, source)) = observed_name {
                            self.publish_observed_channel_name(target, name, source);
                        }
                        self.observe_agent_activity_for_card(target.card, Some(activity));
                        self.sidebar_state.set_card_limited(target.card, limited);
                        self.sidebar_state
                            .set_card_schedule(target.card, handle.schedule());
                        self.commit_chat_session(target.card, session);
                        self.trim_warm_chats();
                        if title.is_some_and(|title| self.apply_reported_title(target.card, title))
                            || queue_changed
                            || restored_waiting
                            || draft_echo_settled
                        {
                            self.persist();
                        }
                        let refresh_limits = self.refresh_chat_limit_accounts();
                        drop(rest_part);
                        let _tasks_part =
                            crate::ui_trace::part(crate::ui_trace::Phase::Update, "wake tasks");
                        return Task::batch([
                            self.observe_update_resume_advance(target.card),
                            settled,
                            refresh_limits,
                            if reported_limit {
                                self.refresh_alternates_for_limit(target)
                            } else {
                                Task::none()
                            },
                            self.list_chat_models(target.card),
                            self.resume_current_find(target, true),
                            // A command waiting for the turn a message
                            // starts goes once the conversation shows it.
                            self.next_chat_command(target),
                            self.dispatch_queued(target),
                            self.resume_history_navigation(target),
                            // An open Files changed panel follows the edits.
                            self.follow_chat_changes(target, FollowChanges::Changed),
                            deferred_idle_resume.map_or_else(Task::none, |pending| {
                                self.dispatch_idle_resume(target, pending)
                            }),
                            fork.map_or_else(Task::none, |session| {
                                self.place_chat_fork(target, session)
                            }),
                        ]);
                    }
                    Wake::Observed => {
                        handle.take_observed();
                        let session = runtime.session.clone();
                        self.commit_chat_session(target.card, session);
                        return Task::none();
                    }
                    // A hidden conversation learns of its limit this way too,
                    // without reading its transcript.
                    Wake::Limit => {
                        let previous = std::mem::replace(&mut runtime.usage_limit, handle.limit());
                        let limited = runtime.usage_limit.is_some();
                        let reported_limit = limited && previous != runtime.usage_limit;
                        self.sidebar_state.set_card_limited(target.card, limited);
                        return if reported_limit {
                            self.refresh_alternates_for_limit(target)
                        } else {
                            Task::none()
                        };
                    }
                    // A hidden conversation's row learns this way that it
                    // will run again by itself, without its transcript.
                    Wake::Schedule => {
                        self.sidebar_state
                            .set_card_schedule(target.card, handle.schedule());
                        return Task::none();
                    }
                    // A card's turn is drawn again only for what its
                    // fingerprint holds, which counts the addresses.
                    Wake::AgentAddresses => {
                        runtime.set_agent_addresses(handle.agent_addresses());
                        return Task::none();
                    }
                    Wake::Activity => {
                        let activity = runtime.observed_activity(handle.take_activity());
                        let session = runtime.session.clone();
                        self.commit_chat_session(target.card, session);
                        self.observe_agent_activity_for_card(target.card, Some(activity));
                        return Task::none();
                    }
                    // Taken above, for a parked conversation too.
                    Wake::AccountUsage => return Task::none(),
                    Wake::Disconnected(error) => {
                        // The reader can accept the first message before its
                        // command callback reaches the UI. Preserve that
                        // execution across EOF, as the command-error path does.
                        let awaiting_first_receipt = runtime.session.launch.provider
                            == Provider::Omp
                            && runtime.commands.first_prompt_awaits_receipt();
                        if runtime.queued.is_some()
                            && !handle.has_accepted_user_input()
                            && !awaiting_first_receipt
                        {
                            return self.revert_chat_draft(target, Some(error));
                        }
                        runtime
                            .idle_resume
                            .take_if(|(attempt_target, _)| *attempt_target == target);
                        runtime.set_disconnected(true);
                        runtime.error = Some(error);
                        runtime.side_question_lost();
                    }
                    Wake::SideAnswer(_) => return Task::none(),
                }
                let session = runtime.session.clone();
                self.commit_chat_session(target.card, session);
                self.observe_agent_activity_for_card(target.card, None);
                if lost {
                    // Nobody has to find this pane's Reconnect: the window
                    // tries the connection again by itself.
                    return self.chat_connection_lost(target.card, Instant::now());
                }
            }
            Action::SignIn(target, account) => return self.sign_in_chat(target, account),
            Action::ResumeAfterSignIn(target) => {
                return self.resume_after_sign_in(target);
            }
            Action::Reconnect(target) => {
                if self.chat_start_pending(target.card)
                    || self.chat_retry_blocked(target.card)
                    || self.antigravity_account_recovery_required(target.card)
                {
                    return Task::none();
                }
                let Some(runtime) = self.chat_runtime_mut(target) else {
                    return Task::none();
                };
                if let Some(refusal) = runtime.reconnect_attachment_refusal() {
                    runtime.note_attempt(refusal);
                    return Task::none();
                }
                let session = runtime.session.clone();
                let resumes = runtime.resumes_in_place();
                // The window is already reconnecting this agent's pane. The
                // press makes that attempt now, and starts nothing it would
                // not (see `reattach`).
                if !resumes
                    && self.chat_ui.reattach.waits(target.card)
                    && self.chat_runs_as_open_agent(target.card, &session)
                {
                    return self.reattach_now(target.card, Instant::now());
                }
                // Attaching again to an actor whose provider exited would only
                // bring back the same stopped snapshot. Its conversation is
                // resumed instead; the card keeps its transcript and draft
                // while the daemon proves the old actor gone.
                let intent = if resumes {
                    chat::Intent::Resume
                } else {
                    self.chat_retry_intent(target.card, &session)
                };
                return self.start_chat(target.card, session, intent, None, false);
            }
            Action::ResumeSaved(target) => {
                if self.chat_start_pending(target.card)
                    || self.chat_retry_blocked(target.card)
                    || self.antigravity_account_recovery_required(target.card)
                {
                    return Task::none();
                }
                let Some(runtime) = self.chat_runtime_mut(target) else {
                    return Task::none();
                };
                let session = runtime.session.clone();
                if !runtime.commands.is_idle()
                    || runtime.choosing_attachments()
                    || runtime.attachment_inserts.count() > 0
                {
                    return Task::none();
                }
                let saved_reader = self.is_saved_history_reader(target.card, &session);
                let retry = self.chat_retry_intent(target.card, &session);
                if !saved_reader
                    && matches!(retry, chat::Intent::RetryStart | chat::Intent::OpenHistory)
                {
                    return self.start_chat(target.card, session, retry, None, false);
                }
                let Some(runtime) = self.chat_runtime_mut(target) else {
                    return Task::none();
                };
                let Some(handle) = runtime.handle() else {
                    return Task::none();
                };
                let snapshot = handle.snapshot();
                if runtime.disconnected || !handle.is_connected() {
                    // The reader can disconnect after its button was drawn.
                    // Recover its normal read-only attachment first; a stale
                    // Resume click must neither become a launch nor do nothing.
                    let intent = if saved_reader {
                        chat::Intent::OpenHistory
                    } else {
                        chat::Intent::Restore
                    };
                    return self.start_chat(target.card, session, intent, None, false);
                }
                if !runtime.is_saved_history_snapshot(&snapshot)
                    || snapshot.history_loading
                    || !runtime.commands.is_idle()
                    || runtime.choosing_attachments()
                {
                    return Task::none();
                }
                // Normal authenticated Start already supports replacing this
                // exact closed reader. Its account, owner, conversation and
                // admission fences run before any provider starts. Keep the
                // issued allocation/proof and the Runtime's unsent content;
                // this action neither sends the draft nor creates a new chat.
                if saved_reader {
                    // This local pane can leave history only through an
                    // explicit Resume on its connected, settled reader.
                    if self.chat_awaiting_admission(target.card) || self.holds_reopen(target.card) {
                        return Task::none();
                    }
                    return self.checkpoint_history_resume(target, session);
                }
                return self.start_chat(target.card, session, chat::Intent::Start, None, false);
            }
            Action::StartFresh(card) => return self.begin_fresh_conversation(card),
            Action::FreshCloseFinished(target, source, requested, result) => {
                return self.finish_fresh_conversation(target, *source, *requested, result);
            }
            Action::LocalFreshRecorded(target, source, requested, result) => {
                return self.install_local_fresh_draft(target, *source, *requested, result);
            }
            Action::ToggleBlockedDetails(card, source) => {
                let source = *source;
                if self.blocked_details_source(card) == Some(&source) {
                    if self.chat_ui.blocked_details.get(&card) == Some(&source) {
                        self.chat_ui.blocked_details.remove(&card);
                    } else {
                        self.chat_ui.blocked_details.insert(card, source);
                    }
                }
            }
            Action::CopyBlockedDetails(card, source) => {
                let source = *source;
                if self.blocked_details_source(card) == Some(&source)
                    && let Some(text) = self.blocked_details_text(card)
                {
                    text_copy::invalidate();
                    return iced::clipboard::write(text.to_owned()).map(cosmic::Action::App);
                }
            }
            Action::UnnamedAgentRunning(card, source, running) => {
                let source = *source;
                self.record_unnamed_agent_running(card, &source, running);
            }
            Action::UnnamedAgentEnded(card, source, result) => {
                let source = *source;
                return self.unnamed_agent_ended(card, &source, result);
            }
            Action::CopyBlockedDraft(card, source) => {
                let source = *source;
                if self
                    .unnamed_agent(card)
                    .is_some_and(|blocked| blocked.source == source)
                    && let Some(CardRuntime::Chat(runtime)) = self.cards.get(&card)
                {
                    let text = runtime.unsent_text();
                    if !text.trim().is_empty() {
                        text_copy::invalidate();
                        self.status = Some(TransientNotice::success("Copied message"));
                        return iced::clipboard::write(text).map(cosmic::Action::App);
                    }
                }
            }
            Action::ComposerCursor(target, cursor) => {
                if let Some(runtime) = self.chat_runtime_mut(target) {
                    // The cursor replaces any selection, as the one it names.
                    attachment_draft::move_to(&mut runtime.composer, cursor);
                    runtime.keep_references_whole(draft_images::Toward::Outward);
                    runtime.composer_undo.seal();
                    runtime.follow_caret_reference();
                    if runtime.completion.restart(false) {
                        return view::completion_scroll(target, 0.0);
                    }
                }
            }
            Action::ComposerUp(target) => {
                let Some(runtime) = self.chat_runtime_mut(target) else {
                    return Task::none();
                };
                if runtime.history.is_browsing() {
                    runtime.recall(true);
                    return Task::none();
                }
                let before = runtime.composer.cursor();
                // Movement belongs to the native editor, including wrapping,
                // preferred column, scrolling and selection collapse. Only a
                // press that cannot move beyond its first rendered row starts
                // history; reaching that row still takes a normal caret step.
                let task = self.handle_chat_ui(Action::Composer(
                    target,
                    text_editor::Action::Move(text_editor::Motion::Up),
                ));
                if let Some(runtime) = self.chat_runtime_mut(target)
                    && before.selection.is_none()
                    && before.position.line == 0
                    && runtime.composer.cursor() == before
                {
                    runtime.recall(true);
                }
                return task;
            }
            Action::ReadComposer(target, action) => {
                if !action.is_edit()
                    && let Some(runtime) = self.chat_runtime_mut(target)
                {
                    runtime.composer.perform(action);
                }
            }
            Action::Composer(target, action) => {
                // Typing takes over from dictation: it stops listening, and
                // the last words still land before what was typed.
                let stop = if action.is_edit()
                    && let Some(id) = self.dictation_listening(target)
                {
                    self.dictation_stop(target, id, None)
                } else {
                    Task::none()
                };
                // The editor's own menu pastes here rather than through
                // `Action::Paste`.
                if let (text_editor::Action::Edit(text_editor::Edit::Paste(text)), Some(copied)) =
                    (&action, &self.chat_ui.copied_images)
                {
                    let carried = copied.carried(text);
                    let elsewhere = self.card_elsewhere_device(target.card);
                    if !carried.is_empty()
                        && let Some(device) = elsewhere
                    {
                        // The text pastes below; its images would be staged
                        // on the primary.
                        if let Some(runtime) = self.chat_runtime_mut(target) {
                            runtime.note_attempt(
                                attachment_inserts::LeftOut::elsewhere("its images", device).notice,
                            );
                        }
                    } else if !carried.is_empty() {
                        let carried = carried.to_vec();
                        return Task::batch([
                            stop,
                            self.paste_editor_images(target, text.clone(), carried),
                        ]);
                    }
                }
                if let Some(runtime) = self.chat_runtime_mut(target) {
                    if action.is_edit() {
                        runtime.dismiss_suggestion();
                    }
                    // The completion rows follow the word at the caret, so
                    // anything that can change that word starts them afresh.
                    let rescroll = !matches!(action, text_editor::Action::Scroll { .. })
                        && runtime.completion.restart(action.is_edit());
                    runtime.composer_action(action);
                    if rescroll {
                        return Task::batch([stop, view::completion_scroll(target, 0.0)]);
                    }
                }
                return stop;
            }
            action @ (Action::Paste(..)
            | Action::PastedImage(..)
            | Action::PastedText(..)
            | Action::PastedPlainText(..)
            | Action::PasteRefused(..)
            | Action::ImageSaved(..)
            | Action::AttachmentProgress(..)
            | Action::AttachmentsPrepared(..)
            | Action::DropPrepared(..)) => return self.handle_attachment_action(action),
            Action::AppendProviderDraft(target) => {
                if let Some(runtime) = self.chat_runtime_mut(target)
                    && let Some(provided) = &runtime.snapshot.composer
                {
                    let mut text = runtime.composer.text();
                    if !text.trim().is_empty() {
                        text.push('\n');
                    }
                    text.push_str(provided);
                    runtime.replace_edited_draft(text_editor::Content::with_text(&text));
                }
            }
            Action::SubmitControl(target, mode) => {
                let was_current = self.chat_card_runtime_mut(target).is_some();
                let submitted = self.handle_chat_ui(Action::Submit(target, mode));
                // A picker the draft named, `/permissions` or `/resume`, takes
                // the keyboard itself.
                // Starting a draft can replace its runtime, so the card, not
                // the generation, names the composer that keeps the keyboard.
                // An open image takes the keyboard back, as sending with the
                // keyboard does, so the next Escape closes it rather than
                // interrupt the reply.
                let (composer, viewing) = match self.cards.get(&target.card) {
                    Some(CardRuntime::Chat(runtime)) => {
                        (!runtime.permission_picker, runtime.image_viewer.is_some())
                    }
                    _ => (false, false),
                };
                // Pressing Send took the keyboard from a rename it went past.
                if let Some(focus) = self.focus_open_rename() {
                    return Task::batch([submitted, focus]);
                }
                if !was_current || self.resume_ui.open || !composer || self.chrome_ui.is_open() {
                    return submitted;
                }
                let focus = if viewing {
                    self.focus_image_viewer(target)
                } else {
                    iced::widget::operation::focus(card_control_id(target.card, "chat-composer"))
                        .map(cosmic::Action::App)
                };
                return Task::batch([submitted, focus]);
            }
            Action::SubmitDraftWithPermission(target, mode, shown, button) => {
                if !self.chat_runtime_mut(target).is_some_and(|runtime| {
                    (runtime.is_draft()
                        && runtime.session.launch.provider == Provider::Antigravity
                        && runtime.chosen_permission_mode().unwrap_or(ANTIGRAVITY_ASK) == shown)
                        || (runtime.inherits_remembered_draft_permission()
                            && runtime.chosen_permission_mode().unwrap_or_default() == shown)
                }) {
                    return self.decline_send(
                        target,
                        SendRefusal::PermissionModeChanged,
                        "The permission mode changed. Review it and send again.",
                    );
                }
                return self.handle_chat_ui(if button {
                    Action::SubmitControl(target, mode)
                } else {
                    Action::Submit(target, mode)
                });
            }
            Action::RoutingUsageReady(target, receipt) => {
                return self.finish_routing_usage(target, receipt, false);
            }
            Action::RoutingUsageTimedOut(target, receipt) => {
                return self.finish_routing_usage(target, receipt, true);
            }
            Action::Submit(target, mode) => {
                // Sending while dictating waits for the last words.
                if let Some(task) = self.dictation_send(target, mode) {
                    return task;
                }
                let Some(runtime) = self.chat_runtime_mut(target) else {
                    return Task::none();
                };
                if runtime.session.launch.provider == Provider::Omp {
                    let recovering = runtime.history.recalling_recoverable();
                    runtime.refresh_session();
                    if recovering && !runtime.history.recalling_recoverable() {
                        return self.decline_send(
                            target,
                            SendRefusal::ProviderConversationChanged,
                            "The provider switched conversations. Review the draft and send again.",
                        );
                    }
                }
                if runtime.choosing_attachments() {
                    return self.decline_send(
                        target,
                        SendRefusal::FileChooserOpen,
                        CHOOSING_REFUSAL,
                    );
                }
                // A side question goes beside whatever the conversation is
                // doing: no account routing, queue or wait for the turn. It
                // says itself why it can't be asked.
                if side_question::invocation(&runtime.composer.text()).is_some() {
                    return self.ask_side_question(target);
                }
                let draft = runtime.is_draft();
                // Refuse before account routing, paste deferral or queue
                // mutation can consume the draft. Nothing goes past a first
                // message still on its way; the draft stays as written.
                if self.refuse_send(target) {
                    return Task::none();
                }
                // Say why the message can't go before an attachment can
                // defer it to a pane that is already on its way elsewhere.
                if draft && self.pane_transfer_pending(target.card) {
                    return self.decline_send(target, SendRefusal::PaneMoving, PANE_MOVING);
                }
                let Some(runtime) = self.chat_runtime_mut(target) else {
                    return Task::none();
                };
                // A first message the update restore refused may go again
                // once the restore isn't waited on, as the pane's Send again
                // sends it. An empty composer has nothing to send again.
                if runtime.update_restore_released() && runtime.composer_has_draft() {
                    runtime.release_start_block();
                }
                if runtime.attachment_inserts.count() != 0 {
                    match slash_invocation(&runtime.composer.text(), &runtime.snapshot) {
                        Some(SlashInvocation::PermissionsArguments) => {
                            runtime.note_attempt(
                                "Use /permissions without arguments to open the permissions panel.",
                            );
                        }
                        Some(SlashInvocation::Permissions) => {
                            runtime.note_attempt(
                                "Wait for the paste to finish, or use the permissions button.",
                            );
                        }
                        _ => {
                            let deferred = runtime
                                .attachment_inserts
                                .admission
                                .defer_send(mode, runtime.snapshot.turn_generation);
                            // Sent again, so it waits once more.
                            if deferred {
                                runtime.end_standing(&composer_note::Standing::SendAgain);
                            }
                        }
                    }
                    return Task::none();
                }
                // Routing an account writes the composer's conversation over
                // the card's, so catch up if the card has moved on first.
                let workspace_admitted = self.shared_views.reopening.is_none()
                    && !self.chat_has_reopening_attachment(target.card);
                if workspace_admitted && let Some(stored) = self.replaced_draft(target) {
                    return self.resume_replaced_draft(target, stored);
                }
                if workspace_admitted
                    && let Some(refresh) = self.wait_for_routing_usage(target, mode)
                {
                    return refresh;
                }
                if workspace_admitted
                    && let Some((account, generation, revision)) =
                        self.automatic_chat_account(target, mode)
                {
                    return self
                        .send_on_automatic_account(target, account, generation, revision, mode);
                }
                if workspace_admitted && self.automatic_chat_source(target, mode).is_some() {
                    return self.decline_send(
                        target,
                        SendRefusal::AccountUnavailable,
                        "No other account has confirmed usage available. Your message is kept.",
                    );
                }
                let held_for_update = self.chat_held_for_update(target);
                let Some(runtime) = self.chat_runtime_mut(target) else {
                    return Task::none();
                };
                runtime.update_holds = held_for_update;
                if matches!(
                    slash_invocation(&runtime.composer.text(), &runtime.snapshot),
                    Some(SlashInvocation::PermissionsArguments)
                ) {
                    runtime.note_attempt(
                        "Use /permissions without arguments to open the permissions panel.",
                    );
                    return Task::none();
                }
                if matches!(
                    slash_invocation(&runtime.composer.text(), &runtime.snapshot),
                    Some(SlashInvocation::Permissions)
                ) {
                    runtime.replace_draft(text_editor::Content::new());
                    runtime.error = None;
                    let task = self.handle_chat_ui(Action::PermissionPicker(target, true));
                    // Typed in the composer, so Escape returns there.
                    if let Some(runtime) = self.chat_runtime_mut(target) {
                        runtime.picker_opener = Some(card_control_id(target.card, "chat-composer"));
                    }
                    return task;
                }
                if runtime.composer.text().trim().is_empty() && runtime.attachments.is_empty() {
                    return Task::none();
                }
                // Resuming is the composer's own command, answered here in
                // every state the conversation can be in.
                if let Some(query) = resume_invocation(&runtime.composer.text()) {
                    let Some(task) = self.open_resume_from(target.card, query) else {
                        return Task::none();
                    };
                    // The command is spent once the picker answers it; a draft
                    // it leaves untouched gives its place to what is resumed.
                    if let Some(runtime) = self.chat_runtime_mut(target) {
                        runtime.replace_draft(text_editor::Content::new());
                        runtime.error = None;
                    }
                    self.resume_ui.replace =
                        self.chat_draft_is_empty(target.card).then_some(target.card);
                    return task;
                }
                if runtime.is_draft() {
                    return self.start_chat_draft(target);
                }
                if runtime.can_send_after_idle_resume() {
                    let revision = runtime.revision;
                    return self
                        .wake_parked_chat(target, IdleResumeAction::Submit { revision, mode });
                }
                // A confirmed update holds new turns: the prompt waits in
                // the queue like any other until the update is installed.
                if runtime.holds_composer_prompt(mode, held_for_update) {
                    let id = runtime.next_written;
                    runtime.next_written += 1;
                    let text = runtime.composer.text().trim_end().to_owned();
                    let attachments = runtime.take_attachments();
                    runtime.finish_history_walk_after_send(&attachments);
                    let anchor = runtime.held_prompt_anchor();
                    runtime
                        .followups
                        .push(Followup::new(id, text, attachments, anchor));
                    runtime.error = None;
                    let _ = runtime.present();
                    let busy = runtime.turn_under_way();
                    let continued = self.update_resume_continued(target.card);
                    return Task::batch([
                        continued,
                        if busy {
                            Task::none()
                        } else {
                            self.dispatch_queued(target)
                        },
                    ]);
                }
                let unavailable = match mode {
                    PromptMode::Steer if !runtime.snapshot.capabilities.steer => {
                        Some("This conversation can't accept a message in the current turn.")
                    }
                    PromptMode::Queue if !runtime.snapshot.capabilities.queue => {
                        Some("This conversation can't queue a message right now.")
                    }
                    PromptMode::Send if runtime.turn_under_way() => {
                        // Providers without their own queue can still hold
                        // a follow-up in this window until the turn ends.
                        Some(if runtime.submit_modes().contains(&PromptMode::Steer) {
                            "A turn is under way. Steer your message into it or queue it for the next turn."
                        } else {
                            "A turn is under way. Queue your message for the next turn or send it when this one finishes."
                        })
                    }
                    _ => None,
                };
                if let Some(note) = unavailable {
                    return self.decline_send(target, SendRefusal::ModeUnavailable, note);
                }
                let text = runtime.composer.text();
                let command = match submission(&text, &runtime.snapshot, &runtime.attachments, mode)
                {
                    Ok(command) => command,
                    Err(refusal) => {
                        return self.decline_send(target, SendRefusal::SubmissionRejected, refusal);
                    }
                };
                let continued = self.update_resume_continued(target.card);
                let sent = self
                    .enqueue_chat_command(
                        target,
                        command,
                        Carrying::Draft,
                        None,
                        LatestReader::Follow,
                    )
                    .unwrap_or_else(|| {
                        self.decline_send(
                            target,
                            SendRefusal::CommandNotAdmitted,
                            "The conversation could not take this message. Send the draft again.",
                        )
                    });
                return Task::batch([continued, sent]);
            }
            Action::TakeBackQueued(target, entry) => {
                let Some(runtime) = self.chat_runtime_mut(target) else {
                    return Task::none();
                };
                let Some(entry) = entry.or_else(|| runtime.newest_take_back()) else {
                    // Up while the latest is already coming back: its row
                    // says it is leaving, and it lands in the composer.
                    if runtime.recalling.iter().any(|recall| recall.returns) {
                        runtime.note_attempt(
                            "That message is already on its way back to the composer.",
                        );
                    } else if !runtime.recalling.is_empty() {
                        runtime.note_attempt(
                            "That message is being removed from the queue, so it can't be taken back.",
                        );
                    }
                    return Task::none();
                };
                let focus =
                    iced::widget::operation::focus(card_control_id(target.card, "chat-composer"))
                        .map(cosmic::Action::App);
                match entry {
                    QueueEntry::Local(id) => {
                        if runtime.followup_sending(id) {
                            runtime.note_attempt(
                                "That message is already being sent, so it can't be taken back.",
                            );
                            return Task::none();
                        }
                        let Some(index) = runtime
                            .followups
                            .iter()
                            .position(|followup| followup.id == id)
                        else {
                            runtime.note_attempt(
                                "That message has already been sent, so it can't be taken back.",
                            );
                            return Task::none();
                        };
                        let followup = runtime.followups.remove(index);
                        runtime.take_back(&followup.text, followup.attachments, PromptMode::Queue);
                        let _ = runtime.present();
                        return focus;
                    }
                    QueueEntry::Provider(id) => {
                        let label = runtime.session.launch.provider.label();
                        if runtime.provider_stopped() {
                            runtime.note_attempt(format!(
                                "{label} isn't running, so that message can't be taken back now."
                            ));
                            return Task::none();
                        }
                        let Some(message) = runtime
                            .snapshot
                            .queued_messages
                            .iter()
                            .find(|message| message.id == id)
                            .cloned()
                        else {
                            // Started on, or taken back elsewhere, since the
                            // press was offered.
                            runtime.note_attempt(
                                "That message has left the queue, so it can't be taken back.",
                            );
                            return Task::none();
                        };
                        // One already on its way back, or that can't come
                        // back whole, says so on its own row.
                        if !runtime.provider_take_back(&message) {
                            return Task::none();
                        }
                        // The message returns to the composer only once the
                        // provider has let go of it: one it has already begun
                        // on stays the turn it became.
                        let answered = runtime
                            .snapshot
                            .queue_removals
                            .iter()
                            .filter(|removal| removal.id == id)
                            .count();
                        let sent = runtime.next_command;
                        let task =
                            self.chat_send(target, Command::RemoveQueued { id: id.clone() }, false);
                        if let Some(runtime) = self.chat_runtime_mut(target)
                            && runtime.next_command != sent
                            && let Some(pending) = runtime.commands.newest_mut()
                        {
                            pending.recall = Some(id);
                            runtime.recalling.push(Recall {
                                message,
                                answered,
                                returns: true,
                                batch: None,
                            });
                        }
                        return Task::batch([task, focus]);
                    }
                }
            }
            Action::TakeBackAllQueued(target) => {
                let Some(runtime) = self.chat_runtime_mut(target) else {
                    return Task::none();
                };
                let held = runtime.followups.len();
                let Some((batch, provider)) = runtime.begin_take_back_all() else {
                    // Nothing new can come back; a take-back of them all
                    // still coming back goes on as it was.
                    let refusal = runtime.take_back_all_refusal();
                    runtime.note_attempt(refusal);
                    return Task::none();
                };
                if held != runtime.followups.len() {
                    let _ = runtime.present();
                }
                let mut tasks = vec![
                    iced::widget::operation::focus(card_control_id(target.card, "chat-composer"))
                        .map(cosmic::Action::App),
                ];
                // Each of the provider's goes the way a single take-back
                // does: it returns only once the provider has let go of it,
                // and one it has begun on stays the turn it became.
                for (place, message) in provider {
                    let Some(runtime) = self.chat_runtime_mut(target) else {
                        break;
                    };
                    let id = message.id.clone();
                    let answered = runtime
                        .snapshot
                        .queue_removals
                        .iter()
                        .filter(|removal| removal.id == id)
                        .count();
                    let sent = runtime.next_command;
                    tasks.push(self.chat_send(
                        target,
                        Command::RemoveQueued { id: id.clone() },
                        false,
                    ));
                    if let Some(runtime) = self.chat_runtime_mut(target)
                        && runtime.next_command != sent
                        && let Some(pending) = runtime.commands.newest_mut()
                    {
                        pending.recall = Some(id);
                        runtime.recalling.push(Recall {
                            message,
                            answered,
                            returns: true,
                            batch: Some(BatchMember { batch, place }),
                        });
                    }
                }
                return Task::batch(tasks);
            }
            Action::ToggleQueue(target) => {
                if let Some(runtime) = self.chat_runtime_mut(target) {
                    runtime.queue_collapsed = !runtime.queue_collapsed;
                    if runtime.queue_collapsed {
                        self.chat_ui.folded_queues.insert(target);
                    } else {
                        self.chat_ui.folded_queues.remove(&target);
                    }
                }
                return Task::none();
            }
            Action::RemoveQueued(target, entry) => match entry {
                QueueEntry::Local(id) => {
                    let Some(runtime) = self.chat_runtime_mut(target) else {
                        return Task::none();
                    };
                    if runtime.followup_sending(id) {
                        runtime.note_attempt(
                            "That message is already being sent, so it can't be removed.",
                        );
                    } else if runtime.followups.iter().any(|followup| followup.id == id) {
                        runtime.followups.retain(|followup| followup.id != id);
                        let _ = runtime.present();
                    } else {
                        runtime.note_attempt(
                            "That message has already been sent, so it can't be removed.",
                        );
                    }
                }
                QueueEntry::Provider(id) => {
                    let Some(runtime) = self.chat_runtime_mut(target) else {
                        return Task::none();
                    };
                    // One already leaving says so on its own row.
                    if runtime.is_recalling(&id) {
                        return Task::none();
                    }
                    let Some(message) = runtime
                        .snapshot
                        .queued_messages
                        .iter()
                        .find(|message| message.id == id)
                        .cloned()
                    else {
                        // Started on, or taken back elsewhere, since the
                        // press was offered.
                        runtime.note_attempt(
                            "That message has left the queue, so it can't be removed.",
                        );
                        return Task::none();
                    };
                    // Removing races the agent starting on the message as
                    // taking it back does, and is answered the same way.
                    let answered = runtime
                        .snapshot
                        .queue_removals
                        .iter()
                        .filter(|removal| removal.id == id)
                        .count();
                    let sent = runtime.next_command;
                    let task =
                        self.chat_send(target, Command::RemoveQueued { id: id.clone() }, false);
                    if let Some(runtime) = self.chat_runtime_mut(target)
                        && runtime.next_command != sent
                        && let Some(pending) = runtime.commands.newest_mut()
                    {
                        pending.recall = Some(id);
                        runtime.recalling.push(Recall {
                            message,
                            answered,
                            returns: false,
                            batch: None,
                        });
                    }
                    return task;
                }
            },
            Action::HistoryOlder(target) => {
                if let Some(runtime) = self.chat_runtime_mut(target) {
                    runtime.recall(true);
                }
            }
            Action::ResolvePermissions(target) => {
                let Some(runtime) = self.chat_runtime_mut(target) else {
                    return Task::none();
                };
                let resolve = card_control_id(target.card, PERMISSION_RESOLVE_CONTROL);
                if runtime.permission_picker {
                    return self.handle_chat_ui(Action::DismissPicker(target, resolve));
                }
                let task = self.handle_chat_ui(Action::PermissionPicker(target, true));
                if let Some(runtime) = self.chat_runtime_mut(target) {
                    runtime.picker_opener = Some(resolve);
                }
                return task;
            }
            Action::DismissPicker(target, opener) => {
                let Some(runtime) = self.chat_runtime_mut(target) else {
                    return Task::none();
                };
                let open = runtime.account_picker
                    || runtime.permission_picker
                    || runtime.model_picker.is_some();
                runtime.close_account_picker();
                runtime.permission_picker = false;
                runtime.model_picker = None;
                runtime.picker_keyboard = false;
                runtime.picker_opener = None;
                if !open {
                    return Task::none();
                }
                return crate::ui_controls::return_focus(opener).map(cosmic::Action::App);
            }
            Action::PermissionPicker(target, open) => {
                if let Some(runtime) = self.chat_runtime_mut(target) {
                    runtime.close_footer_menus();
                    runtime.picker_keyboard = false;
                    runtime.picker_opener = None;
                    runtime.permission_picker = open;
                    if open {
                        runtime.model_picker = None;
                        runtime.close_account_picker();
                        runtime.permissions_form.page = permissions::Page::Blocked;
                        if runtime.reads_permission_settings() {
                            return self.chat_send(target, Command::RefreshPermissions, false);
                        }
                    }
                }
            }
            Action::PermissionPage(target, page) => {
                if let Some(runtime) = self.chat_runtime_mut(target) {
                    runtime.permissions_form.page = page;
                }
            }
            Action::PermissionRuleText(target, text) => {
                if let Some(runtime) = self.chat_runtime_mut(target) {
                    runtime.permissions_form.rule = text;
                }
            }
            Action::PermissionBehavior(target, behavior) => {
                if let Some(runtime) = self.chat_runtime_mut(target) {
                    runtime.permissions_form.behavior = behavior;
                }
            }
            Action::PermissionEnvironmentText(target, text) => {
                if let Some(runtime) = self.chat_runtime_mut(target) {
                    runtime.permissions_form.environment = text;
                }
            }
            Action::PermissionSetting(target, update) => {
                let command = Command::UpdatePermissionSettings { update };
                if self
                    .chat_runtime(target)
                    .is_some_and(Runtime::can_send_after_idle_resume)
                {
                    return self.wake_parked_chat(target, IdleResumeAction::Command(command));
                }
                return self.chat_send(target, command, false);
            }
            Action::PermissionRetry(target, id) => {
                let Some(runtime) = self.chat_runtime_mut(target) else {
                    return Task::none();
                };
                if let Some(denial) = runtime
                    .snapshot
                    .permission_denials
                    .iter()
                    .find(|denial| denial.tool_use_id == id)
                    && let Some(retry) = permissions::retry_draft(denial)
                {
                    let mut draft = runtime.composer.text();
                    if !draft.trim().is_empty() {
                        draft.push_str("\n\n");
                    }
                    draft.push_str(&retry);
                    runtime.replace_edited_draft(text_editor::Content::with_text(&draft));
                    runtime.permission_picker = false;
                    return iced::widget::operation::focus(card_control_id(
                        target.card,
                        "chat-composer",
                    ));
                }
            }
            Action::PermissionDismiss(target, tool_use_id) => {
                let command = Command::DismissPermissionDenial { tool_use_id };
                if self
                    .chat_runtime(target)
                    .is_some_and(Runtime::can_send_after_idle_resume)
                {
                    return self.wake_parked_chat(target, IdleResumeAction::Command(command));
                }
                return self.chat_send(target, command, false);
            }
            Action::Files(target, request, result) => {
                if let Some(runtime) = self.chat_runtime_mut(target)
                    && let Some(offset) = runtime.finish_file_suggestions(request, result)
                {
                    return view::completion_scroll(target, offset);
                }
            }
            Action::Find(target, query) => {
                if let Some(runtime) = self.chat_runtime_mut(target) {
                    runtime.find_navigation.cancel_all();
                    runtime.restore_find_disclosures();
                    runtime.find = Some(query);
                    runtime.refresh_find();
                    runtime.find_index = runtime.find_matches.len().saturating_sub(1);
                }
                // Just refreshed: stepping must not search the transcript again.
                return self.chat_find_step(target, true);
            }
            // Pressing the Previous or Next button blurs the search field;
            // the keyboard goes back to it, so Enter keeps stepping through
            // matches instead of reaching the composer and sending the draft.
            Action::FindNext(target, forward) => {
                return Task::batch([
                    self.chat_find_next(target, forward),
                    iced::widget::operation::focus(card_control_id(target.card, "chat-find"))
                        .map(cosmic::Action::App),
                ]);
            }
            Action::FindRetry(target) => return self.retry_find(target),
            Action::FindAvailable => {
                let targets: Vec<_> = self
                    .cards
                    .values()
                    .filter_map(|card| match card {
                        CardRuntime::Chat(runtime)
                            if runtime.visible.load(Ordering::Relaxed)
                                && runtime.find.is_some() =>
                        {
                            Some(runtime.target)
                        }
                        _ => None,
                    })
                    .collect();
                return Task::batch(
                    targets
                        .into_iter()
                        .map(|target| self.resume_current_find(target, true)),
                );
            }
            Action::FindGroups(target, epoch, query_epoch, run, result) => {
                return self.find_groups(target, epoch, query_epoch, run, result);
            }
            Action::FindHighlight(target, id) => return self.find_highlight(target, id),
            Action::FindHighlighted(target, id, attempt, ready) => {
                return self.find_highlighted(target, id, attempt, ready);
            }
            Action::SelectionRequested(target, copy) => {
                let Some(runtime) = self
                    .chat_runtime(target)
                    .filter(|runtime| runtime.visible.load(Ordering::Relaxed))
                else {
                    return Task::none();
                };
                return match copy {
                    Some(copy) => runtime.request_selection_copy(copy),
                    None => runtime.start_selection_catalog(),
                };
            }
            Action::SelectionPrepared(target, prepared) => {
                let Some(copy) = self
                    .chat_runtime(target)
                    .and_then(|runtime| runtime.accept_selection_catalog(prepared))
                else {
                    return Task::none();
                };
                return Task::batch([copy, self.resume_current_find(target, true)]);
            }
            Action::FindResume(target, intent, geometry_changed) => {
                return self.resume_find_navigation(target, intent, geometry_changed);
            }
            Action::FindExpired(target, intent) => self.expire_find_navigation(target, intent),
            Action::FindIndexed(target, intent, epoch, attempt, hit) => {
                return self.find_indexed(target, intent, epoch, attempt, hit);
            }
            Action::FindLocated(target, intent, epoch, location) => {
                return self.find_located(target, intent, epoch, location);
            }
            Action::CloseFind(target) => {
                if let Some(runtime) = self.chat_runtime_mut(target) {
                    runtime.find_navigation.cancel_all();
                    runtime.restore_find_disclosures();
                    runtime.find = None;
                    runtime.refresh_failure_previews();
                    runtime.find_matches.edit().clear();
                }
                return iced::widget::operation::focus(card_control_id(
                    target.card,
                    "chat-composer",
                ))
                .map(cosmic::Action::App);
            }
            Action::HistoryNewer(target) => {
                if let Some(runtime) = self.chat_runtime_mut(target) {
                    runtime.recall(false);
                }
            }
            Action::RetryEarlierHistory(target) => {
                let Some(runtime) = self.chat_runtime_mut(target) else {
                    return Task::none();
                };
                let Some(sought) = runtime.failed_history_seek() else {
                    return Task::none();
                };
                if !runtime.can_retry_history_seek() {
                    return Task::none();
                }
                runtime.earlier_page_failed = false;
                return self.follow_into_history(target, sought);
            }
            Action::Command(target, command) => {
                if matches!(command, Command::Branch { .. })
                    && self.chat_fork_target(target.card) != Some(target)
                {
                    return Task::none();
                }
                if matches!(command, Command::Compact | Command::Branch { .. })
                    && let Some(runtime) = self.chat_runtime_mut(target)
                {
                    runtime.close_footer_menus();
                }
                if command_wakes_parked_chat(&command)
                    && self
                        .chat_runtime(target)
                        .is_some_and(Runtime::can_send_after_idle_resume)
                {
                    return self.wake_parked_chat(target, IdleResumeAction::Command(command));
                }
                if command == Command::LoadEarlier
                    && let Some(runtime) = self.chat_runtime_mut(target)
                {
                    if runtime.selected_subagent.is_some() {
                        return Task::none();
                    }
                    runtime.deferred_hold = false;
                    if runtime
                        .commands
                        .iter()
                        .any(|pending| pending.page.is_none())
                        && runtime.deferred_page != Some(HistoryNavigation::Latest)
                    {
                        runtime.deferred_page = Some(HistoryNavigation::EarlierExplicit);
                        return Task::none();
                    }
                }
                if matches!(command, Command::Branch { .. })
                    && let Some(runtime) = self.chat_runtime_mut(target)
                    && runtime.commands.is_idle()
                    && !runtime.turn_under_way()
                {
                    runtime.branch_picker = false;
                    runtime.fork_requested = true;
                    runtime.fork_seen = runtime.snapshot.forked.clone();
                }
                // Stopped from the keyboard, focus moves to the control
                // just before Stop, which stays, rather than being lost with
                // Stop: the subagent's row in the inspector, or the way
                // back from its transcript. A press with the pointer leaves
                // no focus on Stop, so it moves nothing.
                if let Command::StopSubagent { id } = &command {
                    let keep = [
                        (agents::stop_control(id), agents::row_control(id)),
                        (
                            agents::HEADER_STOP_CONTROL.to_owned(),
                            agents::BACK_CONTROL.to_owned(),
                        ),
                    ]
                    .map(|(stop, before)| {
                        let before = card_control_id(target.card, &before);
                        iced::widget::operation::is_focused(card_control_id(target.card, &stop))
                            .then(move |focused| {
                                if focused {
                                    iced::widget::operation::focus(before.clone())
                                } else {
                                    iced::Task::none()
                                }
                            })
                            .map(cosmic::Action::App)
                    });
                    return Task::batch(
                        std::iter::once(self.chat_send(target, command, false)).chain(keep),
                    );
                }
                return self.chat_send(target, command, false);
            }
            Action::Dictate(target) => return self.dictation_toggle(target, None),
            Action::DictationStop(target) => {
                return match self.dictation_listening(target) {
                    Some(id) => self.dictation_stop(target, id, None),
                    None => Task::none(),
                };
            }
            Action::DictationDiscard(target) => return self.dictation_discard(target),
            Action::DictationDownload(target) => return self.dictation_download(target),
            Action::DictationDismiss(target) => {
                if let Some(runtime) = self.chat_runtime_mut(target)
                    && !runtime
                        .dictation
                        .as_ref()
                        .is_some_and(dictation::Pane::is_session)
                {
                    runtime.dictation = None;
                }
            }
            Action::DictationCancelDownload => self.dictation_cancel_install(),
            Action::DictationInstall(model) => {
                if let Err(message) = self.dictation_install(model) {
                    self.chat_ui.dictation.problem = Some(message);
                }
            }
            Action::DictationRemove(model) => self.dictation_remove(model),
            Action::DictationUpdate(update) => return self.dictation_update(update),
            Action::DictationIdle(uses) => self.dictation_idle(uses),
            Action::DictationOverdue(answers) => self.dictation_overdue(answers),
            Action::Interrupt(target) => {
                let Some(runtime) = self.chat_runtime_mut(target) else {
                    return Task::none();
                };
                if runtime.provider_stopped() {
                    return Task::none();
                }
                // Stop pressed again, as with Escape, while the first is on
                // its way: the control says so, and so does the composer
                // until that stop has gone.
                if runtime.commands.stopping() {
                    let provider = runtime.session.launch.provider.label();
                    runtime
                        .note_still_stopping(format!("{provider} is already stopping this turn."));
                    return Task::none();
                }
                if runtime.interrupt_casualties() > 0 && runtime.interrupt_armed.is_none() {
                    let at = Instant::now();
                    runtime.interrupt_armed = Some(at);
                    return cosmic::task::future(async move {
                        tokio::time::sleep(INTERRUPT_CONFIRMATION).await;
                        Message::ChatUi(Action::DisarmInterrupt(target, at))
                    });
                }
                runtime.interrupt_armed = None;
                // Before the turn has begun, Stop also takes back what was
                // lined up behind it. The provider is still told to stop, so
                // the turn ends as it begins.
                runtime.withdraw_before_turn();
                return self.chat_send(target, Command::Interrupt, false);
            }
            Action::SendQueuedNow(target) => {
                if !self
                    .chat_runtime_mut(target)
                    .is_some_and(|runtime| runtime.can_send_now())
                {
                    return Task::none();
                }
                return self.chat_send(target, Command::SendQueuedNow, false);
            }
            Action::CancelAutomaticSend(card) => {
                let cancelled = self.cancel_automatic_send(card);
                // The message is the person's to edit again, where they were.
                if self.workspace.focused() == Some(card) {
                    let focus =
                        iced::widget::operation::focus(card_control_id(card, "chat-composer"))
                            .map(cosmic::Action::App);
                    return Task::batch([cancelled, focus]);
                }
                return cancelled;
            }
            Action::DisarmInterrupt(target, at) => {
                if let Some(runtime) = self.chat_runtime_mut(target)
                    && runtime.interrupt_armed == Some(at)
                {
                    runtime.interrupt_armed = None;
                }
            }
            Action::ChangesPicker(target, open) => {
                if !matches!(self.cards.get(&target.card), Some(CardRuntime::Chat(runtime)) if runtime.target == target)
                {
                    return Task::none();
                }
                let Some(runtime) = self.chat_runtime_mut(target) else {
                    return Task::none();
                };
                if open {
                    runtime.close_footer_menus();
                    runtime.changes.show();
                } else {
                    // Back to the card it was opened from, where it is
                    // still drawn, and otherwise to the composer.
                    let back = runtime.changes.opened_from.take();
                    runtime.changes.close();
                    let composer = card_control_id(target.card, "chat-composer");
                    return match back {
                        Some(back) => workspace_widget::focus_or(
                            card_control_id(target.card, &back),
                            composer,
                        ),
                        None => iced::widget::operation::focus(composer),
                    }
                    .map(cosmic::Action::App);
                }
                // The conversation's own summary is the list's first page,
                // shown at once while the read confirms it.
                return Task::batch([
                    self.chat_change_files(target, None, changes::Load::Follow),
                    iced::widget::operation::focus(card_control_id(
                        target.card,
                        "chat-changes-close",
                    ))
                    .map(cosmic::Action::App),
                ]);
            }
            Action::ChangeFiles(target, after) => {
                return self.chat_change_files(target, after, changes::Load::Shown);
            }
            Action::UnfoldEdits(target, key, unfold) => {
                if let Some(runtime) = self.chat_runtime_mut(target)
                    && let Some(turn) = runtime.turns.iter().position(|turn| turn.key == key)
                {
                    runtime.ensure_disclosure_synced();
                    if unfold {
                        runtime.edits_unfolded.edit().insert(key.clone());
                    } else {
                        runtime.edits_unfolded.edit().remove(&key);
                    }
                    runtime.note_disclosure_turn(key);
                    // The control pressed is gone: keep the keyboard among
                    // the cards, on the first one shown, or on the control
                    // that shows them again.
                    if let Some(control) = runtime.edits_focus(&runtime.turns[turn], unfold) {
                        return iced::widget::operation::focus(card_control_id(
                            target.card,
                            &control,
                        ))
                        .map(cosmic::Action::App);
                    }
                }
            }
            Action::OpenEdit(target, key, item, _card) => {
                return self.open_edit_in_editor_pane(target, key, item);
            }
            Action::ReviewTurnEdits(target) => {
                if !matches!(self.cards.get(&target.card), Some(CardRuntime::Chat(runtime)) if runtime.target == target)
                {
                    return Task::none();
                }
                if let Some(runtime) = self.chat_runtime_mut(target) {
                    runtime.close_footer_menus();
                }
                let scope = self.work_summary(target.card).scope;
                let folder = self
                    .pane_worktree_key(target.card, &scope)
                    .map_or_else(|| self.active_folder_scope(), |key| self.folder_scope(&key));
                if !folder {
                    self.context_sections.workspace_view =
                        context_sections::WorkspaceView::SourceControl;
                }
                self.context_sections.changes_shown = true;
                return self
                    .reveal_context_section(target.card, context_sections::Section::Workspace);
            }
            Action::ChangeSelect(target, key) => {
                if let Some(runtime) = self.chat_runtime_mut(target) {
                    let resolved_path = runtime
                        .changes
                        .list
                        .as_ref()
                        .unwrap_or(runtime.snapshot.file_changes.as_ref())
                        .files
                        .iter()
                        .find(|file| file.key == key)
                        .and_then(|file| file.resolved_path.clone());
                    runtime.changes.select(key);
                    runtime.changes.resolved_path = resolved_path;
                }
                return self.chat_change_patches(target, None, changes::Load::Shown);
            }
            Action::ChangeBack(target) => {
                if let Some(runtime) = self.chat_runtime_mut(target) {
                    runtime.changes.back();
                }
                // The remounted list restores its saved viewport in layout.
            }
            Action::ChangePatches(target, cursor) => {
                return self.chat_change_patches(target, cursor, changes::Load::Shown);
            }
            Action::ChangePatch(target, index) => {
                if let Some(runtime) = self.chat_runtime_mut(target) {
                    runtime.changes.patch_index = index;
                    runtime.changes.sync();
                }
            }
            Action::ChangePatchView(target, event) => {
                if let Some(runtime) = self.chat_runtime_mut(target) {
                    runtime.changes.patch_view.apply(event);
                }
            }
            Action::ChangesRecoloured(target, id, models, theme) => {
                // A recolour for a theme chosen and then left again, which
                // finished after the current one, is dropped.
                if let Some(runtime) = self.chat_runtime_mut(target)
                    && theme == runtime.syntax_theme
                {
                    runtime.changes.recoloured(id, models, theme);
                }
            }
            Action::ChangesLoaded(target, id, result, models, theme) => {
                let files = matches!(&result, Ok(chat::FileChangeReply::Files(_)));
                let Some(runtime) = self.chat_runtime_mut(target) else {
                    return Task::none();
                };
                let Some(load) = runtime.changes.complete(id, result, models, theme) else {
                    // A read that stopped when the chat view changed is
                    // sent again.
                    return self.follow_chat_changes(target, FollowChanges::Answered);
                };
                // An edit opened from its card is on a later page.
                if let Some(next) = runtime.changes.seeking() {
                    return self.chat_change_patches(target, Some(next), changes::Load::Shown);
                }
                // The theme changed while the page shown, perhaps the
                // first of several read for an edit, was on its way.
                let recolour = if !files && runtime.changes.coloured_otherwise(runtime.syntax_theme)
                {
                    runtime.recolour_changes()
                } else {
                    Task::none()
                };
                // A page asked for opens at its start; one read again as the
                // conversation moved on stays where the reader is.
                let scroll = if load == changes::Load::Shown {
                    iced::widget::scrollable::scroll_to(
                        card_control_id(
                            target.card,
                            if files {
                                "chat-changes-files"
                            } else {
                                "chat-changes-detail"
                            },
                        ),
                        iced::widget::scrollable::AbsoluteOffset {
                            x: Some(0.0),
                            y: Some(0.0),
                        },
                    )
                    .map(cosmic::Action::App)
                } else {
                    Task::none()
                };
                // What was reported while this read was answered.
                return Task::batch([
                    recolour,
                    scroll,
                    self.follow_chat_changes(target, FollowChanges::Answered),
                ]);
            }
            Action::ComposerActions(target, open) => {
                if !matches!(self.cards.get(&target.card), Some(CardRuntime::Chat(runtime)) if runtime.target == target)
                {
                    return Task::none();
                }
                if open {
                    self.dismiss_chat_picker();
                }
                if let Some(runtime) = self.chat_runtime_mut(target) {
                    runtime.composer_actions = open;
                    runtime.branch_picker = false;
                    if open {
                        runtime.composer_actions_query.clear();
                    }
                    // Opening starts the keyboard in the search, when there
                    // is one; see below.
                    runtime.composer_search_focused = open && runtime.composer_menu_searchable();
                }
                // The menu draws over the timeline, after everything the
                // keyboard already walks through, so opening it starts there:
                // in its search when it has commands or skills to find, or
                // else on its first row that can be pressed, so Tab and Enter
                // work from where it opened. Closing leaves focus alone: a
                // press elsewhere has already put it where the person meant,
                // and Escape returns it to the draft on its own.
                let transitioning = self.chat_ui.phases.contains_key(&target.card);
                let first = match self.cards.get(&target.card) {
                    Some(CardRuntime::Chat(runtime)) if open => {
                        if runtime.composer_menu_searchable() {
                            Some(COMPOSER_SEARCH)
                        } else {
                            runtime
                                .composer_action_rows(transitioning)
                                .into_iter()
                                .find_map(|(row, enabled)| enabled.then(|| row.id()))
                        }
                    }
                    _ => None,
                };
                if let Some(id) = first {
                    return iced::widget::operation::focus(card_control_id(target.card, id))
                        .map(cosmic::Action::App);
                }
            }
            Action::ComposerActionsQuery(target, query) => {
                if let Some(runtime) = self.chat_runtime_mut(target) {
                    runtime.composer_actions_query = query;
                    // Typing there says the search has the keyboard, which
                    // Shift+Tab back into it does not report.
                    runtime.composer_search_focused = true;
                }
            }
            Action::ComposerSearchFocus(target, focused) => {
                if let Some(runtime) = self.chat_runtime_mut(target) {
                    runtime.composer_search_focused = focused;
                }
            }
            Action::ComposerActionsSubmit(target) => {
                let transitioning = self.chat_ui.phases.contains_key(&target.card);
                let Some(CardRuntime::Chat(runtime)) = self.cards.get(&target.card) else {
                    return Task::none();
                };
                if runtime.target != target || !runtime.composer_actions {
                    return Task::none();
                }
                let Some((chosen, refocus)) = runtime
                    .composer_menu(transitioning)
                    .into_iter()
                    .find(|(_, enabled)| *enabled)
                    .map(|(entry, _)| match entry {
                        MenuEntry::Row(row) => (
                            runtime.composer_row_action(row),
                            // A row that closes the menu takes the search
                            // with it, so typing returns to the draft; a
                            // chooser or the fork picker takes focus itself,
                            // and steering leaves the menu open.
                            matches!(row, ComposerRow::Plan | ComposerRow::Compact),
                        ),
                        MenuEntry::Named(name) => (
                            Action::ComposerName(target, name.insertion.into_owned()),
                            false,
                        ),
                    })
                else {
                    return Task::none();
                };
                // Through the app's own dispatch, so every guard a pressed row
                // passes, such as a remote device refusing local files, holds
                // for Enter too.
                let task = self.dispatch(Message::ChatUi(chosen));
                if !refocus {
                    return task;
                }
                // Not after the action's reply: typing meanwhile belongs in
                // the draft too.
                return Task::batch([
                    task,
                    iced::widget::operation::focus(card_control_id(target.card, "chat-composer"))
                        .map(cosmic::Action::App),
                ]);
            }
            Action::ComposerName(target, insertion) => {
                let transitioning = self.chat_ui.phases.contains_key(&target.card);
                let Some(runtime) = self.chat_runtime_mut(target) else {
                    return Task::none();
                };
                // Only a name the menu still offers, and still lets be
                // pressed, is put in the draft: a command offered for an
                // empty draft is not one once the draft has words in it.
                let offered = runtime.composer_menu(transitioning).into_iter().find_map(
                    |(entry, enabled)| match entry {
                        MenuEntry::Named(name) if enabled && name.insertion == insertion => {
                            Some(name.kind)
                        }
                        _ => None,
                    },
                );
                let Some(kind) = offered else {
                    return Task::none();
                };
                runtime.close_footer_menus();
                runtime.name_in_draft(&insertion, kind);
                return iced::widget::operation::focus(card_control_id(
                    target.card,
                    "chat-composer",
                ))
                .map(cosmic::Action::App);
            }
            Action::BranchPicker(target, open) => {
                if open && self.chat_fork_target(target.card) != Some(target) {
                    return Task::none();
                }
                if open {
                    self.dismiss_chat_picker();
                }
                if let Some(runtime) = self.chat_runtime_mut(target) {
                    runtime.composer_actions = true;
                    runtime.branch_picker = open;
                    // The fork chooser replaces the search without its
                    // reporting the keyboard gone, and Back returns to the
                    // menu with the search unfocused.
                    runtime.composer_search_focused = false;
                    if open {
                        runtime.changes.close();
                    }
                }
                if open {
                    if self
                        .chat_runtime(target)
                        .is_some_and(Runtime::can_send_after_idle_resume)
                    {
                        return self.wake_parked_chat(
                            target,
                            IdleResumeAction::Command(Command::ListBranches),
                        );
                    }
                    return self.chat_send(target, Command::ListBranches, false);
                }
            }
            Action::ScheduleShown(target, shown) => {
                if let Some(runtime) = self.chat_runtime_mut(target) {
                    runtime.schedule_shown = shown;
                }
            }
            Action::RunMissed(target, run) => {
                let Some(runtime) = self.chat_runtime_mut(target) else {
                    return Task::none();
                };
                let command = Command::RunMissed(run);
                // cagents carries it out; only a schedule it keeps misses
                // anything.
                if !runtime.snapshot.capabilities.stops_schedule
                    || runtime.commands.repeats(&command)
                {
                    return Task::none();
                }
                return self.chat_send(target, command, false);
            }
            Action::StopScheduled(target, stop) => {
                let Some(runtime) = self.chat_runtime_mut(target) else {
                    return Task::none();
                };
                let now = chat::now_ms().unwrap_or_default();
                let schedule = runtime.snapshot.schedule.clone();
                if runtime.snapshot.capabilities.stops_schedule {
                    // cagents keeps this schedule, and stops it at once
                    // without involving the agent.
                    let items = stop.items(&schedule, now);
                    if items.is_empty()
                        || runtime
                            .commands
                            .repeats(&Command::StopScheduled(stop.clone()))
                    {
                        return Task::none();
                    }
                    for item in items {
                        if !runtime.schedule_stops.contains(&item) {
                            runtime.schedule_stops.push(item);
                        }
                    }
                    return self.chat_send(target, Command::StopScheduled(stop), false);
                }
                // A conversation whose provider keeps its own schedule can
                // only be asked to cancel it.
                let Some(text) = view::stop_prompt(&schedule, &stop, now) else {
                    return Task::none();
                };
                // Asked while a turn runs, the request steers it where the
                // provider takes that, or waits for it.
                let mode = if !runtime.turn_under_way() {
                    PromptMode::Send
                } else if runtime.snapshot.capabilities.steer && !runtime.snapshot.stopping() {
                    PromptMode::Steer
                } else {
                    PromptMode::Queue
                };
                for stop in stop.items(&schedule, now) {
                    if !runtime.schedule_stops.contains(&stop) {
                        runtime.schedule_stops.push(stop);
                    }
                }
                return self.chat_send(
                    target,
                    Command::Prompt {
                        text,
                        attachments: Vec::new(),
                        mode,
                    },
                    false,
                );
            }
            Action::ProviderParkedBeforeSend(target, id) => {
                let Some(runtime) = self.chat_runtime_mut(target) else {
                    return Task::none();
                };
                let Some(pending) = runtime
                    .commands
                    .in_flight()
                    .filter(|pending| pending.id == id)
                else {
                    return Task::none();
                };
                // Preserve any later draft or messages. The in-flight prompt
                // itself is the first unsent entry until its refusal is applied.
                let can_resubmit = pending.has_fresh_unsent_prompt()
                    && !runtime.composer_has_draft()
                    && runtime.commands.unsent().nth(1).is_none()
                    && runtime.followups.is_empty();
                let snapshot = Arc::make_mut(&mut runtime.snapshot);
                snapshot.provider_parked = true;
                snapshot.exited = true;
                let restored = self.handle_chat_ui_inner(Action::CommandFinished(
                    target,
                    id,
                    Err(chat::failure::PARKED_BEFORE_INPUT.into()),
                ));
                let submit = if can_resubmit {
                    self.handle_chat_ui(Action::Submit(target, PromptMode::Send))
                } else {
                    Task::none()
                };
                return Task::batch([restored, submit]);
            }
            Action::CommandFinished(target, id, result) => {
                let Some(runtime) = self.chat_runtime_mut(target) else {
                    return Task::none();
                };
                let Some(mut pending) = runtime.commands.finish(id) else {
                    return Task::none();
                };
                // A stop cagents could not carry out leaves what it named
                // scheduled, and Stop offered again.
                if pending.stops_scheduled() && result.is_err() {
                    runtime.schedule_stops.clear();
                }
                let provider = runtime.session.launch.provider;
                if pending.prompt_source.is_some() {
                    runtime.refresh_session();
                }
                let mode = match &pending.choice {
                    Some(commands::Choice::PermissionMode(mode))
                        if runtime.mode_to_remember.as_ref() == Some(mode) =>
                    {
                        runtime.mode_to_remember.take()
                    }
                    _ => None,
                };
                let remember = match mode {
                    Some(mode) if result.is_ok() => {
                        self.remember_chat_permission_mode(provider, &mode)
                    }
                    _ => Task::none(),
                };
                // A first send applies the draft's existing choice. An older
                // draft sent now must not replace the latest model preference.
                let remember_model = match (result.is_ok(), pending.queued, &pending.choice) {
                    (true, None, Some(commands::Choice::Model { model, reasoning })) => {
                        self.remember_chat_model(provider, Some(model.clone()), reasoning.clone())
                    }
                    _ => Task::none(),
                };
                let remember = Task::batch([remember, remember_model]);
                if let Some(step) = pending.queued {
                    return Task::batch([
                        remember,
                        self.queued_step_finished(target, step, pending, result),
                        self.next_chat_command(target),
                        self.resume_history_navigation(target),
                    ]);
                }
                let Some(runtime) = self.chat_runtime_mut(target) else {
                    return remember;
                };
                let mut followups_sent = false;
                let mut due = Task::none();
                // A message whose outcome is unknown, with what the
                // provider said of it, where it said anything. One sent
                // again stays unknown whatever went wrong this time: its
                // first sending may still arrive.
                let unconfirmed = match &result {
                    Err(error) => {
                        let outcome = chat::failure::DeliveryOutcome::parse(error)
                            .filter(|outcome| outcome.unknown);
                        if outcome.is_some() || pending.sent_again() {
                            pending.take_message().map(|message| (outcome, message))
                        } else {
                            None
                        }
                    }
                    Ok(()) => None,
                };
                let first_prompt = match (result, unconfirmed) {
                    (Ok(()), _) => {
                        if !pending.followups.is_empty() {
                            let before = runtime.followups.len();
                            runtime
                                .followups
                                .retain(|followup| !pending.followups.contains(&followup.id));
                            followups_sent = runtime.followups.len() != before;
                            let _ = runtime.present();
                        }
                        if let Some(sent) = pending.sent.take()
                            && pending
                                .prompt_source
                                .as_ref()
                                .is_none_or(|source| source == runtime.history.recovery_source())
                        {
                            runtime.remember_with_attachments(
                                sent,
                                std::mem::take(&mut pending.sent_attachments),
                            );
                        }
                        if let Some(request) = &pending.request {
                            runtime.answers.retain(|(id, _), _| id != request);
                        }
                        runtime.refresh();
                        let snapshot = runtime.snapshot.clone();
                        runtime.commands.accept(&mut pending, &snapshot);
                        let items = runtime.presents();
                        runtime.settle_commands(&snapshot, items);
                        runtime.prepare_local_prompt();
                        if runtime.commands.turn_coming(&snapshot) {
                            due = commands_due(target);
                        }
                        if pending.page == Some(view::Page::Latest)
                            && runtime.deferred_page == Some(HistoryNavigation::Latest)
                        {
                            runtime.deferred_page = None;
                        }
                        if pending.page == Some(view::Page::Latest)
                            && runtime.selected_subagent.is_none()
                            && runtime.scroll_memory.edge(None) == Some(scroll::Edge::Latest)
                        {
                            let snap = scroll::snap_to_edge(
                                target,
                                scroll::Edge::Latest,
                                runtime.find_navigation.guard(),
                                runtime.find_navigation.document_epoch(),
                            )
                            .map(cosmic::Action::App);
                            if followups_sent {
                                self.persist();
                            }
                            return Task::batch([
                                remember,
                                snap,
                                due,
                                self.next_chat_command(target),
                                self.dispatch_queued(target),
                                self.resume_history_navigation(target),
                            ]);
                        }
                        pending.first_prompt
                    }
                    (Err(error), Some((None, (outgoing, command)))) => {
                        // Sent again and failed for a reason that says
                        // nothing of its first sending: it goes back to
                        // being not confirmed, as it was.
                        runtime.commands.return_unconfirmed(outgoing, command);
                        runtime.prepare_local_prompt();
                        runtime.note(error);
                        None
                    }
                    (Err(error), Some((Some(outcome), (outgoing, command)))) => {
                        // The provider may have the message, so it does not
                        // go back to the composer, where sending it again
                        // could deliver it twice. It stays where it was
                        // going, as not confirmed, and what was written
                        // after it still goes. Held follow-ups it carried
                        // are in it now.
                        if !pending.followups.is_empty() {
                            let before = runtime.followups.len();
                            runtime
                                .followups
                                .retain(|followup| !pending.followups.contains(&followup.id));
                            followups_sent = runtime.followups.len() != before;
                            let _ = runtime.present();
                        }
                        // The reader can still find it to write again,
                        // whatever becomes of it here.
                        if let Some(sent) = pending.sent.take() {
                            runtime.remember_with_attachments(
                                sent,
                                std::mem::take(&mut pending.sent_attachments),
                            );
                        }
                        let connection = runtime.handle().cloned();
                        runtime.commands.hold_unconfirmed(
                            outgoing,
                            command,
                            outcome.notice,
                            connection.as_ref(),
                        );
                        runtime.prepare_local_prompt();
                        // An outcome about the conversation is its state too.
                        if !outcome.notice {
                            runtime.note(error.clone());
                            runtime.error = Some(error);
                        }
                        None
                    }
                    // Asked for back or removed and not let go of: that
                    // answers the reader, said where they asked, and is not
                    // the conversation's failure.
                    (Err(error), None) if pending.recall.is_some() => {
                        let id = pending.recall.as_deref();
                        if let Some(index) = runtime
                            .recalling
                            .iter()
                            .position(|recall| Some(recall.message.id.as_str()) == id)
                        {
                            let recall = runtime.recalling.remove(index);
                            let listed = runtime
                                .snapshot
                                .queued_messages
                                .iter()
                                .any(|queued| queued.id == recall.message.id);
                            let label = runtime.session.launch.provider.label();
                            let note = recall.refused(label, listed, Some(&error));
                            runtime.note_attempt(note);
                        }
                        None
                    }
                    (Err(error), None)
                        if provider == Provider::Omp
                            && error.starts_with(chat::failure::OMP_PROMPT_REFUSED) =>
                    {
                        if let Some(source) = pending.prompt_source.as_ref()
                            && source != runtime.history.recovery_source()
                        {
                            for outgoing in runtime.commands.withdraw_messages_for_source(source) {
                                runtime.history.remember_recoverable_for(
                                    source.clone(),
                                    outgoing.prompt.text().to_owned(),
                                    outgoing.prompt.attachments,
                                );
                            }
                        } else {
                            let later = runtime.commands.withdraw_messages();
                            runtime.take_back_lined_up(later);
                        }
                        if let Some(outgoing) = pending.outgoing.take() {
                            runtime.restore_refused_omp_prompt(
                                outgoing.prompt,
                                pending.prompt_source.take(),
                            );
                        } else {
                            runtime.note(error);
                        }
                        self.persist();
                        None
                    }
                    (Err(error), None) if is_stale_pagination_edge_error(pending.page, &error) => {
                        runtime.page_request = None;
                        runtime.earlier_asked = None;
                        runtime.later_asked = None;
                        runtime.sought = None;
                        if runtime.deferred_page != Some(HistoryNavigation::Seek) {
                            runtime.scroll_memory.release(scroll::Edge::Start);
                            runtime.scroll_memory.cancel_landing();
                            if matches!(
                                (pending.page, runtime.deferred_page),
                                (Some(view::Page::Newer), Some(HistoryNavigation::NewerEdge))
                                    | (
                                        Some(view::Page::Earlier),
                                        Some(
                                            HistoryNavigation::EarlierEdge
                                                | HistoryNavigation::EarlierExplicit
                                                | HistoryNavigation::ContinueSeek
                                        )
                                    )
                            ) {
                                runtime.deferred_page = None;
                            }
                        }
                        runtime.refresh();
                        None
                    }
                    (Err(error), None) => {
                        let failed_earlier_page = pending.page == Some(view::Page::Earlier)
                            && runtime.snapshot.history.unfetched.unwrap_or(0) > 0;
                        let failed_provider_seek = pending.seeks()
                            && runtime.deferred_page == Some(HistoryNavigation::ContinueSeek);
                        if failed_earlier_page || failed_provider_seek {
                            runtime.earlier_page_failed = true;
                        }
                        if pending.page == Some(view::Page::Latest) {
                            runtime.scroll_memory.release(scroll::Edge::Latest);
                            runtime.scroll_memory.cancel_preserve(pending.id);
                        }
                        if pending.page.is_some() || pending.seeks() {
                            runtime.page_request = None;
                            runtime.earlier_asked = None;
                            runtime.later_asked = None;
                            runtime.sought = None;
                            // Stop the failed request's own continuation.
                            // A newer gesture still gets to choose the next window.
                            if runtime.deferred_page != Some(HistoryNavigation::Seek) {
                                runtime.scroll_memory.release(scroll::Edge::Start);
                                runtime.scroll_memory.cancel_landing();
                                if runtime.deferred_page == Some(HistoryNavigation::ContinueSeek) {
                                    runtime.deferred_page = None;
                                }
                            }
                        }
                        // A message the provider did not take goes back to
                        // the composer, and so does any written after it:
                        // sent without it, they would arrive out of order.
                        // Held follow-ups were written after it too, or are
                        // what it carried.
                        let unsent = pending.take_unsent();
                        if let Some(outgoing) = unsent {
                            let mut messages = vec![outgoing];
                            messages.extend(runtime.commands.withdraw_messages());
                            runtime.take_back_lined_up(messages);
                            runtime.prepare_local_prompt();
                        } else if !pending.followups.is_empty() {
                            runtime.restore_followups();
                        }
                        runtime.note(error.clone());
                        runtime.fork_requested = false;
                        runtime.error = Some(error);
                        None
                    }
                };
                // Sent follow-ups were saved with the draft, so a restart
                // before the next save would offer them to send again.
                if followups_sent {
                    self.persist();
                }
                if let Some((prompt, has_image)) = first_prompt {
                    self.name_channel_from_prompt(target, &prompt, has_image);
                }
                // Idle may have arrived while this command was awaiting its
                // acknowledgement. No later provider event is guaranteed to
                // wake the follow-up again once the command releases it.
                return Task::batch([
                    remember,
                    due,
                    self.next_chat_command(target),
                    self.dispatch_queued(target),
                    self.resume_history_navigation(target),
                ]);
            }
            Action::RetryUnconfirmed(target, key) => {
                if self.chat_start_pending(target.card) || self.chat_closed_elsewhere(target.card) {
                    return Task::none();
                }
                let Some(runtime) = self.chat_runtime_mut(target) else {
                    return Task::none();
                };
                // Taken out only where it can go. Should it wait and be
                // withdrawn or abandoned, it comes back as not confirmed.
                if !runtime
                    .commands
                    .find_unconfirmed(key)
                    .is_some_and(|unconfirmed| runtime.can_retry(unconfirmed))
                {
                    return Task::none();
                }
                let Some((outgoing, command)) = runtime.commands.take_unconfirmed(key) else {
                    return Task::none();
                };
                return self.chat_send_step(
                    target,
                    command,
                    Carrying::Again(outgoing),
                    None,
                    LatestReader::Follow,
                );
            }
            Action::DismissUnconfirmed(target, key) => {
                if let Some(runtime) = self.chat_runtime_mut(target)
                    && runtime.commands.take_unconfirmed(key).is_some()
                {
                    runtime.prepare_local_prompt();
                }
            }
            Action::CommandsDue(target) => {
                let Some(runtime) = self.chat_runtime_mut(target) else {
                    return Task::none();
                };
                let snapshot = runtime.snapshot.clone();
                let items = runtime.presents();
                if runtime.settle_commands(&snapshot, items) {
                    runtime.prepare_local_prompt();
                }
                // A conversation still working reports again when it stops,
                // and its report settles the message then.
                return Task::batch([
                    self.next_chat_command(target),
                    self.dispatch_queued(target),
                    self.resume_history_navigation(target),
                ]);
            }
            Action::Toggle(target, row) => {
                if let Some(runtime) = self.chat_runtime_mut(target) {
                    let Some(item) = runtime.action_item(&row).cloned() else {
                        return Task::none();
                    };
                    let id = item.id.clone();
                    let open = !runtime.row_expanded(&item);
                    // Opened, a launch's row shows the report it holds.
                    let holds_report =
                        runtime.selected_subagent.is_none() && runtime.reports.contains_key(&id);
                    runtime.find_navigation.cancel();
                    if runtime.selected_subagent.is_none() {
                        runtime.ensure_disclosure_synced();
                    }
                    if requires_row_identity(&runtime.colliding_row_ids, &id) {
                        let row = runtime.row_target(&item);
                        runtime.find_expanded_rows.edit().remove(&row);
                        let expansions = runtime.row_expansions.edit();
                        expansions.retain(|(current, _)| current != &row);
                        expansions.push((row, open));
                    } else {
                        let expanded = if let Some(child) = &runtime.selected_subagent {
                            if let Some(disclosure) = runtime.child_find_disclosure.get_mut(child) {
                                disclosure.manual_item(&id);
                            }
                            runtime.child_expanded.entry(child.clone()).or_default()
                        } else {
                            runtime.find_disclosure.manual_item(&id);
                            &mut runtime.expanded
                        };
                        let expanded = expanded.edit();
                        if open {
                            expanded.insert(id.clone());
                        } else {
                            expanded.remove(&id);
                        }
                        if runtime.selected_subagent.is_none() {
                            runtime.follow_lone_step(&id, open);
                        }
                    }
                    runtime.note_disclosure_item(&item);
                    if matches!(
                        &item.content,
                        ItemContent::Delivery {
                            kind: chat::DeliveryKind::Report,
                            ..
                        }
                    ) {
                        let snapshot = runtime.snapshot.clone();
                        runtime.prepare_transcript_cache(&snapshot);
                        return Task::none();
                    }
                    if holds_report && open {
                        let snapshot = runtime.snapshot.clone();
                        runtime.prepare_transcript_cache(&snapshot);
                    }
                    if CachedItem::prose(&item.content).is_none()
                        || runtime.coordination_for(&item).is_some()
                    {
                        // A collapsed item can still be awaiting authenticated
                        // bookmark-prefix verification. Opening it must not
                        // replace that owner with an unverified cold reader;
                        // completion installs using the current disclosure.
                        let key = runtime.cache_key(&item).to_owned();
                        if runtime
                            .presentation_cache()
                            .get(&key)
                            .is_some_and(|cached| {
                                cached.preparing
                                    || cached
                                        .item
                                        .as_ref()
                                        .is_some_and(|owner| !Arc::ptr_eq(owner, &item))
                            })
                        {
                            return Task::none();
                        }
                        if runtime.selected_subagent.is_none() {
                            runtime.ensure_cache_synced();
                        }
                        let previous = runtime.presentation_cache_mut().remove(&key);
                        let mut cached = CachedItem::updated(
                            &item.content,
                            runtime.syntax_theme,
                            previous,
                            open,
                            false,
                            None,
                        );
                        cached.item = Some(item);
                        runtime.presentation_cache_mut().insert(key, cached);
                        if runtime.selected_subagent.is_none() {
                            runtime.mark_cache_synced();
                        }
                    }
                }
            }
            Action::ToggleTurn(target, key) => {
                if let Some(runtime) = self.chat_runtime_mut(target) {
                    runtime.find_navigation.cancel();
                    // Invert the visible default on the first toggle, then
                    // remember explicit choices across paging. Ignore stale keys.
                    if let Some(turn) = runtime.turns.iter().find(|turn| turn.key == key) {
                        let open = !runtime.group_open(turn);
                        // A strip that stands for its only step opens and
                        // closes that step, as its own row does.
                        if runtime.strip_stands_for_step(turn)
                            && let Some(only) = runtime.strip_work(turn).into_iter().next()
                            && let Some(item) = runtime.snapshot.items.get(only.index)
                        {
                            let row = runtime.row_target(item);
                            return self.handle_chat_action(Action::Toggle(target, row));
                        }
                        runtime.ensure_disclosure_synced();
                        runtime.find_disclosure.manual_turn(&key);
                        runtime.opened.edit().insert(key.clone(), open);
                        runtime.note_disclosure_turn(key);
                    }
                }
            }
            Action::ToggleFailure(target, key) => {
                if let Some(runtime) = self.chat_runtime_mut(target)
                    && runtime
                        .failure_ui
                        .incidents
                        .iter()
                        .any(|incident| incident.key == key)
                {
                    runtime.failure_ui.find_expanded.remove(&key);
                    let expanded = runtime.failure_ui.expanded.edit();
                    if !expanded.remove(&key) {
                        expanded.insert(key.clone());
                        runtime.cache_failure_preview(&key);
                    }
                }
            }
            Action::CopyFailure(target, key) => {
                if self
                    .chat_runtime_mut(target)
                    .is_some_and(|runtime| runtime.failure_originals_retained(&key).is_some())
                {
                    return self.start_failure_copy(target, key);
                }
                if let Some(runtime) = self.chat_runtime_mut(target)
                    && let Some(text) = runtime.failure_details(&key)
                {
                    text_copy::invalidate();
                    return iced::clipboard::write(text).map(cosmic::Action::App);
                }
            }
            Action::FailureCopied(target, key, request, result) => {
                return self.finish_failure_copy(target, key, request, result);
            }
            Action::SearchType(target, picker, text) => {
                let Some(runtime) = self.chat_runtime_mut(target) else {
                    return Task::none();
                };
                let extended = |query: &str| format!("{query}{text}");
                // The picker whose row had the keyboard, not whichever open
                // picker would take focus first: a letter typed on an account
                // row stays in the account search even with the model
                // picker also open.
                let query = match picker {
                    SearchPicker::Model => runtime
                        .model_picker
                        .as_ref()
                        .map(|picker| Action::ModelQuery(target, extended(&picker.query))),
                    SearchPicker::Account => runtime
                        .account_query
                        .as_deref()
                        .filter(|_| runtime.account_picker)
                        .map(|query| Action::AccountQuery(target, extended(query))),
                };
                let Some(query) = query else {
                    return Task::none();
                };
                // The keyboard goes back to the field it typed into, with its
                // cursor after the new text, so the next letters land there.
                let search = card_control_id(target.card, picker.search_control());
                runtime.picker_focus = 0;
                return Task::batch([
                    self.handle_chat_ui(query),
                    widget::text_input::focus(search.clone()).map(cosmic::Action::App),
                    widget::text_input::move_cursor_to_end(search).map(cosmic::Action::App),
                ]);
            }
            Action::SearchFocused(target) => {
                if let Some(runtime) = self.chat_runtime_mut(target)
                    && runtime.account_picker
                {
                    runtime.picker_focus = 0;
                }
            }
            Action::AgentsHover(target, over) => {
                if let Some(runtime) = self.chat_runtime_mut(target) {
                    runtime.agents_hold = over.then(|| runtime.agents_now());
                }
            }
            Action::AgentsFinished(target, shown) => {
                if let Some(runtime) = self.chat_runtime_mut(target) {
                    runtime.finished_agents_shown = shown;
                }
            }
            Action::AgentsMore(target) => {
                if let Some(runtime) = self.chat_runtime_mut(target) {
                    runtime.agents_limit = runtime.agents_limit.saturating_add(agents::PAGE);
                }
            }
            Action::OpenStartedAgent(target, agent) => {
                if self.workspace_inputs_blocked() || self.navigation_completion_blocked() {
                    return Task::none();
                }
                let Some(agent) = self
                    .workspace_model
                    .agents
                    .iter()
                    .find(|listed| listed.id == agent && !listed.closed)
                    .cloned()
                else {
                    self.status = Some(TransientNotice::warning(
                        "This agent is closed or not open on this device.",
                    ));
                    return Task::none();
                };
                let started = agent.session.is_some() || agent.console.is_some();
                let opened = if self.workspace_model.agent_view_scope(&agent).is_some() {
                    let Some(opened) = self.open_agent_pane(&agent, "") else {
                        return Task::none();
                    };
                    opened
                } else if started {
                    // Placed in no single view, a started agent is still
                    // shown wherever its session is.
                    self.open_agent_tab(&agent.id.to_string())
                } else {
                    // Until it starts, only a pane the daemon already
                    // placed for it can be shown.
                    self.status = Some(TransientNotice::warning(
                        "This agent has not started yet; open it once it has.",
                    ));
                    return Task::none();
                };
                // An inspector covering a narrow pane gives it back, as
                // choosing a subagent does.
                return Task::batch([self.close_pane_inspector_overlay(target.card), opened]);
            }
            Action::OpenAutomation(_, id) => return self.open_automation(id),
            Action::AutomationsMore(target) => {
                if let Some(runtime) = self.chat_runtime_mut(target) {
                    runtime.automations_unfolded = true;
                }
            }
            Action::OpenAutomations(_) => return self.open_automations(),
            Action::ShowInInspector(target, section) => {
                return self.show_in_inspector(target, section);
            }
            Action::SelectSubagent(target, selected) => {
                text_copy::invalidate();
                if let Some(runtime) = self.chat_runtime_mut(target) {
                    // The selected row stays a control, so that its tooltip
                    // and focus reach what it says; choosing it again keeps
                    // the reader's place, find and text selection as they
                    // were.
                    if selected == runtime.selected_subagent && selected.is_none() {
                        return self.resume_history_navigation(target);
                    }
                    let opening = selected.is_some();
                    if selected != runtime.selected_subagent {
                        runtime.select_subagent(selected);
                    }
                    if !opening {
                        return Task::batch([
                            self.resume_history_navigation(target),
                            Self::leave_subagent_bar(target.card),
                        ]);
                    }
                    // An inspector covering a narrow pane would hide the
                    // transcript its row just opened, so it gives the pane
                    // back, as Escape would.
                    return self.close_pane_inspector_overlay(target.card);
                }
            }
            Action::CopyMessage(target, id, source) => {
                return self.start_message_copy(target, id, None, source);
            }
            Action::CopyStep(target, id, part, source) => {
                return self.start_message_copy(target, id, Some(part), Some(source));
            }
            Action::MessageCopied(target, id, request, result) => {
                return self.finish_message_copy(target, id, *request, result);
            }
            Action::LogicalProseRead(target, source, result) => {
                if let Some(runtime) = self.chat_runtime_mut(target)
                    && runtime.logical_prose.complete(&source, result)
                    && runtime.visible.load(Ordering::Relaxed)
                    && let Some(raw) = runtime.logical_prose.raw()
                {
                    let clock = runtime.source_clock;
                    runtime.install_snapshot(raw, clock);
                }
            }
            Action::LogicalProsePrefix(target, source, checkpoint) => {
                if let Some(runtime) = self.chat_runtime_mut(target)
                    && runtime.logical_prose.complete_prefix(source, checkpoint)
                    && runtime.visible.load(Ordering::Relaxed)
                    && let Some(raw) = runtime.logical_prose.raw()
                {
                    runtime.install_snapshot(raw, runtime.source_clock);
                }
            }
            Action::Copy(target, row, part) => {
                let Some(runtime) = self.chat_runtime_mut(target) else {
                    return Task::none();
                };
                let key = text_copy::CopyKey::Row(row.clone(), part.clone());
                let text = runtime.inline_copy_text(&row, part);
                if let Some(text) = text {
                    text_copy::invalidate();
                    return Task::batch([
                        iced::clipboard::write(text).map(cosmic::Action::App),
                        runtime.tell_copy(key, None),
                    ]);
                }
            }
            Action::Unfold(target, row, part) => {
                if let Some(runtime) = self.chat_runtime_mut(target)
                    && let Some(item) = runtime.action_item(&row)
                {
                    if requires_row_identity(&runtime.colliding_row_ids, &item.id) {
                        let choice = (runtime.row_target(item), part);
                        let item = item.clone();
                        runtime.find_navigation.cancel();
                        if runtime.selected_subagent.is_none() {
                            runtime.ensure_disclosure_synced();
                        }
                        let removed_find = runtime.find_unfolded_rows.contains(&choice)
                            && runtime.find_unfolded_rows.edit().remove(&choice);
                        if !removed_find && !runtime.row_unfolded.edit().remove(&choice) {
                            runtime.row_unfolded.edit().insert(choice);
                        }
                        runtime.note_disclosure_item(&item);
                        if runtime.steps_open_differ(&item) {
                            return self.handle_chat_ui(Action::Toggle(target, row));
                        }
                        return Task::none();
                    }
                    let key = runtime.fold_key(item, &part);
                    let item = item.clone();
                    runtime.find_navigation.cancel();
                    if runtime.selected_subagent.is_none() {
                        runtime.ensure_disclosure_synced();
                    }
                    let unfolded = if let Some(child) = &runtime.selected_subagent {
                        if let Some(disclosure) = runtime.child_find_disclosure.get_mut(child) {
                            disclosure.manual_part(&key);
                        }
                        runtime.child_unfolded.entry(child.clone()).or_default()
                    } else {
                        runtime.find_disclosure.manual_part(&key);
                        runtime.unfolded.edit()
                    };
                    if !unfolded.remove(&key) {
                        unfolded.insert(key);
                    }
                    runtime.note_disclosure_item(&item);
                    if runtime.steps_open_differ(&item) {
                        return self.handle_chat_ui(Action::Toggle(target, row));
                    }
                }
            }
            Action::OpenSession(prefix) => {
                return self.open_session_link(prefix);
            }
            Action::OpenAgent(prefix) => {
                return self.open_agent_tab(&prefix);
            }
            Action::SessionResolved(result) => {
                return self.session_link_resolved(result);
            }
            Action::SessionLinkWindowBackend(slot, session, wayland) => {
                return self.session_window_backend(slot, session, wayland);
            }
            Action::SessionLinkToken(slot, session, token) => {
                return session_links::handoff_session_window(slot, session, token);
            }
            Action::SessionLinkOpened(result) => {
                if let Err(error) = result {
                    self.status = Some(TransientNotice::warning(error));
                }
            }
            Action::OpenUrl(raw) => return self.open_chat_url(None, &raw),
            Action::OpenChangedFile(target, path) => {
                return self.chat_open_changed_file(target, path);
            }
            Action::ChangedFileResolved(target, id, reported, result) => {
                return self.chat_changed_file_resolved(target, id, reported, result);
            }
            Action::OpenArtifact(target, shown) => {
                if self.chat_runtime_mut(target).is_some() {
                    return self.open_artifact(&shown);
                }
            }
            Action::OpenDocument(target, raw) => {
                if let Some(runtime) = self.chat_runtime_mut(target) {
                    let document = runtime.document_link_origin();
                    return self.open_clicked_document_link_from(
                        Some(target.card),
                        document.as_deref(),
                        &raw,
                    );
                }
            }
            Action::OpenDocumentFrom(target, document, raw) => {
                if self.chat_runtime_mut(target).is_some() {
                    return self.open_clicked_document_link_from(
                        Some(target.card),
                        document.as_deref(),
                        &raw,
                    );
                }
            }
            Action::OpenSharedUrl(target, url) => {
                if self.chat_runtime_mut(target).is_some() {
                    return self.open_chat_url(Some(target.card), &url);
                }
            }
            Action::OpenSharedDocument(target, raw) => {
                return self.handle_chat_ui(Action::OpenDocument(target, raw.to_string()));
            }
            Action::LoadImage(target, row) => {
                if let Some(runtime) = self.chat_runtime_mut(target)
                    && let Some(item) = runtime.action_item(&row)
                    && is_picture(&item.content)
                {
                    let key = runtime.cache_key(item).to_owned();
                    images::request(runtime, &key);
                }
            }
            Action::LoadFigure(target, id) => {
                if let Some(runtime) = self.chat_runtime_mut(target) {
                    return images::figure::load(runtime, id);
                }
            }
            Action::FigureLoaded(target, id, attempt, outcome) => {
                if let Some(runtime) = self.chat_runtime_mut(target) {
                    return images::figure::complete(runtime, id, attempt, outcome);
                }
            }
            Action::ProbeFigures(target) => {
                if let Some(runtime) = self.chat_runtime_mut(target) {
                    return images::figure::probe(runtime);
                }
            }
            Action::FiguresProbed(target, probed) => {
                if let Some(runtime) = self.chat_runtime_mut(target) {
                    return images::figure::probed(runtime, probed);
                }
            }
            Action::RecheckFigure(target, id) => {
                if let Some(runtime) = self.chat_runtime_mut(target) {
                    images::figure::recheck(runtime, id);
                }
            }
            Action::FigureOutOfSight => {}
            Action::LoadPagePreview(target, id, dark) => {
                if let Some(runtime) = self.chat_runtime_mut(target) {
                    return page_previews::load(runtime, id, dark);
                }
            }
            Action::PagePreviewLoaded(target, id, dark, outcome) => {
                if let Some(runtime) = self.chat_runtime_mut(target) {
                    return page_previews::complete(runtime, id, dark, outcome);
                }
            }
            Action::RecheckPagePreview(target, id, dark) => {
                if let Some(runtime) = self.chat_runtime_mut(target) {
                    page_previews::recheck(runtime, id, dark);
                }
            }
            Action::Figure(target, id, command) => {
                return self.figure_command(target, id, command);
            }
            Action::ThumbnailLoaded(target, path, loaded) => {
                if let Some(runtime) = self.chat_runtime_mut(target) {
                    runtime.thumbnails.complete(&path, loaded);
                }
            }
            Action::ImageLoaded(target, item, attempt, loaded) => {
                let explicit_pressure = self
                    .chat_runtime_mut(target)
                    .and_then(|runtime| images::complete(runtime, &item, attempt, loaded));
                if let Some(mut missing) = explicit_pressure {
                    // Explicit reader interest outranks automatic previews in
                    // other panes too. Their live widget/gallery clones keep
                    // their leases until redraw or close actually retires them.
                    for card in self.cards.values_mut() {
                        if let CardRuntime::Chat(runtime) = card
                            && runtime.target != target
                        {
                            missing = images::evict_ready(runtime, missing);
                            if missing == 0 {
                                break;
                            }
                        }
                    }
                }
            }
            Action::OpenImageExternally(target, row) => {
                let stored = self
                    .chat_runtime(target)
                    .and_then(|runtime| runtime.action_item(&row))
                    .and_then(|item| match &item.content {
                        ItemContent::Image {
                            reference: Some(reference),
                            ..
                        } => Some(reference.clone()),
                        _ => None,
                    });
                if let Some(reference) = stored {
                    return self.open_image_externally(images::External::Stored {
                        reference,
                        remote: crate::device::is_remote(),
                    });
                }
            }
            Action::OpenAttachedFile(target, row) => {
                let path = self
                    .chat_runtime(target)
                    .and_then(|runtime| runtime.action_item(&row))
                    .and_then(|item| item.content.attached_file())
                    .map(PathBuf::from);
                if let Some(path) = path {
                    return self.open_in_system(path);
                }
            }
            Action::OpenImage(..)
            | Action::FocusImage(_)
            | Action::CloseImage(_)
            | Action::EscapeImageDialog
            | Action::ImageNext(..)
            | Action::ViewerLoaded(..)
            | Action::ResumeImageViewer(..)
            | Action::ImageFit(_)
            | Action::ImageZoom(..)
            | Action::ImageZoomed(..)
            | Action::ImageExternal(_) => {
                return self.image_viewer_action(&action).unwrap_or_else(Task::none);
            }
            Action::Image(image, command) => return self.image_command(image, command),
            // A superseded copy reports nothing, not even its failure.
            Action::ImageCopied(intent, _) if !intent.is_current() => {}
            Action::ImageCopied(intent, result) => match result {
                Ok(Some(png)) => {
                    self.status = Some(TransientNotice::success("Copied image"));
                    return intent.write_data(png);
                }
                Ok(None) => {}
                Err(error) => {
                    self.status = Some(
                        TransientNotice::error("Could not copy the image").with_details(error),
                    );
                }
            },
            Action::DismissRestoredWaiting(target) => {
                if let Some(runtime) = self.chat_runtime_mut(target) {
                    runtime.restored_waiting = None;
                }
            }
            Action::DismissComposerNote(target) => {
                if let Some(runtime) = self.chat_runtime_mut(target) {
                    runtime.dismiss_composer_note();
                }
            }
            Action::SideQuestionSent(target, id, result) => {
                return self.side_question_sent(target, id, result);
            }
            Action::SideQuestionExpired(target, id) => self.side_question_expired(target, &id),
            Action::DismissSideQuestion(target) => return self.dismiss_side_question(target),
            Action::CopySideAnswer(target) => return self.copy_side_answer(target),
            Action::MoveDraftOffMissingProvider(target) => {
                if matches!(self.cards.get(&target.card),
                    Some(CardRuntime::Chat(runtime)) if runtime.target == target)
                {
                    return self.move_draft_off_missing_provider(target.card);
                }
            }
            Action::CopyQueued(target, source) => {
                if self
                    .card_state(target.card)
                    .is_none_or(|state| !state.existence.is_open())
                {
                    return Task::none();
                }
                let Some(runtime) = self.chat_runtime_mut(target) else {
                    return Task::none();
                };
                let text: Option<Arc<str>> = match source {
                    QueueCopy::Initial(source) => runtime
                        .local_prompt_by_source(&source)
                        .map(|prompt| Arc::from(prompt.text())),
                    QueueCopy::Provider(source, id) => {
                        let current = runtime
                            .provider_queue
                            .borrow_mut()
                            .get(&runtime.snapshot, &id);
                        if current
                            .as_ref()
                            .is_none_or(|current| source.as_ptr() != Arc::as_ptr(current))
                        {
                            return Task::none();
                        }
                        current.map(|current| Arc::from(current.source.text()))
                    }
                    QueueCopy::Local(id) => runtime
                        .followups
                        .iter()
                        .find(|message| message.id == id)
                        .map(|message| Arc::from(message.text.as_str())),
                };
                let Some(text) = text else {
                    return Task::none();
                };
                self.status = Some(TransientNotice::success("Copied queued message"));
                return text_copy::write_shared_literal(text);
            }
            Action::CopySharedCode(target, text) => {
                if self.chat_runtime_mut(target).is_none()
                    || self
                        .card_state(target.card)
                        .is_none_or(|state| !state.existence.is_open())
                {
                    return Task::none();
                }
                self.status = Some(TransientNotice::success("Copied code block"));
                return text_copy::write_shared_literal(text);
            }
            Action::CopyLiteral(text) => {
                text_copy::invalidate();
                self.status = Some(TransientNotice::success("Copied code block"));
                return iced::clipboard::write(text).map(cosmic::Action::App);
            }
            Action::Tick => {}
            Action::SchedulesDue => {
                let now = chat::now_ms().unwrap_or_default();
                if self
                    .channel_ui
                    .schedules_change_at()
                    .is_some_and(|at| at <= now)
                {
                    self.refresh_sidebar_channels();
                }
            }
            Action::RelabelTimes => {
                let calendar = crate::ui_controls::Calendar::now();
                if let Some(source) = self.sidebar_model.source_control.as_mut() {
                    source.relabel_history(&calendar);
                }
                for card in self.cards.values_mut() {
                    if let CardRuntime::Chat(runtime) = card
                        && runtime.visible.load(Ordering::Relaxed)
                    {
                        runtime.relabel_times(&calendar);
                    }
                }
            }
            Action::DropHover(target, hovering) => self.set_chat_drop_hover(target, hovering),
            Action::ClearCopied(target, at) => {
                if let Some(runtime) = self.chat_runtime_mut(target)
                    && runtime
                        .copy_feedback
                        .as_ref()
                        .is_some_and(|feedback| feedback.at == at)
                {
                    runtime.copy_feedback = None;
                }
            }
            Action::Latest(target) => {
                let Some(runtime) = self.chat_runtime_mut(target) else {
                    return Task::none();
                };
                runtime.find_navigation.cancel();
                if runtime.selected_subagent.is_none() {
                    runtime.deferred_hold = false;
                    runtime.scroll_memory.cancel_landing();
                    runtime.sought = None;
                    runtime.deferred_page = None;
                    if !runtime.commands.is_idle() {
                        runtime
                            .scroll_memory
                            .request_edge(None, scroll::Edge::Latest);
                        if !runtime
                            .commands
                            .iter()
                            .any(|pending| pending.page == Some(view::Page::Latest))
                        {
                            runtime.deferred_page = Some(HistoryNavigation::Latest);
                        }
                        return Task::none();
                    }
                    // The ACK can settle before newest history arrives. A
                    // repeated explicit Latest still supersedes later Home,
                    // while reusing the already accepted provider request.
                    if runtime
                        .page_request
                        .is_some_and(|(page, _)| page == view::Page::Latest)
                    {
                        runtime
                            .scroll_memory
                            .request_edge(None, scroll::Edge::Latest);
                    }
                    if runtime.needs_latest_history() {
                        return self.chat_send(target, Command::Refresh, false);
                    }
                    runtime.unseen_activity = false;
                }
                runtime
                    .scroll_memory
                    .request_edge(runtime.selected_subagent.as_deref(), scroll::Edge::Latest);
                return scroll::snap_to_edge(
                    target,
                    scroll::Edge::Latest,
                    runtime.find_navigation.guard(),
                    runtime.find_navigation.document_epoch(),
                )
                .map(cosmic::Action::App);
            }
            action @ (Action::Attach(..) | Action::Attached(..) | Action::Dropped(..)) => {
                return self.handle_attachment_action(action);
            }
            Action::RemoveAttachment(target, index, removal) => {
                let Some(runtime) = self.chat_runtime_mut(target) else {
                    return Task::none();
                };
                if !runtime.remove_attachment(index) {
                    return Task::none();
                }
                // A key pressed in the tray keeps the keyboard there, on the
                // tile that took the removed one's place. The × returns it to
                // the message, where the next key edits text and Ctrl+Z can
                // take the removal back; so does a tray left empty.
                // An image the text names stands in it as a chip, so the
                // keyboard goes to that chip rather than to a tray tile.
                let len = runtime.attachments.len();
                let id = match removal {
                    Removal::Key if len > 0 => {
                        let next = &runtime.attachments[index.min(len - 1)];
                        match (runtime.inline_occurrences(next), &next.reference) {
                            (Some(_), Some(reference)) => {
                                view::inline_chip_id(target.card, reference.number, 0)
                            }
                            _ => view::attachment_tile_id(target.card, index.min(len - 1)),
                        }
                    }
                    _ => card_control_id(target.card, "chat-composer"),
                };
                return iced::widget::operation::focus(id).map(cosmic::Action::App);
            }
            Action::ComposerCopied(target) => {
                if let Some(runtime) = self.chat_runtime_mut(target) {
                    let copied = runtime
                        .composer
                        .selection()
                        .and_then(|text| draft_images::Copied::of(text, &runtime.attachments));
                    self.chat_ui.copied_images = copied;
                }
            }
            Action::ComposerUndo(target, redo) => {
                if let Some(runtime) = self.chat_runtime_mut(target) {
                    runtime.dismiss_suggestion();
                    // As with any edit, a step makes a new draft, which a
                    // refusal of the one before no longer answers.
                    runtime.undo_composer(redo);
                }
            }
            Action::OpenAttachment(target, index) => {
                let Some(runtime) = self.chat_runtime_mut(target) else {
                    return Task::none();
                };
                let Some(attachment) = runtime
                    .attachments
                    .get(index)
                    .filter(|attachment| view::is_image_attachment(attachment))
                    .cloned()
                else {
                    return Task::none();
                };
                let request = uuid::Uuid::new_v4();
                runtime.opening_attachment = Some((request, attachment.clone()));
                return cosmic::task::future(async move {
                    let loaded =
                        images::worker(move || images::attachment_preview(&attachment)).await;
                    Message::ChatUi(Action::AttachmentOpened(target, request, loaded))
                });
            }
            Action::AttachmentOpened(target, request, loaded) => {
                // Read while the pane was the primary's; moving away put
                // the request away, and nothing opens over a pane elsewhere.
                if self.card_elsewhere(target.card) {
                    return Task::none();
                }
                let Some(runtime) = self.chat_runtime_mut(target) else {
                    return Task::none();
                };
                let Some((_, attachment)) = runtime
                    .opening_attachment
                    .take_if(|(active, _)| *active == request)
                else {
                    return Task::none();
                };
                if !runtime.attachments.contains(&attachment) {
                    return Task::none();
                }
                match loaded {
                    images::Loaded::Ready(handle) => {
                        // Over the pane's transcript, as its own images open,
                        // so the composer stays usable while it shows.
                        runtime.show_image(images::Gallery::attachment(
                            runtime.selected_subagent.clone(),
                            attachment,
                            handle,
                        ));
                        return self.focus_image_viewer(target);
                    }
                    images::Loaded::Failed(error) => runtime.error = Some(error),
                    images::Loaded::Unavailable => {
                        runtime.note_attempt(format!(
                            "{} can't be shown: it is unsupported, damaged or too large to preview.",
                            attachment.label()
                        ));
                    }
                    images::Loaded::Deferred(_) => {
                        runtime.note_attempt(
                            "Image preview capacity is full. Close other image previews and try again.",
                        );
                    }
                }
            }
            Action::Model(target, id) => {
                let Some(runtime) = self.chat_runtime_mut(target) else {
                    return Task::none();
                };
                if runtime.is_draft() {
                    let provider = runtime.session.launch.provider;
                    return self.choose_draft_model(target, provider, Some(id));
                }
                // Choosing is what the search was opened for, so the popup
                // closes on the answer rather than waiting to be dismissed.
                runtime.model_picker = None;
                let Some(model) = runtime.snapshot.models.iter().find(|model| model.id == id)
                else {
                    runtime
                        .note_attempt("That model is no longer available. Choose a model again.");
                    return Task::none();
                };
                let reasoning = runtime
                    .chosen_model()
                    .reasoning
                    .map(str::to_owned)
                    .filter(|reasoning| model.reasoning.contains(reasoning));
                if runtime.snapshot.selected_model.as_deref() != Some(id.as_str()) {
                    // The composer's note, such as an attachment refusal,
                    // answered the previous model's rules.
                    runtime.drop_attempt_note();
                }
                let command = Command::SetModel {
                    model: id,
                    reasoning,
                };
                return self.send_chat_choice(target, command);
            }
            Action::Reasoning(target, model_id, reasoning) => {
                let Some(runtime) = self.chat_runtime_mut(target) else {
                    return Task::none();
                };
                // The effort is a setting beside the model list, as fast mode
                // is, so the picker stays open showing the level now chosen.
                let Some(model) = runtime
                    .chosen_model()
                    .model(&runtime.snapshot)
                    .filter(|model| model.id == model_id)
                else {
                    runtime.model_picker = None;
                    runtime.note_attempt(
                        "The selected model has changed. Choose its reasoning effort again.",
                    );
                    return Task::none();
                };
                if reasoning
                    .as_ref()
                    .is_some_and(|effort| !model.reasoning.contains(effort))
                {
                    runtime.model_picker = None;
                    runtime.note_attempt(
                        "That reasoning effort is no longer available for this model.",
                    );
                    return Task::none();
                }
                let model = model.id.clone();
                let provider = runtime.session.launch.provider;
                // A pressed segment took the keyboard; it goes back to the
                // search, which is where the open picker keeps it.
                let refocus = if runtime.model_picker.is_some() {
                    widget::text_input::focus(card_control_id(target.card, "chat-model-search"))
                        .map(cosmic::Action::App)
                } else {
                    Task::none()
                };
                if runtime.is_draft() {
                    if let Some(refusal) = runtime.draft_choice_refusal("the model") {
                        runtime.model_picker = None;
                        runtime.note_attempt(refusal);
                        return Task::none();
                    }
                    runtime.draft_model_chosen = true;
                    let snapshot = Arc::make_mut(&mut runtime.snapshot);
                    snapshot.selected_model = Some(model.clone());
                    snapshot.reasoning = reasoning.clone();
                    draft_choice::set(
                        &mut runtime.session,
                        &(Some(model.clone()), reasoning.clone()),
                    );
                    let session = runtime.session.clone();
                    let remember = self.remember_chat_model(provider, Some(model), reasoning);
                    self.replace_chat_conversation(target.card, session);
                    return Task::batch([self.save_snapshot_soon(), remember, refocus]);
                }
                let command = Command::SetModel { model, reasoning };
                if let Some(refusal) = self.chat_choice_refusal(target, &command) {
                    if let Some(runtime) = self.chat_runtime_mut(target) {
                        runtime.model_picker = None;
                        runtime.note_attempt(refusal);
                    }
                    return Task::none();
                }
                let sent = if self
                    .chat_runtime(target)
                    .is_some_and(Runtime::can_send_after_idle_resume)
                {
                    self.wake_parked_chat(target, IdleResumeAction::Command(command))
                } else {
                    self.chat_send(target, command, false)
                };
                return Task::batch([sent, refocus]);
            }
            Action::PermissionMode(target, mode) => {
                let Some(runtime) = self.chat_runtime_mut(target) else {
                    return Task::none();
                };
                // Closed whether or not the choice is taken, so a refusal's
                // note shows. Only the mode menu chooses where new
                // conversations start: the `+` menu's plan row enters plan
                // mode or returns to the mode it replaced, no new choice.
                let chosen = std::mem::take(&mut runtime.permission_picker);
                runtime.composer_actions = false;
                if !runtime
                    .snapshot
                    .capabilities
                    .permission_modes
                    .contains(&mode)
                {
                    let provider = runtime.session.launch.provider.label();
                    runtime.note_attempt(format!(
                        "{provider} doesn't offer that permission mode here."
                    ));
                    return Task::none();
                }
                let draft = runtime.is_draft();
                let refusal = if draft {
                    runtime.draft_choice_refusal("its permissions")
                } else {
                    self.chat_choice_refusal(
                        target,
                        &Command::SetPermissionMode { mode: mode.clone() },
                    )
                };
                let Some(runtime) = self.chat_runtime_mut(target) else {
                    return Task::none();
                };
                if let Some(refusal) = refusal {
                    runtime.note_attempt(refusal);
                    return Task::none();
                }
                // Leaving plan mode from the `+` menu returns to the mode it
                // replaced, whichever control entered it.
                if mode == PLAN_MODE
                    && let Some(current) = runtime
                        .chosen_permission_mode()
                        .filter(|current| *current != PLAN_MODE)
                        .map(str::to_owned)
                {
                    runtime.mode_before_plan = Some(current);
                }
                if draft {
                    let provider = runtime.session.launch.provider;
                    let before = runtime.session.launch.recipe.clone();
                    let remembered_inherited = runtime.inherits_remembered_draft_permission();
                    runtime
                        .session
                        .launch
                        .recipe
                        .environment
                        .remove(REMEMBERED_DRAFT_PERMISSION);
                    set_draft_permission_mode(&mut runtime.session.launch.recipe, provider, &mode);
                    if runtime.session.launch.recipe != before {
                        if provider == Provider::Antigravity || remembered_inherited {
                            runtime.cancel_deferred_send();
                        }
                        // A different launch recipe was never refused.
                        runtime.release_start_block();
                    }
                    runtime.draft_permission.select(
                        provider,
                        &runtime.session.launch.recipe,
                        Some(mode.clone()),
                    );
                    Arc::make_mut(&mut runtime.snapshot).permission_mode = Some(mode.clone());
                    let session = runtime.session.clone();
                    self.replace_chat_conversation(target.card, session);
                    let remember = if chosen {
                        self.remember_chat_permission_mode(provider, &mode)
                    } else {
                        Task::none()
                    };
                    // Skills found for the earlier launch are not accepted for
                    // this one, so a discovery under way would be dropped.
                    return Task::batch([self.load_draft_details(target), remember]);
                }
                if runtime.can_send_after_idle_resume() {
                    return self.wake_parked_chat(
                        target,
                        IdleResumeAction::PermissionMode {
                            mode,
                            remember: chosen,
                        },
                    );
                }
                // A running conversation's choice is remembered once it takes
                // it, as a mode its account refuses is no place to start.
                runtime.mode_to_remember = chosen.then(|| mode.clone());
                return self.chat_send(target, Command::SetPermissionMode { mode }, false);
            }
            Action::Field(target, request, field, value) => {
                if let Some(runtime) = self.chat_runtime_mut(target)
                    && let Some(schema) = runtime
                        .snapshot
                        .requests
                        .iter()
                        .find(|candidate| candidate.id == request)
                        .and_then(|request| {
                            request
                                .fields
                                .iter()
                                .find(|candidate| candidate.id == field)
                        })
                {
                    let values = runtime.answers.entry((request, field)).or_default();
                    if schema.multiple {
                        values.retain(|selected| {
                            schema.choices.iter().any(|choice| &choice.id == selected)
                        });
                    } else {
                        values.clear();
                    }
                    if !value.is_empty() {
                        values.push(value);
                    }
                }
            }
            Action::PlanFeedback(target, request, field, edit) => {
                if let Some(runtime) = self.chat_runtime_mut(target)
                    && let Some(plan) = runtime.plans.get_mut(&request)
                {
                    let edits = edit.is_edit();
                    plan.feedback.perform(edit);
                    if edits {
                        let text = plan.feedback.text();
                        let values = runtime.answers.entry((request, field)).or_default();
                        values.clear();
                        if !text.trim().is_empty() {
                            values.push(text.trim_end().to_owned());
                        }
                    }
                }
            }
            Action::Choice(target, request, field, value) => {
                if let Some(runtime) = self.chat_runtime_mut(target)
                    && let Some(schema) = runtime
                        .snapshot
                        .requests
                        .iter()
                        .find(|candidate| candidate.id == request)
                        .and_then(|request| {
                            request
                                .fields
                                .iter()
                                .find(|candidate| candidate.id == field)
                        })
                    && schema.choices.iter().any(|choice| choice.id == value)
                {
                    let values = runtime.answers.entry((request, field)).or_default();
                    if schema.multiple {
                        if let Some(index) = values.iter().position(|selected| selected == &value) {
                            values.remove(index);
                        } else {
                            values.push(value);
                        }
                    } else if schema.choices_only && values.as_slice() == [value.as_str()] {
                        // With no box to empty, choosing the answer again is
                        // how the reader takes it back.
                        values.clear();
                    } else {
                        *values = vec![value];
                    }
                }
            }
            Action::Answer(target, request_id, action) => {
                let Some(runtime) = self.chat_runtime_mut(target) else {
                    return Task::none();
                };
                let Some(request) = runtime
                    .snapshot
                    .requests
                    .iter()
                    .find(|request| request.id == request_id)
                else {
                    return Task::none();
                };
                let answers = request
                    .fields
                    .iter()
                    .map(|field| chat::Answer {
                        field: field.id.clone(),
                        values: runtime
                            .answers
                            .get(&(request_id.clone(), field.id.clone()))
                            .cloned()
                            .unwrap_or_default(),
                    })
                    .collect();
                return self.chat_send(
                    target,
                    Command::Answer {
                        request_id,
                        action,
                        answers,
                    },
                    false,
                );
            }
            Action::PromptAnswering(target, enabled) => {
                let Some(runtime) = self.chat_runtime(target) else {
                    return Task::none();
                };
                let session = runtime.session.id;
                return self.update_prompt_answering(crate::prompt_answering_ui::Action::Session {
                    session,
                    enabled,
                });
            }
            Action::AcceptSuggestion(target, suggestion) => {
                if let Some(runtime) = self.chat_runtime_mut(target) {
                    runtime.accept_suggestion(&suggestion);
                }
                return Task::none();
            }
            Action::CheckAndContinue(target) => {
                let Some(runtime) = self.chat_runtime_mut(target) else {
                    return Task::none();
                };
                // Offered only into an empty composer, for a turn still
                // without an outcome: a draft written since is the reader's,
                // and a turn begun since has made the question moot.
                if !runtime.composer_is_untouched()
                    || runtime.finished_outcome() != view::TurnOutcome::Unknown
                {
                    return Task::none();
                }
                runtime.replace_edited_draft(text_editor::Content::with_text(
                    chat::CHECK_AND_CONTINUE,
                ));
                // Sent as the reader's own message would be, so it is routed,
                // queued or refused the same way, and a refusal leaves it in
                // the composer to send.
                return self.handle_chat_ui_inner(Action::Submit(target, PromptMode::Send));
            }
            Action::Complete(target, choice, otherwise) => {
                let Some(runtime) = self.chat_runtime_mut(target) else {
                    return Task::none();
                };
                match runtime.complete(&choice, otherwise.is_some()) {
                    completion::ChoiceResult::Stale => return Task::none(),
                    completion::ChoiceResult::AlreadySpelled => {
                        return otherwise.map_or_else(Task::none, |otherwise| {
                            self.handle_chat_ui_inner(*otherwise)
                        });
                    }
                    completion::ChoiceResult::Applied => {}
                }
                // A row chosen with the pointer took the keyboard from the
                // draft, and the reader is mid-sentence.
                return iced::widget::operation::focus(card_control_id(
                    target.card,
                    "chat-composer",
                ))
                .map(cosmic::Action::App);
            }
            Action::CompletionMove(target, down) => {
                let Some(runtime) = self.chat_runtime_mut(target) else {
                    return Task::none();
                };
                let Some(count) = runtime.completion().map(|(_, rows)| rows.len()) else {
                    return Task::none();
                };
                let (row, viewport, inset) = view::completion_extent(count);
                if let Some(offset) = runtime.completion.step(down, count, row, viewport, inset) {
                    return view::completion_scroll(target, offset);
                }
            }
            Action::CompletionDismiss(target) => {
                if let Some(runtime) = self.chat_runtime_mut(target) {
                    runtime.completion.dismissed = runtime
                        .completion_token()
                        .map(|token| (token.line, token.start));
                }
            }
            Action::HandoffFinished(target, result) => {
                let result = result.map(|terminal| *terminal);
                let Some(Phase::Returning {
                    local: None,
                    close_requested: close,
                    ..
                }) = self.chat_ui.finish(target, |phase| {
                    matches!(phase, Phase::Returning { local: None, .. })
                })
                else {
                    return Task::none();
                };
                let Some(source) = self
                    .chat_runtime_mut(target)
                    .map(|runtime| runtime.return_session())
                else {
                    return Task::none();
                };
                if !self.card_state(target.card).is_some_and(|card| {
                    card.existence.is_open()
                        && match &card.kind {
                            CardKind::Chat(saved) => {
                                saved == &source || background_close::only_confirms(saved, &source)
                            }
                            CardKind::Terminal(saved) => result.as_ref().is_ok_and(|terminal| {
                                terminal.id == saved.id
                                    && terminal.launch == saved.launch
                                    && terminal.continuity.live_proof()
                                        == saved.continuity.live_proof()
                            }),
                            _ => false,
                        }
                }) {
                    return Task::none();
                }
                // A close asked for during the return runs on whatever the
                // card turned out to be: the terminal it returned to, or the
                // chat that is still there when the return failed.
                let terminal = match result {
                    Ok(terminal) => terminal,
                    Err(failure) => {
                        if failure.recovery == chat::Recovery::TerminalHandoffSourceClosed
                            && let Some(runtime) = self.chat_runtime_mut(target)
                        {
                            runtime.refresh_session();
                            runtime.terminal_handoff_stopped = true;
                        }
                        let report = self.report_return_failed(target.card, failure.message);
                        self.reread_chat_activity(target);
                        return if close {
                            self.begin_chat_close(target.card)
                        } else {
                            report
                        };
                    }
                };
                self.resolve_notice(NoticeKey::ChatReturn(target.card));
                let Some(runtime) = self.chat_runtime_mut(target) else {
                    return Task::none();
                };
                if let Some(reason) = runtime.handoff_blocker()
                    && !close
                {
                    self.status = Some(TransientNotice::error(reason));
                    return Task::none();
                }
                let Some(snapshot) = runtime.handle().map(|handle| handle.snapshot()) else {
                    return Task::none();
                };
                runtime.session.launch.session_id = snapshot.session_id.clone();
                let preserve =
                    runtime.session.launch.provider == Provider::Codex && !snapshot.exited;
                if preserve {
                    runtime.session.terminal = Some(Box::new(terminal.clone()));
                }
                let session = runtime.session.clone();
                if preserve {
                    // Save the confirmed thread and console for local conversion.
                    // The daemon publishes the managed pane's final surface.
                    if self.install_chat_session(target.card, session).is_some() {
                        let _ = self.save_workspace_with_view_publication(|_| {});
                    }
                } else {
                    self.commit_chat_session(target.card, session);
                }
                let kept = self.keep_chat_on_terminal_return(target.card, terminal.id, None);
                if !preserve {
                    self.stash_unsent_chat(target.card);
                }
                if preserve
                    && let Some(CardRuntime::Chat(mut runtime)) = self.cards.remove(&target.card)
                {
                    runtime.deferred_hold = false;
                    // Nothing follows a parked conversation back.
                    runtime.set_rejoin(reattach::Rejoin::Left);
                    runtime.show(false);
                    runtime.parked_queue = snapshot
                        .queued_messages
                        .iter()
                        .map(|message| message.id.clone())
                        .collect();
                    self.chat_ui.parked.insert(target.card, runtime);
                    self.trim_warm_chats();
                }
                // Enqueue the returned live proof checkpoint. The host retains
                // the transition receipt independently of this UI attachment.
                let task = self.finish_chat_terminal_handoff(target.card, terminal);
                self.chat_forget(target.card);
                if kept && !close {
                    self.report_notice(TransientNotice::success(
                        "Unsent chat work kept. Switch back to chat or use Resume conversation after closing the terminal.",
                    ));
                }
                return if close {
                    // Called rather than sent: a message could be dropped by a
                    // modal opened meanwhile, losing the close the user asked for.
                    // A chat parked behind its CLI closes first, exactly as a
                    // close of that card does, and the CLI's close follows it.
                    let close = if self.chat_has_parked_runtime(target.card) {
                        self.begin_chat_close(target.card)
                    } else {
                        self.continue_card_close(target.card, false)
                    };
                    Task::batch([task, close])
                } else {
                    task
                };
            }
            Action::HeldCloseFinished(target, session, result) => {
                let session = *session;
                if self
                    .chat_ui
                    .finish(target, |phase| {
                        matches!(phase, Phase::Closing { restart: None, .. })
                    })
                    .is_none()
                {
                    return Task::none();
                }
                // The provider may confirm the conversation's identity while
                // it closes; the close still answers for it (#1923).
                let Some(current) = self
                    .chat_return_session(target.card)
                    .filter(|current| background_close::only_confirms(&session, current))
                else {
                    return Task::none();
                };
                if let Err(error) = result {
                    return self.refuse_chat_close(target.card, current, error);
                }
                self.chat_ui.close_refused.remove(&current.id);
                let removed = self.remove_chat_card(target.card, None);
                if removed.is_some() {
                    self.install_closing_identity(target.card, &current);
                }
                return removed.unwrap_or_else(Task::none);
            }
            Action::AskCloseHolders(target, session) => {
                let session = *session;
                return self.ask_close_holders(target, session);
            }
            Action::CloseHolders(target, session, result) => {
                let session = *session;
                return self.show_close_holders(target, session, result);
            }
            Action::EndCloseHolders(target) => return self.end_close_holders(target),
            Action::CloseHoldersEnded(target, session, result) => {
                let session = *session;
                return self.close_holders_ended(target, session, result);
            }
            Action::DismissCloseRefusal(target) => return self.dismiss_close_refusal(target),
            Action::ReopenRefusedClose(session) => return self.reopen_refused_close(session),
            Action::RetryParkedStop(target, generation) => {
                return self.retry_parked_stop(target, generation);
            }
            Action::KeepRunningParkedStop(session) => {
                return self.keep_running_parked_stop(session);
            }
            Action::DismissParkedStop(session) => {
                self.dismiss_parked_stop(session);
                return Task::none();
            }
            Action::DismissCloseFailure(session) => {
                self.dismiss_close_failure(session);
                return Task::none();
            }
            Action::CloseFinished(target, result) => {
                if let Some(session) = self.chat_ui.abandoned.remove(&target) {
                    // A restart's close whose card has since been closed. It
                    // was already the retirement; only a failure leaves
                    // something for the inventory to settle.
                    return match result {
                        Ok(()) => Task::none(),
                        Err(_) => self.retire_chat(target.card, None, Some(session)),
                    };
                }
                if self.chat_runtime_mut(target).is_none() {
                    return Task::none();
                }
                if self
                    .chat_ui
                    .finish(target, |phase| {
                        matches!(phase, Phase::Closing { restart: None, .. })
                    })
                    .is_none()
                {
                    return Task::none();
                }
                // A parked chat's actor is closed or unreachable, and its
                // terminal owns the card. Preserve the unsent chat even if
                // the terminal's own close is refused.
                self.keep_unsent_on_close(target.card);
                self.chat_ui.parked.remove(&target.card);
                self.persist();
                self.observe_agent_activity_for_card(target.card, None);
                if let Err(error) = result {
                    self.status = Some(TransientNotice::warning(format!(
                        "The chat could not be confirmed stopped: {error}"
                    )));
                }
                return self.continue_card_close(target.card, false);
            }
            Action::HistoryViewportChanged(target) => {
                if self
                    .chat_runtime(target)
                    .is_some_and(Runtime::awaits_history_viewport)
                {
                    return self.resume_history_navigation(target);
                }
            }
            Action::Scrolled(target, subagent, scroll, direction) => {
                let Some(runtime) = self.chat_runtime_mut(target) else {
                    return Task::none();
                };
                if runtime.selected_subagent != subagent {
                    return Task::none();
                }
                if let Some(id) = subagent {
                    if direction.is_some() {
                        runtime.find_navigation.cancel();
                    }
                    runtime.subagent_scroll.insert(id, scroll);
                    return Task::none();
                }
                let current_layout = scroll.history_layout() == Some(runtime.history_layout());
                let hold_requested = !runtime.window_held
                    && runtime.visible.load(Ordering::Relaxed)
                    && direction.is_some()
                    && !scroll.at_bottom()
                    && !runtime.snapshot.has_later
                    && !runtime.disconnected;
                if direction.is_some() {
                    runtime.find_navigation.cancel();
                }
                if !current_layout {
                    // An old or provisional report can leave the live end.
                    // Its pixels cannot decide where to seek or fetch next,
                    // so keep the gesture for the settled layout to place.
                    if hold_requested {
                        runtime.defer_history_hold();
                    }
                    // A page already on its way answers the gesture.
                    let paging = runtime
                        .commands
                        .iter()
                        .any(|pending| pending.page.is_some());
                    let page = match direction {
                        _ if paging => None,
                        Some(view::Page::Earlier)
                            if runtime.snapshot.has_earlier
                                && runtime
                                    .deferred_page
                                    .is_none_or(|page| page == HistoryNavigation::EarlierEdge) =>
                        {
                            Some(HistoryNavigation::EarlierEdge)
                        }
                        Some(view::Page::Newer)
                            if runtime.snapshot.has_later && runtime.deferred_page.is_none() =>
                        {
                            Some(HistoryNavigation::NewerEdge)
                        }
                        _ => None,
                    };
                    if page.is_some() {
                        runtime.deferred_page = page;
                    }
                    if hold_requested || page.is_some() {
                        return self.resume_history_navigation(target);
                    }
                    return Task::none();
                }
                runtime.scroll = scroll;
                if scroll.at_bottom() {
                    runtime.deferred_hold = false;
                    if !runtime.snapshot.has_later {
                        runtime.unseen_activity = false;
                    }
                }
                let sought = runtime.history_index(scroll);
                if sought.is_none() {
                    // Reports queue behind the moves that make them, so one
                    // from a moment ago in unloaded history can have asked
                    // to land after the reader came back. The rows they see
                    // now place them when the window arrives.
                    runtime.scroll_memory.cancel_landing();
                    runtime.sought = None;
                    if matches!(
                        runtime.deferred_page,
                        Some(HistoryNavigation::Seek | HistoryNavigation::ContinueSeek)
                    ) {
                        runtime.deferred_page = None;
                    }
                }
                // A track click, a drag of the thumb or a fast fling can take
                // the reader past what is loaded. A page from the window's
                // edge would not reach them, so the window moves to them.
                if let Some(sought) = sought {
                    runtime.earlier_asked = None;
                    runtime.later_asked = None;
                    return self.follow_into_history(target, sought);
                }
                // The window holding the newest items follows them, each one
                // that arrives pushing the oldest out. A reader who moves
                // off its end holds it where it is, so that a turn going on
                // meanwhile does not push what they are reading out into the
                // space standing for unloaded history, where nothing asks
                // for it back while they hold still. Coming back to the end
                // follows the turn again, as End does, once whatever is
                // pending lets it.
                if runtime.window_held && scroll.at_bottom() && !runtime.snapshot.has_later {
                    return self.handle_chat_action(Action::Latest(target));
                }
                let mut hold = Task::none();
                if hold_requested {
                    runtime.defer_history_hold();
                    if runtime.commands.is_idle() && runtime.queued.is_none() {
                        runtime.deferred_hold = false;
                        if let Some(index) = runtime.live_window_end() {
                            hold = self.chat_send(target, Command::Seek { index }, false);
                        }
                    }
                }
                let Some(runtime) = self.chat_runtime_mut(target) else {
                    return hold;
                };
                // Pages are fetched ahead of the reader, within a couple of
                // screens of a loaded edge rather than at it.
                let (at_top, at_bottom) = (scroll.prefetch_earlier(), scroll.prefetch_later());
                // Leaving that reach is what arms the page at it, so a reader
                // who scrolls away and comes back asks again, while one who
                // stays put asks once.
                if !at_top || direction == Some(view::Page::Newer) {
                    if runtime.deferred_page == Some(HistoryNavigation::EarlierEdge) {
                        runtime.deferred_page = None;
                    }
                    runtime.earlier_asked = None;
                }
                if !at_bottom || direction == Some(view::Page::Earlier) {
                    if runtime.deferred_page == Some(HistoryNavigation::NewerEdge) {
                        runtime.deferred_page = None;
                    }
                    runtime.later_asked = None;
                }
                let height = Some(scroll.content());
                // A byte-bounded page can contain only collapsed tool output.
                // It fits at both edges, so the gesture chooses the next page;
                // layout and provider updates never start another fetch.
                if direction == Some(view::Page::Earlier)
                    && at_top
                    && runtime.snapshot.has_earlier
                    && runtime.earlier_asked != height
                {
                    if !runtime.commands.is_idle() {
                        if runtime
                            .commands
                            .iter()
                            .any(|pending| pending.page.is_none())
                            && runtime
                                .deferred_page
                                .is_none_or(|page| page == HistoryNavigation::EarlierEdge)
                        {
                            runtime.deferred_page = Some(HistoryNavigation::EarlierEdge);
                        }
                        return hold;
                    }
                    // This gesture answers one a stale layout deferred.
                    if runtime.deferred_page == Some(HistoryNavigation::EarlierEdge) {
                        runtime.deferred_page = None;
                    }
                    return self.chat_send(target, Command::LoadEarlier, false);
                }
                if direction == Some(view::Page::Newer)
                    && at_bottom
                    && runtime.snapshot.has_later
                    && runtime.later_asked != height
                {
                    if !runtime.commands.is_idle() {
                        if runtime.deferred_page.is_none() {
                            runtime.deferred_page = Some(HistoryNavigation::NewerEdge);
                        }
                        return hold;
                    }
                    if runtime.deferred_page == Some(HistoryNavigation::NewerEdge) {
                        runtime.deferred_page = None;
                    }
                    return self.chat_send(target, Command::LoadLater, false);
                }
                if runtime.awaits_history_viewport() {
                    return Task::batch([hold, self.resume_history_navigation(target)]);
                }
                return hold;
            }
            Action::ModelPicker(target, open) => {
                let Some(runtime) = self.chat_runtime_mut(target) else {
                    return Task::none();
                };
                runtime.close_footer_menus();
                runtime.picker_keyboard = false;
                runtime.picker_opener = None;
                // A reopened search starts empty: the query a reader typed
                // last time is not the model they are looking for now.
                runtime.model_picker = open.then(ModelPicker::default);
                runtime.close_account_picker();
                runtime.permission_picker = false;
                if open {
                    // The field takes focus with the popup, so opening the
                    // picker and naming a model are one gesture.
                    return widget::text_input::focus(card_control_id(
                        target.card,
                        "chat-model-search",
                    ))
                    .map(cosmic::Action::App);
                }
            }
            Action::ModelQuery(target, query) => {
                if let Some(runtime) = self.chat_runtime_mut(target)
                    && let Some(picker) = runtime.model_picker.as_mut()
                {
                    picker.query = query;
                    // A new search's best match is at the top of the list.
                    return model_list_to_top(target);
                }
            }
            Action::ModelRail(target, provider) => {
                let Some(picker) = self
                    .chat_runtime_mut(target)
                    .and_then(|runtime| runtime.model_picker.as_mut())
                else {
                    return Task::none();
                };
                // A provider picked on the rail is browsed, so a search that
                // spanned every provider gives way to its list.
                picker.query.clear();
                picker.provider = Some(provider);
                // The keyboard stays with the search, so naming a model
                // still follows picking whose models to list, and the list
                // starts at the top of that provider's models.
                return Task::batch([
                    widget::text_input::focus(card_control_id(target.card, "chat-model-search"))
                        .map(cosmic::Action::App),
                    model_list_to_top(target),
                ]);
            }
        }
        Task::none()
    }
}

/// Scrolls the open model picker's list back to its first row.
fn model_list_to_top(target: Target) -> Task<Message> {
    iced::widget::operation::snap_to(
        card_control_id(target.card, view::MODEL_LIST),
        iced::widget::scrollable::RelativeOffset::START,
    )
    .map(cosmic::Action::App)
}

/// The permission mode draft `card` shows in its footer, and the launch its
/// first message would start.
#[cfg(test)]
pub(super) fn draft_launch_for_test(
    app: &Cagents,
    card: CardId,
) -> (Option<String>, chat::Session) {
    let Some(CardRuntime::Chat(runtime)) = app.cards.get(&card) else {
        panic!("a draft has a chat runtime");
    };
    assert!(runtime.choosing(), "the draft can still change its options");
    (
        runtime.snapshot.permission_mode.clone(),
        runtime.session.clone(),
    )
}

/// Opens a prepared live chat on `card` whose `turns` answers each link to
/// three pull requests, from #1000 up in `acme/widgets`, shown or not.
#[cfg(all(test, feature = "measurements"))]
pub(super) fn open_linked_chat_for_test(
    app: &mut Cagents,
    card: CardId,
    turns: usize,
    shown: bool,
) {
    let mut runtime = view::linked_runtime_for_test(turns);
    runtime.target.card = card;
    runtime.visible.store(shown, Ordering::Relaxed);
    app.cards.insert(card, CardRuntime::Chat(Box::new(runtime)));
}

/// Runs every chat's queued preparation and installs what it prepared.
#[cfg(all(test, feature = "measurements"))]
pub(super) fn drain_preparation_for_test(app: &mut Cagents) {
    for runtime in app.cards.values_mut() {
        if let CardRuntime::Chat(runtime) = runtime {
            preparation::drain_fixture(runtime);
        }
    }
}

/// The reason draft `card` last failed to start, which it shows.
#[cfg(test)]
pub(super) fn draft_error_for_test(app: &mut Cagents, card: CardId) -> &mut Option<String> {
    let Some(CardRuntime::Chat(runtime)) = app.cards.get_mut(&card) else {
        panic!("a draft has a chat runtime");
    };
    &mut runtime.error
}

/// Gives `card`, which has no chat runtime, `text` written but not sent, as
/// the last runtime it had left it.
#[cfg(test)]
pub(super) fn leave_unsent_for_test(app: &mut Cagents, card: CardId, text: &str) {
    assert!(!matches!(app.cards.get(&card), Some(CardRuntime::Chat(_))));
    app.chat_ui.drafts.insert(card, text.into());
}

/// Runs `during` while draft `card`'s file chooser is open, then dismisses the
/// chooser as its dialog would.
#[cfg(test)]
pub(super) fn with_attachment_chooser_open_for_test(
    app: &mut Cagents,
    card: CardId,
    during: impl FnOnce(&mut Cagents),
) {
    let _admission = attachment_draft::test_admission();
    let Some(CardRuntime::Chat(runtime)) = app.cards.get_mut(&card) else {
        panic!("a draft has a chat runtime");
    };
    let ticket = runtime.begin_attachment_choice().unwrap();
    during(app);
    drop(app.update(Message::ChatUi(Action::Attached(ticket, Ok(None)))));
}

/// Sends draft `card`'s first message through its save, returning the launch it starts.
#[cfg(test)]
pub(super) fn start_draft_for_test(app: &mut Cagents, card: CardId) -> chat::Session {
    let Some(CardRuntime::Chat(runtime)) = app.cards.get(&card) else {
        panic!("a draft has a chat runtime");
    };
    let target = runtime.target;
    let (target, attempt, result) =
        first_start_checkpoint_tests::checkpoint(app.start_chat_draft(target));
    drop(app.handle_chat_ui(Action::DraftStartCheckpointed(target, attempt, result)));
    let Some(CardRuntime::Chat(runtime)) = app.cards.get(&card) else {
        panic!("a starting draft keeps its chat runtime");
    };
    runtime
        .queued
        .as_ref()
        .expect("the first message waits for its conversation")
        .draft
        .clone()
}

#[cfg(test)]
pub(super) fn refused_switch_message(app: &Cagents, card: CardId, message: &str) -> Message {
    Message::ChatUi(Action::Ready(
        pending_switch_target(app, card),
        Ready(Arc::new(Mutex::new(Some(Err(chat::StartFailure::retry(
            message,
        )))))),
    ))
}

#[cfg(test)]
pub(super) fn chat_error_for_test(app: &Cagents, card: CardId) -> Option<&str> {
    match app.cards.get(&card) {
        Some(CardRuntime::Chat(runtime)) => runtime.error.as_deref(),
        _ => None,
    }
}

#[cfg(test)]
pub(super) fn chat_composer_note_for_test(app: &Cagents, card: CardId) -> Option<&str> {
    match app.cards.get(&card) {
        Some(CardRuntime::Chat(runtime)) => runtime.composer_note(),
        _ => None,
    }
}

#[cfg(test)]
pub(super) fn pending_switch_target(app: &Cagents, card: CardId) -> Target {
    app.chat_ui
        .attempt(card)
        .expect("switch staged an attempt")
        .target
}

#[cfg(test)]
pub(super) fn ready_message_for_pending_switch(
    app: &Cagents,
    card: CardId,
    snapshot: chat::Snapshot,
) -> Message {
    let attempt = app.chat_ui.attempt(card).expect("switch staged an attempt");
    let handle = Arc::new(ClientHandle::fixture(attempt.session.clone(), snapshot));
    Message::ChatUi(Action::Ready(
        attempt.target,
        Ready(Arc::new(Mutex::new(Some(Ok(handle))))),
    ))
}

#[cfg(test)]
pub(super) fn show_chat_snapshot_for_test(
    app: &mut Cagents,
    card: CardId,
    snapshot: chat::Snapshot,
) -> usize {
    let requests = snapshot.requests.len();
    let items = snapshot.items.len();
    let child_items: Vec<_> = snapshot
        .subagents
        .iter()
        .map(|agent| (agent.id.clone(), agent.items.len()))
        .collect();
    let Some(CardRuntime::Chat(runtime)) = app.cards.get_mut(&card) else {
        panic!("chat snapshot requires a chat runtime");
    };
    // A hidden client intentionally discards incoming bodies. Establish the
    // real presentation interest before publishing this visible fixture.
    runtime.show(true);
    runtime
        .handle()
        .expect("a chat snapshot is shown on a live conversation")
        .replace_snapshot_for_test(snapshot);
    runtime.show(true);
    preparation::drain_fixture(runtime);
    assert_eq!(
        runtime.snapshot.items.len(),
        items,
        "visible fixtures must retain their published parent body"
    );
    assert_eq!(
        runtime
            .snapshot
            .subagents
            .iter()
            .map(|agent| (agent.id.clone(), agent.items.len()))
            .collect::<Vec<_>>(),
        child_items,
        "visible fixtures must retain their published child bodies"
    );
    assert_eq!(
        runtime.snapshot.requests.len(),
        requests,
        "the drawn transcript has to be the snapshot just installed"
    );
    requests
}

#[cfg(test)]
pub(in crate::app) mod tests;

#[cfg(test)]
mod test_support;

#[cfg(test)]
#[path = "chat_ui/first_start_checkpoint_tests.rs"]
mod first_start_checkpoint_tests;

#[cfg(test)]
#[path = "chat_ui/absence_tests.rs"]
mod absence_tests;

#[cfg(test)]
#[path = "chat_ui/peer_draft_tests.rs"]
mod peer_draft_tests;

#[cfg(test)]
#[path = "chat_ui/remembered_mode_tests.rs"]
mod remembered_mode_tests;

#[cfg(test)]
#[path = "chat_ui/draft_images_tests.rs"]
mod draft_images_tests;

#[cfg(test)]
#[path = "chat_ui/startup_restore_tests.rs"]
mod startup_restore_tests;

#[cfg(test)]
thread_local! { static REPORT_COLLAPSE_VISITS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) }; }
/// How many cached items restoring Find's disclosures has examined to drop a
/// report body it revealed.
#[cfg(test)]
pub(super) fn report_collapse_visits() -> usize {
    REPORT_COLLAPSE_VISITS.with(std::cell::Cell::get)
}
