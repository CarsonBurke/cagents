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

mod account_routing;
mod action;
mod dispatch;
mod draft_start;
mod lifecycle;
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
    pub(super) fn hold_pull_requests(&mut self, now: u64) -> Option<u64> {
        use crate::ui_controls::Holds;
        let projects_rev = crate::sidebar::SharedRevisioned::revision(&self.sidebar_model.projects);
        let listed_rev = self.refresh_ui.listed_revision();
        let lapse_at = if let Some((cached_projects, cached_listed, cached_at, cached_lapse)) =
            self.refresh_ui.projects_hold_cache
            && cached_projects == projects_rev
            && cached_listed == listed_rev
            && now >= cached_at
            && cached_lapse.is_none_or(|at| now < at)
        {
            cached_lapse
        } else {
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
            let updated_projects_rev =
                crate::sidebar::SharedRevisioned::revision(&self.sidebar_model.projects);
            self.refresh_ui.projects_hold_cache =
                Some((updated_projects_rev, listed_rev, now, lapse_at));
            lapse_at
        };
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
