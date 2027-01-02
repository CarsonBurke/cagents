//! The messages a phone exchanges with `cagents daemon bridge --mobile`.
//!
//! The daemon's own protocol is a positional binary encoding of Rust types
//! that changes with nearly every release, and both ends must be the same
//! build. A phone app updates on its own schedule, so it speaks this API
//! instead: JSON, one object per line, over the bridge's standard input and
//! output. The bridge ships with the daemon and translates.
//!
//! # Compatibility
//!
//! Within an API version the contract only grows:
//!
//! - Fields are never removed, renamed or retyped. New fields are optional
//!   (absent means the old behaviour) or always sent by the server.
//! - Both sides ignore object fields they don't know.
//! - A string enum can gain values. A client maps a value it doesn't know to
//!   its own "unknown" case; every value enum here decodes one as
//!   [`Unknown`] too.
//! - A client ignores an event it doesn't know, and a server answers a
//!   request whose `op` it doesn't know with [`ErrorCode::UnknownOp`].
//! - An op can gain optional parameters. Every op takes a `params` object,
//!   which may be omitted when it would be empty.
//!
//! A change that can't be made this way needs a new API version, which the
//! `hello` / `welcome` exchange negotiates. `tests/shared_contracts/mobile_api_contract.rs` in
//! the root package holds every recorded message to this.
//!
//! [`Unknown`]: Activity::Unknown

const _: Option<&str> = option_env!("CAGENTS_CHECKOUT_ROOT");

use serde::{Deserialize, Serialize};

mod accounts;
pub mod pairing;
mod work;

pub use accounts::{
    AccountProvider, AccountState, AccountUsage, Accounts, LimitWait, LimitWaitChange,
    LimitWaitState, SessionLimit, UsageWindow,
};
pub use work::{
    Check, CheckCounts, CheckState, CommitOffer, FirstStaged, MergeOffer, MergeWords, NextStep,
    NextStepGroup, PullRequestOffer, PullRequestPage, PullRequestState, PushOffer, ReviewState,
    SentBack, StewardState, Stewarding, Work, WorkChanges, WorkCommit, WorkDone, WorkItem,
    WorkNext, WorkProject, WorkPullRequest, WorkSize,
};

/// The newest API version this build speaks.
pub const API_VERSION: u32 = 1;
/// The oldest API version this build still serves.
pub const MIN_API_VERSION: u32 = 1;
/// The longest line a client may send, newline excluded.
pub const MAX_CLIENT_LINE_BYTES: usize = 4 * 1024 * 1024;
/// The largest PNG a client may send.
pub const MAX_UPLOAD_IMAGE_BYTES: usize = 512 * 1024;
/// The most images one `conversation.send_images` message may carry.
pub const MAX_UPLOAD_IMAGES: usize = 5;
/// The longest text a message with images may carry, in UTF-8 bytes.
pub const MAX_IMAGE_TEXT_BYTES: usize = 64 * 1024;
/// The longest image name a client may send, in UTF-8 bytes.
pub const MAX_IMAGE_NAME_BYTES: usize = 256;
/// The most files one `conversation.send_files` message may carry beside its
/// images, and one connection may have staged and not sent.
pub const MAX_UPLOAD_FILES: usize = 5;
/// The largest file `file.stage` takes.
pub const MAX_UPLOAD_FILE_BYTES: u64 = 32 * 1024 * 1024;
/// The most bytes one connection may have staged and not sent, by the whole
/// size of each file.
pub const MAX_STAGED_BYTES: u64 = 64 * 1024 * 1024;
/// The most bytes of a file one `file.stage` carries, before base64.
pub const MAX_FILE_PART_BYTES: usize = 256 * 1024;
/// A file's display name, in UTF-8 bytes.
pub const MAX_FILE_NAME_BYTES: usize = 255;
pub const MAX_DOWNLOAD_IMAGE_BYTES: usize = 8 * 1024 * 1024;

// The most images, each at its largest, fit in one client line with the
// longest text and names, even were each byte of the text and names escaped
// as `\u00XX`, leaving room for the rest of the request. Base64 needs no
// escaping, and neither serde nor kotlinx escapes its `/`.
const _: () = {
    const ESCAPED: usize = "\\u00XX".len();
    let image = MAX_UPLOAD_IMAGE_BYTES.div_ceil(3) * 4 + MAX_IMAGE_NAME_BYTES * ESCAPED;
    let request = MAX_UPLOAD_IMAGES * image + MAX_IMAGE_TEXT_BYTES * ESCAPED + 64 * 1024;
    assert!(request <= MAX_CLIENT_LINE_BYTES);
};

// ---------------------------------------------------------------------------
// Client to server
// ---------------------------------------------------------------------------

/// One line from the phone. The first must be [`ClientLine::Hello`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum ClientLine {
    Hello(Hello),
    Request(Request),
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Hello {
    /// The range of API versions the client speaks, inclusive.
    pub api_min: u32,
    pub api_max: u32,
    pub client: ClientInfo,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ClientInfo {
    /// Such as `cagents-android`.
    pub name: String,
    pub version: String,
}

/// A request. The server answers each with [`ServerLine::Ok`] or
/// [`ServerLine::Error`] carrying the same `id`. Subscriptions deliver data
/// through events.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(try_from = "RawRequest")]
pub struct Request {
    /// Chosen by the client; echoed in the answer.
    pub id: u64,
    #[serde(flatten)]
    pub call: Call,
}

/// A request as it arrives, with `params` optional, so an op that takes
/// none today can gain one without an older server refusing it.
#[derive(Deserialize)]
struct RawRequest {
    id: u64,
    op: String,
    #[serde(default)]
    params: serde_json::Value,
}

impl TryFrom<RawRequest> for Request {
    type Error = serde_json::Error;

    fn try_from(raw: RawRequest) -> Result<Self, Self::Error> {
        let params = match raw.params {
            serde_json::Value::Null => serde_json::Value::Object(serde_json::Map::new()),
            params => params,
        };
        let call = Call::deserialize(serde_json::json!({ "op": raw.op, "params": params }))?;
        Ok(Self { id: raw.id, call })
    }
}

/// What a [`Request`] asks for. An op without parameters is an empty struct
/// variant, so that it reads an empty or future `params` object.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "op", content = "params")]
pub enum Call {
    /// Answered with `ok`; useful as a keepalive and to measure latency.
    #[serde(rename = "ping")]
    Ping {},
    /// Send a [`Event::Sessions`] now and whenever the list changes.
    #[serde(rename = "sessions.watch")]
    WatchSessions {},
    #[serde(rename = "sessions.unwatch")]
    UnwatchSessions {},
    /// Send a [`Event::Notifications`] now and whenever the set of
    /// unacknowledged notices changes.
    #[serde(rename = "notifications.watch")]
    WatchNotifications {},
    #[serde(rename = "notifications.unwatch")]
    UnwatchNotifications {},
    /// Dismiss a notice everywhere, including on the desktop.
    #[serde(rename = "notification.acknowledge")]
    AcknowledgeNotification { id: String },
    /// Wake this phone with Web Push when its attention changes, at the
    /// `endpoint` its push distributor gave it, encrypting to `p256dh` and
    /// `auth`. `phone` is the fingerprint of the SSH key the phone paired
    /// with, and `signature` that key's SSH signature over this
    /// connection's [`PushKey::challenge`] and these fields, base64url;
    /// docs/mobile-api.md lays out what is signed. Registering again
    /// replaces the earlier registration. Under [`Feature::PushWake`].
    #[serde(rename = "notifications.register")]
    RegisterPush {
        phone: String,
        endpoint: String,
        p256dh: String,
        auth: String,
        signature: String,
    },
    /// Stop waking this phone, signed as [`Call::RegisterPush`] is. Under
    /// [`Feature::PushWake`].
    #[serde(rename = "notifications.unregister")]
    UnregisterPush { phone: String, signature: String },
    /// Send a [`Event::Conversation`] with `reset` now, then one for each
    /// change. Only sessions with `watchable` set can be watched.
    #[serde(rename = "conversation.watch")]
    WatchConversation {
        session: String,
        /// Whether the person comes back to the conversation they had open,
        /// whose loaded items and place in it are kept for as long as the
        /// connection lasts, rather than opening it. Without it, the loaded
        /// items are kept if they go up to the newest one.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        returning: Option<bool>,
    },
    #[serde(rename = "conversation.unwatch")]
    UnwatchConversation { session: String },
    /// Follow one listed terminal agent's read-only screen.
    #[serde(rename = "terminal.watch")]
    WatchTerminal { session: String },
    #[serde(rename = "terminal.unwatch")]
    UnwatchTerminal { session: String },
    /// Read what the watched terminal agent printed above its screen: answered
    /// with the reply's `history`. Without `above` it is the newest rows, the
    /// screen's included; with a [`TerminalHistory::above`], the rows above
    /// that page. The screen this connection watches and the computer's own
    /// views stay where they are. Under [`Feature::TerminalHistory`].
    #[serde(rename = "terminal.history")]
    ReadTerminalHistory {
        session: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        above: Option<String>,
    },
    /// Send a fresh presentation and its checkpoint without reopening the watch.
    #[serde(rename = "conversation.read_checkpoint")]
    RefreshReadCheckpoint { session: String },
    /// The phone displayed a watched conversation to the person.
    #[serde(rename = "conversation.read")]
    ReadConversation { session: String, checkpoint: String },
    /// Extend a watched conversation's window with older items, when its
    /// state says `has_earlier`.
    #[serde(rename = "conversation.load_earlier")]
    LoadEarlier { session: String },
    /// Show a watched conversation's newest items again, when its state says
    /// `has_later`.
    #[serde(rename = "conversation.latest")]
    ShowLatest {
        session: String,
        /// The app asks by itself, since the person was at the end when they
        /// were left out. Then a window that others read stays where it is.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        following: Option<bool>,
    },
    /// Read the saved output of an item in the watched transcript.
    #[serde(rename = "conversation.output")]
    ReadOutput {
        session: String,
        item: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        cursor: Option<String>,
    },
    /// Read the reported patches for a file named by a watched edit item.
    #[serde(rename = "conversation.diff")]
    ReadDiff {
        session: String,
        item: String,
        path: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        cursor: Option<String>,
    },
    /// Read an image an item in the watched transcript holds or shows.
    #[serde(rename = "conversation.image")]
    ReadImage {
        session: String,
        item: String,
        /// The [`Picture::id`] of one of the item's [`Item::pictures`].
        /// Without it, the image the item itself is. Under
        /// [`Feature::Pictures`].
        #[serde(default, skip_serializing_if = "Option::is_none")]
        picture: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        cursor: Option<String>,
    },
    /// Send a message with one PNG. A distinct op keeps old servers from
    /// sending the message while discarding an unknown attachment field.
    #[serde(rename = "conversation.send_image")]
    SendImage {
        session: String,
        text: String,
        name: String,
        png_base64: String,
        #[serde(default)]
        mode: SendMode,
        /// As in [`Call::Send`].
        #[serde(default, skip_serializing_if = "Option::is_none")]
        key: Option<String>,
    },
    /// Send a message with 1 to [`MAX_UPLOAD_IMAGES`] PNGs, in order. Under
    /// [`Feature::MultipleImages`], which a client checks first: a server
    /// from before it refuses a small request as an unknown op rather than
    /// sending it without its images, but closes the connection on a line
    /// over its 1 MiB limit.
    #[serde(rename = "conversation.send_images")]
    SendImages {
        session: String,
        text: String,
        images: Vec<ImageUpload>,
        #[serde(default)]
        mode: SendMode,
        /// As in [`Call::Send`].
        #[serde(default, skip_serializing_if = "Option::is_none")]
        key: Option<String>,
    },
    /// Send the computer one part of a file to go with a message, in order,
    /// each once the one before it was answered. The computer keeps the file
    /// for this connection until `conversation.send_files` sends it or
    /// `file.discard` drops it, and removes it when the connection ends.
    /// Under [`Feature::AttachFiles`].
    #[serde(rename = "file.stage")]
    StageFile(FilePart),
    /// Ask how much of a file the computer still has from a connection that
    /// ended, before sending its first part on this one. Answers with
    /// [`Reply::received`], from where `file.stage` goes on: 0 to start over,
    /// or the whole size when nothing is missing. The file is then staged on
    /// this connection as far as that. Under [`Feature::ResumeUploads`].
    #[serde(rename = "file.resume")]
    ResumeFile(FileToResume),
    /// Drop files staged on this connection that no message will carry,
    /// whole or in part. One it doesn't know is already gone. Under
    /// [`Feature::AttachFiles`].
    #[serde(rename = "file.discard")]
    DiscardFiles { uploads: Vec<String> },
    /// Send a message with 1 to [`MAX_UPLOAD_FILES`] files staged on this
    /// connection, after up to [`MAX_UPLOAD_IMAGES`] PNGs. A file goes with
    /// one message: the same request sent again is refused. Under
    /// [`Feature::AttachFiles`].
    #[serde(rename = "conversation.send_files")]
    SendFiles {
        session: String,
        text: String,
        #[serde(default)]
        images: Vec<ImageUpload>,
        /// Each file's [`FilePart::upload`], in order.
        files: Vec<String>,
        #[serde(default)]
        mode: SendMode,
        /// As in [`Call::Send`].
        #[serde(default, skip_serializing_if = "Option::is_none")]
        key: Option<String>,
    },
    /// Send the user's message to a watched conversation, as the desktop
    /// composer sends it: sent outright, a message that is one of the
    /// conversation's [`Catalog::commands`] as a whole, or `/compact` where
    /// [`Controls::compact`] says it can, runs it, and every skill a message
    /// names goes out as the provider invokes it. Steered or queued, a
    /// command is words to the running turn. [`Feature::SlashCommands`]
    /// says the computer does this.
    #[serde(rename = "conversation.send")]
    Send {
        session: String,
        text: String,
        #[serde(default)]
        mode: SendMode,
        /// A fresh UUID naming this message, under which it is delivered at
        /// most once and `message.outcome` later finds it. Under
        /// [`Feature::MessageKeys`].
        #[serde(default, skip_serializing_if = "Option::is_none")]
        key: Option<String>,
    },
    /// Ask what became of the message sent under `key`, whose answer never
    /// came. Answers with [`Reply::message`]. A message the computer never
    /// got can't arrive any more once this has said so. Under
    /// [`Feature::MessageKeys`].
    #[serde(rename = "message.outcome")]
    MessageOutcome {
        key: String,
        /// The [`Welcome::service`] of the connection it was sent on.
        service: String,
    },
    /// Stop a watched conversation's current turn.
    #[serde(rename = "conversation.interrupt")]
    Interrupt { session: String },
    /// Take a message out of a watched conversation's queue before it is
    /// sent, when [`Controls::remove_queued`] says the provider can. The
    /// queue in a later update says whether it left. Under
    /// [`Feature::QueueControl`].
    #[serde(rename = "conversation.remove_queued")]
    RemoveQueued { session: String, id: String },
    /// Hand every queued message to the running turn now, rather than when
    /// it ends, or start a turn with a queue held after a stop, when
    /// [`Controls::send_queued_now`] says it can be asked for.
    /// [`ConversationState::send_now`] says how it went. Under
    /// [`Feature::QueueControl`].
    #[serde(rename = "conversation.send_queued_now")]
    SendQueuedNow { session: String },
    /// Switch a watched conversation to one of its catalog's
    /// [`Catalog::models`], with one of that model's reasoning
    /// levels, or the provider's default level when absent. Under
    /// [`Feature::ChatSettings`].
    #[serde(rename = "conversation.set_model")]
    SetModel {
        session: String,
        model: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        reasoning: Option<String>,
    },
    /// Switch a watched conversation to one of its catalog's
    /// [`Catalog::permission_modes`]. Under
    /// [`Feature::ChatSettings`].
    #[serde(rename = "conversation.set_permission_mode")]
    SetPermissionMode { session: String, mode: String },
    /// Turn a watched conversation's [`ConversationState::fast_mode`] on or
    /// off. Under [`Feature::ChatSettings`].
    #[serde(rename = "conversation.set_fast_mode")]
    SetFastMode { session: String, enabled: bool },
    /// Summarise a watched conversation's history to free its context, when
    /// [`Controls::compact`] says the provider can. Under
    /// [`Feature::ChatSettings`].
    #[serde(rename = "conversation.compact")]
    Compact { session: String },
    /// Answer one of a watched conversation's pending [`PendingRequest`]s.
    #[serde(rename = "conversation.answer")]
    Answer {
        session: String,
        request: String,
        /// The `id` of the chosen [`PendingRequest::actions`] entry.
        action: String,
        /// Values for the request's fields; a field left out is answered
        /// with no values.
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        answers: Vec<FieldAnswer>,
        /// What the person tells the agent with an action whose
        /// [`Choice::note`] is set. Under [`Feature::ActionNotes`].
        #[serde(default, skip_serializing_if = "String::is_empty")]
        note: String,
    },
    /// Answer the pending request a session's [`RequestSummary::token`]
    /// names, watched or not: from a notification, or a list of sessions.
    /// The computer takes it only while that exact request still waits,
    /// and only to allow or refuse that request once: no lasting
    /// permission, nor an answer that also stops the turn. Under
    /// [`Feature::AnswerUnwatched`].
    #[serde(rename = "request.answer")]
    AnswerRequest {
        session: String,
        token: String,
        /// The `action` of one of the summary's [`QuickAnswer`]s, or of the
        /// request's own actions.
        action: String,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        answers: Vec<FieldAnswer>,
        /// What the person tells the agent when refusing an approval that
        /// takes a note.
        #[serde(default, skip_serializing_if = "String::is_empty")]
        note: String,
    },
    /// List saved commands so a client can offer the ones it can run.
    #[serde(rename = "list_commands")]
    ListCommands {},
    /// Run the revision the person chose from a command list.
    #[serde(rename = "run_command")]
    RunCommand {
        /// The command UUID from the command list.
        command_id: String,
        revision: u64,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        subject: Option<CommandSubject>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        input: Option<String>,
        /// A UUID generated by the client for one invocation and reused on retry.
        idempotency_key: String,
    },
    /// What the person can start in an open project, by [`Project::id`]:
    /// answered with [`StartOptions`] in the reply's `start`. The permission
    /// modes are those allowed in its `worktree`, by [`Channel::worktree`]'s
    /// name, or in its main checkout. With `fresh`, the computer first asks
    /// the providers' CLIs for the models that are out of date, which can
    /// take a while; a bridge that predates it answers with what it has.
    /// Under [`Feature::StartWork`].
    #[serde(rename = "work.options")]
    WorkOptions {
        project: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        worktree: Option<String>,
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        fresh: bool,
    },
    /// The slash commands and skills a new chat with `provider` can begin
    /// with in an open project, in `worktree` or its main checkout as
    /// `work.options` takes it, as the desktop's new chat offers them:
    /// answered with the reply's `catalog`. `account` is one of
    /// [`StartProvider::accounts`]; without it, they are those of the account
    /// a new agent there starts on. Under [`Feature::StartCommands`].
    #[serde(rename = "work.commands")]
    WorkCommands {
        project: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        worktree: Option<String>,
        provider: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        account: Option<String>,
    },
    /// Make a linked worktree of an open Git project on a new `branch`, from
    /// the main checkout's current commit, in the project's managed worktree
    /// folder, as the desktop does. Answered with the worktree's name, as
    /// [`Channel::worktree`] names it, in the reply's `worktree`. Asking
    /// again for a branch the project already has a worktree on answers with
    /// that worktree. Under [`Feature::StartWork`].
    #[serde(rename = "worktree.create")]
    CreateWorktree { project: String, branch: String },
    /// Add a channel to an open project, working in its main checkout or in
    /// one of its linked worktrees, named as [`Channel::worktree`] names it.
    /// `channel` is a UUID the client makes for the channel and reuses on
    /// retry, which then answers with the same channel. An empty `title`
    /// leaves the channel to be named by its first conversation. Answered with
    /// the channel's ID in the reply's `channel`. Under
    /// [`Feature::StartWork`].
    #[serde(rename = "channel.create")]
    CreateChannel {
        project: String,
        channel: String,
        #[serde(default, skip_serializing_if = "String::is_empty")]
        title: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        worktree: Option<String>,
    },
    /// Start an agent in a listed channel, where it works in the channel's
    /// checkout, as a native chat or in a terminal, with `prompt` as its first
    /// message. `provider` and `permission_mode` are among the project's
    /// [`StartOptions`]. `permission_mode`, `model` and `reasoning` are
    /// what the client showed, such as the provider's
    /// [`StartProvider::default_permission_mode`], [`StartProvider::model`]
    /// and [`StartProvider::reasoning`]; each one absent is the provider's
    /// own default, never the computer's remembered choice; one without
    /// `permission_mode` is refused where the person set a default for new
    /// chats, which the client then never showed. `reasoning`
    /// without `model` is for the provider's default model.
    /// `idempotency_key` is a UUID the client makes for this start and reuses
    /// on retry, which then answers with the same agent; reused for a
    /// different start, it is answered `outcome_unknown`. Answered with the
    /// reply's `agent`, and its `session` when the computer already has one.
    /// Under [`Feature::StartWork`].
    #[serde(rename = "session.start")]
    StartSession {
        channel: String,
        surface: Surface,
        provider: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        permission_mode: Option<String>,
        /// A model the provider lists, by its ID.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        model: Option<String>,
        /// The provider's own name for a reasoning effort, such as `high`.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        reasoning: Option<String>,
        /// One of the provider's [`StartProvider::accounts`], by its ID,
        /// which the agent then stays on. Absent starts it on the account
        /// the desktop would. Under [`Feature::StartChoices`].
        #[serde(default, skip_serializing_if = "Option::is_none")]
        account: Option<String>,
        prompt: String,
        idempotency_key: String,
    },
    /// Start a chat agent as `session.start` does, whose first message has
    /// up to [`MAX_UPLOAD_IMAGES`] PNGs and then up to [`MAX_UPLOAD_FILES`]
    /// files staged on this connection, at least one in all. The start and
    /// its files are accepted together or not at all. A repeat with the same
    /// key answers with the agent the first one started, whether or not the
    /// files are still staged; `not_found` with none started says to stage
    /// them again. Under [`Feature::StartAttachments`].
    #[serde(rename = "session.start_attached")]
    StartAttached(AttachedStart),
    /// Send a [`Event::Work`] now and whenever the work in progress changes.
    /// Under [`Feature::Work`], like the ops below.
    #[serde(rename = "work.watch")]
    WatchWork {},
    #[serde(rename = "work.unwatch")]
    UnwatchWork {},
    /// Read a listed item's pull request from GitHub: answered with the
    /// reply's `pull_request`.
    #[serde(rename = "work.pull_request")]
    ReadPullRequest { item: String },
    /// Read what a listed item changes: answered with the reply's `changes`.
    /// `range` is what its [`PullRequestPage::range`] says, and the answer
    /// goes on to the commits the computer has beyond the pull request's.
    /// Without it, the branch on the computer is compared with the project's
    /// default branch.
    #[serde(rename = "work.changes")]
    ReadWorkChanges {
        item: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        range: Option<String>,
    },
    /// Read one changed file's patch, a page at a time, in the reply's
    /// `page`: what the commits of `range`, a [`WorkChanges::range`], change
    /// in it, or without one what is uncommitted. `path` and `from` are as the
    /// item's changes list the file.
    #[serde(rename = "work.file")]
    ReadWorkFile {
        item: String,
        path: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        from: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        range: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        cursor: Option<String>,
    },
    /// Read what can be done next with a listed branch, each step as it would
    /// be carried out: answered with the reply's `next`. Under
    /// [`Feature::Publish`], like the three ops below.
    #[serde(rename = "work.next")]
    ReadWorkNext { item: String },
    /// Commit what a [`CommitOffer`] listed, with `message`: everything, or
    /// with `staged_only` its [`CommitOffer::staged`], or all that
    /// [`CommitOffer::first_staged`] stands for. `seen` is the offer's
    /// own, and the computer refuses once that is no longer what it would
    /// commit. Answered with the reply's `done`.
    #[serde(rename = "work.commit")]
    CommitWork {
        item: String,
        seen: String,
        message: String,
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        staged_only: bool,
    },
    /// Push the commits a [`PushOffer`] listed where it said, never by force.
    /// `seen` is as for `work.commit`. Answered with the reply's `done`.
    #[serde(rename = "work.push")]
    PushWork { item: String, seen: String },
    /// Open the pull request a [`PullRequestOffer`] described, with the
    /// person's `title` and `body`. `seen` is as for `work.commit`. Answered
    /// with the reply's `done`.
    #[serde(rename = "work.open_pull_request")]
    OpenPullRequest {
        item: String,
        seen: String,
        title: String,
        #[serde(default, skip_serializing_if = "String::is_empty")]
        body: String,
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        draft: bool,
    },
    /// Read what merging a listed pull request would do, and what stands
    /// against it, from GitHub as it is now: answered with the reply's
    /// `merge`. `shown` is the commit of it the person was looking at, when
    /// that is known: commits since then stand against it. Under
    /// [`Feature::Merge`], like the op below.
    #[serde(rename = "work.merge_question")]
    AskMerge {
        item: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        shown: Option<String>,
    },
    /// Merge what a [`MergeOffer`] described. `seen` is the offer's own;
    /// `message` is the person's, and there exactly when the offer has one.
    /// `anyway` is their word to merge despite all of
    /// [`MergeOffer::against`]. The computer refuses once anything else is so
    /// than the offer said. Answered with the reply's `done`.
    #[serde(rename = "work.merge")]
    MergePullRequest {
        item: String,
        seen: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        message: Option<MergeWords>,
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        anyway: bool,
    },
    /// Read whether the listed item is in the steward queue: the branches and
    /// pull requests the person marked for an automation of theirs to work
    /// through. Answered with the reply's `stewarding`. Under
    /// [`Feature::Steward`], like the two ops below.
    #[serde(rename = "work.stewarding")]
    ReadStewarding { item: String },
    /// Put the listed item at the end of the steward queue, without asking for
    /// its merge. One that is in it already, unfinished, stays as it is.
    /// Answered with the `stewarding` it then has.
    #[serde(rename = "work.steward")]
    StewardWork { item: String },
    /// Take the listed item off the steward queue, which leaves its branch
    /// and pull request as they are. Refused while an agent works on it.
    /// Answered with the `stewarding` it then has.
    #[serde(rename = "work.unsteward")]
    UnstewardWork { item: String },
    /// Find conversations the computer's providers keep, among those that ran
    /// in its open projects or in `project`, by [`Project::id`]. Every word
    /// of `query` must be in the title, the place or what was said; without
    /// one, the newest are listed. `from` skips those already read. Answered
    /// with the reply's `saved`. Under [`Feature::History`].
    #[serde(rename = "history.search")]
    SearchHistory {
        #[serde(default, skip_serializing_if = "String::is_empty")]
        query: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        project: Option<String>,
        #[serde(default, skip_serializing_if = "is_zero")]
        from: u32,
    },
    /// Open the [`SavedConversation::session`] that has a conversation, even
    /// when it is no longer listed because its provider stopped: the computer
    /// then reopens it. Answered with the reply's `session`, which may be a
    /// new one. Under [`Feature::History`] and [`Feature::StartWork`].
    #[serde(rename = "history.reopen")]
    ReopenConversation { session: String },
    /// Go on with a [`SavedConversation`] nothing has open: an agent starts on
    /// it, in the folder and on the account it was in, with `prompt` as its
    /// next message. `idempotency_key`, the answer and a lost one are as for
    /// `session.start`. Under [`Feature::History`] and
    /// [`Feature::StartWork`].
    #[serde(rename = "history.resume")]
    ResumeConversation {
        conversation: String,
        prompt: String,
        idempotency_key: String,
    },
    /// Read the computer's accounts and what each has left, in the reply's
    /// `accounts`, from the readings the computer has. Under
    /// [`Feature::Usage`].
    #[serde(rename = "accounts.read")]
    ReadAccounts {},
    /// Have new agents of `provider` start on `account`, by its
    /// [`AccountUsage::id`], or, without one, on whichever the computer picks.
    /// `revision` is the [`Accounts::revision`] the person chose from: the
    /// computer refuses the change when its accounts have changed since, and
    /// so it does when `account` is no longer signed in as `login`, its
    /// [`AccountUsage::login`], where that is sent.
    /// Answered with `accounts` as they then are, where they can be read.
    /// Under [`Feature::AccountDefault`] and [`Feature::StartWork`].
    #[serde(rename = "accounts.set_default")]
    SetDefaultAccount {
        provider: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        account: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        login: Option<String>,
        revision: u64,
    },
    /// Read how a conversation that ran out of usage goes on, in the reply's
    /// `limit`, which is absent when it doesn't wait for usage. Under
    /// [`Feature::LimitWaits`].
    #[serde(rename = "limit.read")]
    ReadLimitWait { session: String },
    /// Decide how it goes on, answered with its `limit` as it then is. Under
    /// [`Feature::LimitWaits`] and [`Feature::StartWork`].
    #[serde(rename = "limit.change")]
    ChangeLimitWait {
        session: String,
        change: LimitWaitChange,
    },
}

fn is_zero(count: &u32) -> bool {
    *count == 0
}

impl Call {
    /// Every `op` this version knows, so a server can tell a request it
    /// doesn't know from a malformed one.
    pub const OPS: &[&str] = &[
        "ping",
        "sessions.watch",
        "sessions.unwatch",
        "notifications.watch",
        "notifications.unwatch",
        "notification.acknowledge",
        "notifications.register",
        "notifications.unregister",
        "conversation.watch",
        "conversation.unwatch",
        "terminal.watch",
        "terminal.unwatch",
        "terminal.history",
        "conversation.read_checkpoint",
        "conversation.read",
        "conversation.load_earlier",
        "conversation.latest",
        "conversation.output",
        "conversation.diff",
        "conversation.image",
        "conversation.send_image",
        "conversation.send_images",
        "file.stage",
        "file.resume",
        "file.discard",
        "conversation.send_files",
        "message.outcome",
        "conversation.send",
        "conversation.interrupt",
        "conversation.remove_queued",
        "conversation.send_queued_now",
        "conversation.set_model",
        "conversation.set_permission_mode",
        "conversation.set_fast_mode",
        "conversation.compact",
        "conversation.answer",
        "request.answer",
        "list_commands",
        "run_command",
        "work.options",
        "work.commands",
        "worktree.create",
        "channel.create",
        "session.start",
        "session.start_attached",
        "work.watch",
        "work.unwatch",
        "work.pull_request",
        "work.changes",
        "work.file",
        "work.next",
        "work.commit",
        "work.push",
        "work.open_pull_request",
        "work.merge_question",
        "work.merge",
        "work.stewarding",
        "work.steward",
        "work.unsteward",
        "history.search",
        "history.reopen",
        "history.resume",
        "accounts.read",
        "accounts.set_default",
        "limit.read",
        "limit.change",
    ];

    /// What this call may do on the computer. Classified without a fallback
    /// arm, so a new op doesn't compile until someone decides who may ask
    /// for it.
    pub const fn access(&self) -> Access {
        match self {
            Self::Ping {}
            | Self::WatchSessions {}
            | Self::UnwatchSessions {}
            | Self::WatchNotifications {}
            | Self::UnwatchNotifications {}
            | Self::WatchConversation { .. }
            | Self::UnwatchConversation { .. }
            | Self::WatchTerminal { .. }
            | Self::UnwatchTerminal { .. }
            | Self::RefreshReadCheckpoint { .. }
            | Self::LoadEarlier { .. }
            | Self::ShowLatest { .. }
            | Self::ReadOutput { .. }
            | Self::ReadDiff { .. }
            | Self::ReadImage { .. }
            | Self::ReadTerminalHistory { .. }
            | Self::SearchHistory { .. }
            | Self::ListCommands {}
            | Self::WatchWork {}
            | Self::UnwatchWork {}
            | Self::ReadPullRequest { .. }
            | Self::ReadWorkChanges { .. }
            | Self::ReadWorkFile { .. }
            | Self::ReadLimitWait { .. } => Access::Read,
            Self::AcknowledgeNotification { .. }
            | Self::RegisterPush { .. }
            | Self::UnregisterPush { .. }
            | Self::ReadConversation { .. } => Access::Attend,
            Self::Send { .. }
            | Self::SendImage { .. }
            | Self::SendImages { .. }
            | Self::StageFile(_)
            | Self::ResumeFile(_)
            | Self::DiscardFiles { .. }
            | Self::SendFiles { .. }
            | Self::MessageOutcome { .. }
            | Self::Interrupt { .. }
            | Self::RemoveQueued { .. }
            | Self::SendQueuedNow { .. }
            | Self::SetModel { .. }
            | Self::SetPermissionMode { .. }
            | Self::SetFastMode { .. }
            | Self::Compact { .. }
            | Self::Answer { .. }
            | Self::AnswerRequest { .. } => Access::Direct,
            // A saved command starts a conversation of its own.
            Self::RunCommand { .. }
            | Self::WorkOptions { .. }
            | Self::WorkCommands { .. }
            | Self::CreateWorktree { .. }
            | Self::CreateChannel { .. }
            | Self::StartSession { .. }
            | Self::StartAttached(_)
            | Self::ReopenConversation { .. }
            | Self::ResumeConversation { .. }
            // What is in the queue, an automation starts an agent for.
            | Self::ReadStewarding { .. }
            | Self::StewardWork { .. }
            | Self::UnstewardWork { .. }
            // Whose accounts the computer has is shown only to a phone that
            // may choose among them.
            | Self::ReadAccounts {}
            // It decides whose usage new work spends.
            | Self::SetDefaultAccount { .. }
            // Going on with a conversation its limit stopped spends another
            // account's usage.
            | Self::ChangeLimitWait { .. } => Access::StartWork,
            Self::ReadWorkNext { .. }
            | Self::CommitWork { .. }
            | Self::PushWork { .. }
            | Self::OpenPullRequest { .. } => Access::Publish,
            Self::AskMerge { .. } | Self::MergePullRequest { .. } => Access::Merge,
        }
    }
}

/// What a [`Call`] may do on the computer, which the connection must be
/// allowed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Access {
    /// Reads, and what this connection watches.
    Read,
    /// Records what the person has seen and where to notify them.
    Attend,
    /// Speaks and decides as the person in a session that exists: messages,
    /// answers to its requests, its settings and stopping it. A session that
    /// runs tools without asking runs what it is told, so this can run
    /// commands on the computer.
    Direct,
    /// Starts new work: a worktree, a channel or an agent, and what there is
    /// to start. Under [`Feature::StartWork`].
    StartWork,
    /// Commits, pushes and opens pull requests, and reads what there is to.
    /// Under [`Feature::Publish`].
    Publish,
    /// Merges pull requests, and reads what that would do. Under
    /// [`Feature::Merge`].
    Merge,
}

/// How a message reaches a conversation that is already working.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SendMode {
    /// Start a turn, or follow the provider's own default while one runs.
    #[default]
    Send,
    /// Steer the running turn at its next step.
    Steer,
    /// Hold the message until the running turn ends.
    Queue,
    /// A mode from a newer client; the server refuses the message rather
    /// than guess.
    #[serde(other)]
    Unknown,
}

/// What became of a message, as `message.outcome` answers.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MessageOutcome {
    /// The conversation has it.
    Sent,
    /// The conversation never got it and never will under that key.
    NotSent,
    /// The provider was given it and has yet to answer: ask again.
    Pending,
    /// The conversation may have it, or the outcome is from a newer server.
    #[serde(other)]
    Unknown,
}

/// A `session.start_attached`: `session.start`'s fields, and what the first
/// message carries.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AttachedStart {
    pub channel: String,
    pub provider: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub permission_mode: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reasoning: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub account: Option<String>,
    /// Up to [`MAX_IMAGE_TEXT_BYTES`], and not blank: a client whose person
    /// wrote nothing names what is attached.
    pub prompt: String,
    pub idempotency_key: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub images: Vec<ImageUpload>,
    /// Each file's [`FilePart::upload`], in order.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub files: Vec<String>,
}

/// One PNG of a `conversation.send_images` request.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ImageUpload {
    /// A display name of up to [`MAX_IMAGE_NAME_BYTES`].
    pub name: String,
    /// A non-animated PNG of up to [`MAX_UPLOAD_IMAGE_BYTES`] in standard
    /// padded base64.
    pub png_base64: String,
}

/// One part of a file, for `file.stage`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FilePart {
    /// Names the file on this connection: a fresh UUID for each. Under
    /// [`Feature::ResumeUploads`] the client keeps it for as long as it tries
    /// to send the same file, so the computer knows it again.
    pub upload: String,
    /// What the file is called, up to [`MAX_FILE_NAME_BYTES`]. Shown to the
    /// person and the agent; never a path.
    pub name: String,
    /// The whole file's size, 1 to [`MAX_UPLOAD_FILE_BYTES`], and its
    /// SHA-256 in lowercase hex. The same with every part.
    pub total: u64,
    pub sha256: String,
    /// Where these bytes start in the file.
    pub offset: u64,
    /// 1 to [`MAX_FILE_PART_BYTES`] in standard padded base64.
    pub base64: String,
}

/// A file `file.resume` asks after, as each [`FilePart`] of it says.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FileToResume {
    pub upload: String,
    pub name: String,
    pub total: u64,
    pub sha256: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FieldAnswer {
    pub field: String,
    pub values: Vec<String>,
}

// ---------------------------------------------------------------------------
// Server to client
// ---------------------------------------------------------------------------

/// One line to the phone.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum ServerLine {
    /// The answer to `hello`.
    Welcome(Welcome),
    Ok {
        id: u64,
        #[serde(flatten)]
        reply: Reply,
    },
    /// `id` is absent for an error that answers no request, such as a line
    /// that isn't JSON or a refused `hello`.
    Error {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        id: Option<u64>,
        error: Error,
    },
    Event(Event),
}

/// What an answered request returns beside its `id`: at most what its op
/// says it answers with, and nothing for most.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Reply {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub page: Option<Box<DetailPage>>,
    /// The `list_commands` result, including an empty list when applicable.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub commands: Option<Vec<CommandSummary>>,
    /// The conversation UUID for a started or replayed `run_command`,
    /// or the session a `session.start` began, when the computer has
    /// made it by the time it answers.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session: Option<String>,
    /// The `work.options` result.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub start: Option<Box<StartOptions>>,
    /// The `work.commands` result, of which only `commands` and `skills` are
    /// ever filled.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub catalog: Option<Box<Catalog>>,
    /// The worktree `worktree.create` made or found, as
    /// [`Channel::worktree`] names it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub worktree: Option<String>,
    /// The channel `channel.create` made, by [`Channel::id`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub channel: Option<String>,
    /// The agent `session.start` started, as a session's
    /// [`Agent::id`] names it once the session is listed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub agent: Option<String>,
    /// The `terminal.history` result.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub history: Option<Box<TerminalHistory>>,
    /// The `work.pull_request` result.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pull_request: Option<Box<PullRequestPage>>,
    /// The `work.changes` result.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub changes: Option<Box<WorkChanges>>,
    /// The `work.next` result.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub next: Option<Box<WorkNext>>,
    /// The `work.merge_question` result.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub merge: Option<Box<MergeOffer>>,
    /// What `work.commit`, `work.push`, `work.open_pull_request` or
    /// `work.merge` did.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub done: Option<Box<WorkDone>>,
    /// The `work.stewarding`, `work.steward` or `work.unsteward` result.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stewarding: Option<Box<Stewarding>>,
    /// The `history.search` result.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub saved: Option<Box<SavedConversations>>,
    /// The `accounts.read` or `accounts.set_default` result.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub accounts: Option<Box<Accounts>>,
    /// The `limit.read` or `limit.change` result.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub limit: Option<Box<LimitWait>>,
    /// How many bytes of a file `file.resume` found.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub received: Option<u64>,
    /// The `message.outcome` result.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub message: Option<MessageOutcome>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Welcome {
    /// The API version both sides now speak.
    pub api: u32,
    /// The cagents release serving the bridge.
    pub server_version: String,
    /// The computer's host name, for telling paired computers apart.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub host: Option<String>,
    /// The server supports the transcript detail and image attachment ops.
    /// Kept for phones from before [`Welcome::features`]; it is set exactly
    /// when `features` holds [`Feature::ConversationDetails`].
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub conversation_details: bool,
    /// The optional capabilities this server serves. A client shows a
    /// control only when the feature behind it is here; a server from before
    /// this field sends none.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub features: Vec<Feature>,
    /// How this computer signs its pushes, when it serves
    /// [`Feature::PushWake`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub push: Option<PushKey>,
    /// Features this computer serves but this phone's pairing doesn't allow,
    /// such as [`Feature::StartWork`] for a phone paired before it existed.
    /// None of these is in [`Welcome::features`]; pairing the phone again on
    /// the computer allows them.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub withheld: Vec<Feature>,
    /// Names what this connection's messages are sent to, for a later
    /// `message.outcome`, which hands it back as it is. Under
    /// [`Feature::MessageKeys`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub service: Option<String>,
    /// Unix milliseconds on the computer's clock as it answered, which every
    /// moment it sends is on, so that a phone whose own clock is off still
    /// says rightly how long until one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub now: Option<u64>,
    /// The person's other computers that let this phone in when it was paired
    /// with this one, for it to connect to as computers of its own. Not all
    /// it knows: one missing here says nothing about it.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub computers: Vec<IntroducedComputer>,
}

/// Another of the person's computers, which let this phone in when it was
/// paired with the one it is connected to. A phone takes one only when every
/// field is as described, and at most 32 of them.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct IntroducedComputer {
    /// What the paired computer calls it.
    pub name: String,
    pub user: String,
    /// Its SSH port, never 0.
    pub port: u16,
    /// Its Ed25519 host key's fingerprint, for the phone to pin: `SHA256:`
    /// and 43 characters of base64.
    pub host_key: String,
    /// One to 16 DNS names or IP addresses, in the order to try them.
    pub hosts: Vec<String>,
}

/// The key a phone registers with its push distributor, so that only this
/// computer can push to the endpoint it is given, and what the phone signs
/// to prove which paired phone registers.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PushKey {
    /// The computer's VAPID public key: an uncompressed P-256 point,
    /// base64url without padding.
    pub vapid: String,
    /// 32 random bytes, base64url without padding, new for each
    /// connection, that the phone signs to register or unregister.
    pub challenge: String,
}

/// An optional capability, advertised in [`Welcome::features`].
///
/// A feature may span ops, parameters, fields and changed behaviour of an
/// existing op, which is why a client can't learn it from `unknown_op`. Its
/// meaning never changes once a release advertises it: a capability that
/// must change incompatibly gets a new name, and the server may keep
/// advertising the old one while it still serves it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Feature {
    /// `conversation.output`, `conversation.diff`, `conversation.image`
    /// and `conversation.send_image`.
    ConversationDetails,
    /// The `sessions` event's `projects`, and each session's `project_id`,
    /// `channel`, `worktree` and `waiting_for`: the desktop sidebar's
    /// arrangement of sessions.
    Sidebar,
    /// [`RequestField::choices_only`], saying which fields with choices
    /// also take a typed answer.
    TypedAnswers,
    /// [`Choice::note`] and `conversation.answer`'s `note`: refusing an
    /// approval with a note to the agent.
    ActionNotes,
    /// Each waiting session's `request`: what it asks, in a line.
    RequestSummaries,
    /// A watched conversation's [`ConversationState::controls`] and
    /// [`ConversationState::send_now`], and the `conversation.remove_queued`
    /// and `conversation.send_queued_now` ops.
    QueueControl,
    /// A watched conversation's models and permission modes in its
    /// [`Catalog`], its reasoning level, permission mode and fast mode in
    /// its state, and the ops that change them and
    /// compact it: `conversation.set_model`,
    /// `conversation.set_permission_mode`, `conversation.set_fast_mode` and
    /// `conversation.compact`.
    ChatSettings,
    /// A watched conversation's provider commands and skills in its
    /// [`Catalog`], and `conversation.send` running a message that names a
    /// command and spelling each skill as the provider invokes it.
    SlashCommands,
    /// [`Welcome::push`] and the `notifications.register` and
    /// `notifications.unregister` ops: the computer wakes the phone with a
    /// content-free Web Push when its attention changes.
    PushWake,
    /// Each [`RequestSummary`]'s `id`, `token` and `quick` answers, and the
    /// `request.answer` op, which answers a session's pending request
    /// whether or not the conversation is watched.
    AnswerUnwatched,
    /// The `work.options`, `worktree.create`, `channel.create` and
    /// `session.start` ops: starting work in an open project, as the desktop
    /// does, by creating a channel, optionally in a new worktree, and starting
    /// a chat or terminal agent in it with a first message. Only a phone
    /// paired to allow it may: the computer otherwise lists it in
    /// [`Welcome::withheld`].
    StartWork,
    /// The `conversation.send_images` op: a message with up to
    /// [`MAX_UPLOAD_IMAGES`] PNGs, where `conversation.send_image` sends one.
    MultipleImages,
    /// Each step item's [`Item::step`], each changed file's
    /// [`FileChange::preview`] and [`ConversationState::finished`]: a step
    /// named as the desktop's row names it, what it counts as in its group's
    /// summary, the first lines an edit changed, and how a settled
    /// conversation's last turn ended.
    StepTitles,
    /// The `terminal.history` op and [`TerminalScreen::earlier`]: reading what
    /// a watched terminal agent printed above its screen.
    TerminalHistory,
    /// Choosing what a new agent runs on: each provider's
    /// [`StartOffer::models`] and [`StartProvider::accounts`] in
    /// `work.options`, and the `account` of `session.start`.
    StartChoices,
    /// The `work` event and the `work.watch`, `work.unwatch`,
    /// `work.pull_request`, `work.changes` and `work.file` ops: the branches
    /// and pull requests in progress on the computer, and what each changes.
    Work,
    /// The `work.next`, `work.commit`, `work.push` and
    /// `work.open_pull_request` ops: committing a branch's changes, pushing
    /// them and opening its pull request, each shown before it is done. Only
    /// for a phone paired to allow [`Feature::StartWork`], and withheld with
    /// it.
    Publish,
    /// The `work.merge_question` and `work.merge` ops: merging a pull
    /// request, with all that stands against it shown first. Only for a phone
    /// allowed to, and otherwise in [`Welcome::withheld`].
    Merge,
    /// The `work.stewarding`, `work.steward` and `work.unsteward` ops: whether
    /// a listed item is in the queue an automation of the person's works
    /// through, putting it there and taking it off. Only for a phone paired to
    /// allow [`Feature::StartWork`].
    Steward,
    /// The `history.search`, `history.reopen` and `history.resume` ops:
    /// finding a conversation the computer's providers keep and going on with
    /// it. The last two are for a phone paired to allow
    /// [`Feature::StartWork`].
    History,
    /// The `accounts.read` op, for a phone paired to allow
    /// [`Feature::StartWork`], and each [`Session::limit`]: what the
    /// computer's accounts have left, and which agents ran out.
    Usage,
    /// The `limit.read` and `limit.change` ops: how a conversation that ran
    /// out of usage goes on. The last is for a phone paired to allow
    /// [`Feature::StartWork`].
    LimitWaits,
    /// The `accounts.set_default` op, for a phone paired to allow
    /// [`Feature::StartWork`], with [`Accounts::revision`],
    /// [`AccountProvider::shells`] and each [`AccountUsage::id`]: choosing the
    /// account new agents start on.
    AccountDefault,
    /// The `file.stage`, `file.discard` and `conversation.send_files` ops: a
    /// message with files that aren't images, such as a log or a PDF.
    AttachFiles,
    /// The `file.resume` op: a file whose connection ended before it was
    /// whole goes on from what the computer has, for a day.
    ResumeUploads,
    /// [`Welcome::service`], the messages' `key` and the `message.outcome`
    /// op: finding out what became of a message whose answer was lost.
    MessageKeys,
    /// The `session.start_attached` op, for a phone paired to allow
    /// [`Feature::StartWork`]: images and files with a new agent's first
    /// message.
    StartAttachments,
    /// The `work.commands` op, for a phone paired to allow
    /// [`Feature::StartWork`]: the slash commands and skills a new chat can
    /// begin with.
    StartCommands,
    /// Each [`Item::pictures`], and `conversation.image`'s `picture`: the
    /// pictures an answer shows and those an agent's tools returned, with
    /// their sizes, so they show in place.
    Pictures,
    /// A feature from a newer server.
    #[serde(other)]
    Unknown,
}

/// One bounded detail page. Omit `cursor` for the first request and echo
/// `next` on the next request for the same detail. When absent, the page
/// completes the read.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DetailPage {
    #[serde(flatten)]
    pub body: DetailBody,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub next: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum DetailBody {
    Output {
        text: String,
    },
    Diff {
        patches: Vec<DiffPart>,
    },
    Image {
        base64: String,
    },
    /// Why a changed file has no patch to show, such as one that isn't text,
    /// in words for the person. Only `work.file` answers with it.
    Note {
        text: String,
    },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DiffPart {
    pub item: String,
    pub text: String,
    pub offset: usize,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Error {
    pub code: ErrorCode,
    /// Written for the person using the phone.
    pub message: String,
    /// Where the client can open the conversation for an already-running command.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub open_url: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ErrorCode {
    /// The line isn't a well-formed message.
    BadRequest,
    /// No API version is common to both sides; the server closes after this.
    UnsupportedApi,
    /// The server doesn't know this request's `op`.
    UnknownOp,
    /// The session, the notice or what is read no longer exists.
    NotFound,
    /// The request needs a `conversation.watch` of that session first.
    NotWatching,
    /// The session can't be watched, such as a provider running in a terminal.
    NotWatchable,
    /// cagents refused, such as an agent another session owns.
    NotAllowed,
    /// cagents can't do it now; trying again later may work.
    Unavailable,
    Internal,
    DaemonUnavailable,
    UnknownRepository,
    AlreadyRunning,
    ConfirmationRequired,
    PeerScopeRefused,
    CommandChanged,
    /// The computer may or may not have done it, as when the session took an
    /// answer without confirming it in time. Read the state again rather
    /// than repeating the request. `request.answer` reports it, as do
    /// `work.commit`, `work.push` and `work.open_pull_request`, and so do
    /// `worktree.create`, `channel.create` and `session.start`, which can be
    /// repeated as they were: the same branch, channel ID or
    /// `idempotency_key` makes nothing twice.
    OutcomeUnknown,
    /// The agent was accepted but couldn't start, for the reason in the
    /// message. The same `idempotency_key` answers this again; starting again
    /// takes a new one.
    StartFailed,
    #[serde(other)]
    Unknown,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "event", content = "data", rename_all = "snake_case")]
pub enum Event {
    Sessions(Sessions),
    Conversation(Box<ConversationUpdate>),
    /// A watched conversation can no longer be followed: it closed, or its
    /// provider was replaced. The watch has ended.
    ConversationEnded {
        session: String,
        message: String,
    },
    Notifications(Notifications),
    Work(Work),
    TerminalScreen(TerminalScreen),
    TerminalEnded(TerminalEnded),
    /// All of [`Welcome::computers`] as they now are, once that changed.
    Computers {
        computers: Vec<IntroducedComputer>,
    },
    /// The bridge is about to exit, such as when the daemon stops or is
    /// updated. Reconnecting starts a bridge of the new version.
    Closing {
        message: String,
    },
}

// ---------------------------------------------------------------------------
// Saved commands
// ---------------------------------------------------------------------------

/// Forge identifiers supplied by a client. The daemon fetches any additional
/// pull request or issue data itself.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CommandSubject {
    pub host: String,
    pub owner: String,
    pub repo: String,
    pub kind: CommandSubjectKind,
    pub number: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CommandSubjectKind {
    PullRequest,
    Issue,
    #[serde(other)]
    Unknown,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CommandSummary {
    pub id: String,
    pub revision: u64,
    pub name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    pub accepts: CommandAccepts,
    /// A prompt for the person's input when the command needs it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub input: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CommandAccepts {
    Nothing,
    PullRequest,
    Issue,
    #[serde(other)]
    Unknown,
}

// ---------------------------------------------------------------------------
// Sessions
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Sessions {
    /// Every session the daemon hosts, whoever started it.
    pub sessions: Vec<Session>,
    /// The computer's open projects and their channels, in the order its
    /// desktop sidebar lists them. A session names its channel in `channel`
    /// and its project in `project_id`. Absent from a server that predates
    /// it, which an app tells apart from a computer with no projects.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub projects: Option<Vec<Project>>,
}

/// A project open on the computer, as its desktop sidebar lists it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Project {
    /// Stable for the project; sessions name it in `project_id`.
    pub id: String,
    pub name: String,
    /// In the sidebar's order: the person's arrangement, else newest first.
    pub channels: Vec<Channel>,
}

/// A channel of a project: a named place its sessions are grouped in.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Channel {
    /// Sessions in the channel name it in `channel`.
    pub id: String,
    /// Empty until the channel is named.
    pub title: String,
    /// The linked worktree the channel works in, by its branch, or by its
    /// directory's name when no branch is checked out there. Absent for the
    /// project's main checkout.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub worktree: Option<String>,
}

/// What a project offers to start, as `work.options` answers.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StartOptions {
    /// The providers an agent can start on, in the order the desktop lists
    /// them. Empty when none is turned on and installed.
    pub providers: Vec<StartProvider>,
    /// The [`StartProvider::id`] a new agent starts on unless the person
    /// chooses another, as on the desktop.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub default_provider: Option<String>,
    /// Why `default_provider` isn't the one the person chose for new chats,
    /// as a sentence to show until they choose. Absent when it is, and from
    /// an older server.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub default_provider_replaced: Option<String>,
    /// The project is a Git repository, so `worktree.create` can make a
    /// worktree for it and a channel can work in one.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub can_create_worktrees: bool,
    /// The project's linked worktrees that are on disk, as
    /// [`Channel::worktree`] names them, for `channel.create`.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub worktrees: Vec<String>,
}

/// A provider an agent can start on, with what it can start as.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StartProvider {
    /// As [`Session::provider`] names it, such as `claude`.
    pub id: String,
    /// Such as `Claude Code`.
    pub label: String,
    /// The surfaces `session.start` can start it on.
    pub surfaces: Vec<Surface>,
    /// What it can start with when the start names no account.
    #[serde(flatten)]
    pub offer: StartOffer,
    /// The provider's accounts on the computer, in the order the desktop
    /// lists them. Empty where there are fewer than two to choose from, and
    /// from a server without [`Feature::StartChoices`].
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub accounts: Vec<StartAccount>,
    /// The [`StartAccount::id`] an agent runs on, and stays on, when the
    /// start names none: the one the person chose for the project. Absent
    /// beside `accounts` when the computer picks one as the agent starts,
    /// and can move a Claude or Codex agent to another between turns.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub default_account: Option<String>,
    /// Without `default_account`, the [`StartAccount::id`] the computer
    /// picks for as long as that account can take work: the person's default
    /// for the provider. Absent when they have none, and the computer
    /// compares the accounts.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub preferred_account: Option<String>,
}

/// What an agent can start with, and what the desktop would start it with.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct StartOffer {
    /// The permission modes it can start in, in its picker's order, without
    /// those policy on the computer forbids. Empty when the provider takes
    /// none.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub permission_modes: Vec<PermissionMode>,
    /// The [`PermissionMode::id`] the desktop would start a new
    /// conversation in: the one chosen for this provider's new chats, or the
    /// nearest stricter one where that isn't offered. One only used last, not
    /// set as the default, is left out where it lets the agent edit or run
    /// commands without asking. With none chosen, Codex's read-only mode
    /// where it is known to start in that. Absent leaves it to the provider,
    /// unless `must_choose_permission_mode`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub default_permission_mode: Option<String>,
    /// Why `default_permission_mode` isn't the one chosen, as a sentence to
    /// show until the person chooses a mode. Absent when it is, and from an
    /// older server.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub permission_mode_replaced: Option<String>,
    /// The chosen mode isn't offered and neither is a stricter one, so the
    /// person has to choose before a start is sent. The computer refuses one
    /// that names no `permission_mode` only where the chosen mode is a
    /// default they set.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub must_choose_permission_mode: bool,
    /// The models it can start on, as the provider last listed them. Empty
    /// while the computer hasn't seen its list, and from a server without
    /// [`Feature::StartChoices`].
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub models: Vec<ModelChoice>,
    /// The [`ModelChoice::id`] among `models` an agent runs on when the
    /// start names no model, where the provider says.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub default_model: Option<String>,
    /// The model the desktop would start a new conversation on: the one
    /// last chosen for this provider, while the provider still lists it, by
    /// its ID. Absent leaves it to the provider.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    /// The reasoning effort the desktop would start [`StartOffer::model`]
    /// at: the one last chosen, while the model is known to take it. Only
    /// with `model`. Absent leaves it to the provider.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reasoning: Option<String>,
    /// Why `model` is absent though the person chose one for this provider's
    /// new chats, as a sentence to show until they choose a model. Absent
    /// otherwise, and from an older server.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model_replaced: Option<String>,
}

/// An account an agent can start on.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StartAccount {
    /// What `session.start` names.
    pub id: String,
    /// What the desktop calls it: the name the person gave it, or else the
    /// address it is signed in as.
    pub label: String,
    /// Such as `Max 20x`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub plan: Option<String>,
    /// How much of its allowance is left, where the computer has read it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub allowance: Option<Allowance>,
    /// It has run out: the provider takes no more work until it resets.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub limited: bool,
    /// It needs signing in again on the computer before it can work.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub signed_out: bool,
    /// Why no allowance is shown, when the account is neither limited nor
    /// signed out. Absent when an allowance is shown, when the account is
    /// limited or signed out, or from an older server.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub usage_state: Option<UsageState>,
    /// What an agent on it can start with. Absent when that is the same as
    /// the provider's own [`StartProvider::offer`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub offer: Option<StartOffer>,
}

/// Why a [`StartAccount`] has no allowance figure to show.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum UsageState {
    /// The computer hasn't read its usage yet.
    Unread,
    /// The computer couldn't read its usage.
    Unavailable,
    /// Its provider doesn't report usage limits.
    Unreported,
    /// A state from a newer server.
    #[serde(other)]
    Unknown,
}

/// The limit an account is closest to.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Allowance {
    /// The limit's name, such as `Weekly`.
    pub label: String,
    /// What is left of it, from 0 to 100, rounded down.
    pub left_percent: u8,
    /// Unix milliseconds at which it resets, where the provider said.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub resets_at: Option<u64>,
}

/// A provider conversation: a native chat, or a provider CLI in a terminal.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Session {
    /// Addresses this session until it exits.
    pub id: String,
    /// Stable across the session's relaunches, which get a new `id`.
    pub lineage: String,
    pub surface: Surface,
    /// The provider's command name, such as `claude` or `codex`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub provider: Option<String>,
    /// The provider's display name, such as `Claude Code`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub provider_label: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    /// The open project's display name.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub project: Option<String>,
    /// The project the session works in, as [`Project::id`] names it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub project_id: Option<String>,
    /// The channel the session is shown in, as [`Channel::id`] names it.
    /// Its project may differ from `project_id` when a session was moved
    /// to another project's channel.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub channel: Option<String>,
    /// The linked worktree containing `directory`, named as
    /// [`Channel::worktree`] is. Absent in the project's main checkout.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub worktree: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub directory: Option<String>,
    pub activity: Activity,
    /// What a `waiting` session waits for, when its provider says.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub waiting_for: Option<WaitingFor>,
    /// What goes on while the agent does nothing itself, in words for a
    /// person: what it left running, as `Waiting for a background command:
    /// cargo build`, or that it runs again, as `Runs again by itself`.
    /// `activity` is `working` while its own work waits for that, and `idle`
    /// once it finished otherwise.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub background: Option<String>,
    /// What the agent is doing where `activity` alone would mislead. Show it
    /// in place of `activity`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub standing: Option<Standing>,
    /// What a `waiting` session's request asks, when the computer can say
    /// in a line.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub request: Option<RequestSummary>,
    /// Where to decide what a `waiting` session asked to save or schedule, and
    /// what that is, as `Decide on your computer: Save the command “Release
    /// notes”`. Show it as it is: no `request` goes with it, and only the
    /// computer's window decides it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub saved_request: Option<String>,
    /// The provider has exited; its conversation may still be readable.
    pub exited: bool,
    /// The provider's last reported failure, such as a usage limit.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub failure: Option<String>,
    /// The usage limit that keeps it from going on. Under
    /// [`Feature::Usage`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub limit: Option<SessionLimit>,
    /// Unix milliseconds of the conversation's last saved activity.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub active_at: Option<u64>,
    /// Present when the session is a delegated agent.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub agent: Option<Agent>,
    /// Whether `conversation.watch` can follow it.
    pub watchable: bool,
    /// Whether `terminal.watch` can follow this session's screen.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub terminal_watchable: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Surface {
    Chat,
    Terminal,
    #[serde(other)]
    Unknown,
}

/// What a conversation is doing.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Activity {
    Idle,
    Working,
    /// It needs the person: an approval, a question, or its turn ended
    /// waiting for an answer.
    Waiting,
    #[serde(other)]
    Unknown,
}

/// What an agent is doing that [`Activity`] has no word for. `activity` keeps
/// saying the nearest it has, for apps from before this.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Standing {
    /// Its provider is coming up.
    Starting,
    /// At work still, on a turn it was asked to stop.
    Stopping,
    /// Its work waits for something it runs in the background.
    Background,
    /// It finished and left something running.
    LeftRunning,
    /// It finished and runs again by itself.
    Scheduled,
    /// A usage limit stops it.
    Limited,
    /// Its last run went wrong, and it was not tried again since.
    Failed,
    /// Its provider ended by itself.
    Crashed,
    /// The computer or cagents went down while it was at work.
    CutOff,
    /// The computer lost touch with it. It may be at work all the same.
    NotConnected,
    /// `activity` says all this app can know.
    #[serde(other)]
    Unknown,
}

/// A waiting session's pending request in a line, such as the question it
/// asks, or the tool it would run and what on: `Bash: cargo test`,
/// `Edit src/lib.rs`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RequestSummary {
    pub kind: RequestKind,
    /// Plain text, one line of at most 160 characters, cut with an ellipsis.
    pub summary: String,
    /// The request's ID in its conversation, as a watched conversation's
    /// [`PendingRequest`] names it. Under [`Feature::AnswerUnwatched`].
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub id: String,
    /// Names exactly this request, for `request.answer`: a request the
    /// agent changes or asks again gets a new one. Under
    /// [`Feature::AnswerUnwatched`].
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub token: String,
    /// The answers the computer offers in one tap, given only when
    /// `summary` shows the whole request: allowing an approval once and
    /// refusing it, or each of a question's few short choices. Under
    /// [`Feature::AnswerUnwatched`].
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub quick: Vec<QuickAnswer>,
}

/// An answer to a pending request that needs nothing but a tap, sent
/// as is with `request.answer`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct QuickAnswer {
    /// What its button says, such as `Allow once` or a choice's label.
    pub label: String,
    pub action: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub answers: Vec<FieldAnswer>,
    /// Whether it turns the request down.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub declines: bool,
}

/// What a waiting session needs from the person.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WaitingFor {
    /// To allow or refuse an action.
    Approval,
    /// To answer a question.
    Question,
    /// To review the plan it made.
    Plan,
    #[serde(other)]
    Unknown,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Agent {
    pub id: String,
    pub owner: AgentOwner,
    /// The owning session's lineage, when `owner` is `session`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub owner_lineage: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub run: Option<RunState>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AgentOwner {
    /// Started by the person, from the command line.
    User,
    /// Started by another session.
    Session,
    Automation,
    #[serde(other)]
    Unknown,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RunState {
    Accepted,
    Running,
    Waiting,
    Succeeded,
    Failed,
    Cancelled,
    Interrupted,
    #[serde(other)]
    Unknown,
}

// ---------------------------------------------------------------------------
// Terminals
// ---------------------------------------------------------------------------

/// One read-only terminal viewport. Each event replaces the previous screen.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TerminalScreen {
    pub session: String,
    pub activity: Activity,
    /// Unix milliseconds of the last observed output.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_output_at: Option<u64>,
    /// The host's terminal dimensions, even if the payload was clipped.
    pub columns: u16,
    pub rows: u16,
    /// Visible text rows from top to bottom, retaining the newest rows when capped.
    pub lines: Vec<String>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub clipped: bool,
    /// Whether `terminal.history` has rows above these. A program that draws
    /// the whole screen itself keeps none.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub earlier: bool,
}

/// Rows a terminal printed, from top to bottom, as they stood when read.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TerminalHistory {
    pub columns: u16,
    pub lines: Vec<String>,
    /// Where these start, while there are more above: what to send as
    /// [`Call::ReadTerminalHistory::above`] for the page that ends there, on
    /// this connection or a later one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub above: Option<String>,
}

/// What a `history.search` found, the best match first, or the newest.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct SavedConversations {
    pub conversations: Vec<SavedConversation>,
    /// Whether more matched than these and those `from` skipped.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub more: bool,
    /// Whether the computer is still reading its histories, so that asking
    /// again may find more, or a better match.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub reading: bool,
    /// Why the search didn't look through everything that was said, so that
    /// what matches may be missing. Absent when it did, for a search of no
    /// words, and from a computer from before it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub unsearched: Option<Unsearched>,
}

/// Why a `history.search` didn't look through everything that was said. Each
/// passes: asked again after a pause, it may find more.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Unsearched {
    /// Much of it is still to be read for the first time, which can take the
    /// computer many minutes.
    Reading,
    /// Only the latest is still to be read, which takes a moment.
    Latest,
    /// Some of it couldn't be read, or not in the time a search has.
    Partly,
    /// None of it could be searched.
    Failed,
    #[serde(other)]
    Unknown,
}

/// A conversation a provider keeps in its history on the computer.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SavedConversation {
    /// Names it to `history.resume`. A client keeps it as it is.
    pub id: String,
    /// As [`Session::provider`] and [`Session::provider_label`].
    pub provider: String,
    pub provider_label: String,
    /// What the person or the provider named it, or its first message; empty
    /// when it has none of these.
    pub title: String,
    /// The open project it ran in: its name, and its [`Project::id`].
    pub project: String,
    pub project_id: String,
    /// As [`Session::worktree`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub worktree: Option<String>,
    /// The Git branch it was last on.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub branch: Option<String>,
    /// Unix milliseconds.
    pub updated_at: u64,
    /// Messages the person wrote and replies the provider gave.
    pub messages: u32,
    /// The model it last ran on, as people call it, such as `Opus 5.6`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    /// The start of the last message of each.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_prompt: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_reply: Option<String>,
    /// What was said around a word of the query that isn't in the title or
    /// the place.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub passage: Option<String>,
    /// The session that has it open. One that isn't in the `sessions` event
    /// has stopped, and `history.reopen` reopens it unless `unavailable` says
    /// otherwise.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session: Option<String>,
    /// Why it can't go on, for the person, such as a folder that is gone.
    /// With `session`, why it can't once that session has stopped.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub unavailable: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TerminalEnded {
    pub session: String,
    pub message: String,
}

// ---------------------------------------------------------------------------
// Conversations
// ---------------------------------------------------------------------------

/// A change to a watched conversation. A client keeps the items by `id` and
/// shows them in `order`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ConversationUpdate {
    pub session: String,
    /// Replace everything held for this conversation: `items` is the whole
    /// window and `order` is present.
    pub reset: bool,
    /// An exact presentation that may acknowledge attention after it is displayed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub read_checkpoint: Option<String>,
    /// The conversation's current state, sent whole with every update.
    pub state: ConversationState,
    /// Every item's ID in display order, when it changed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub order: Option<Vec<String>>,
    /// Items that are new or changed, replacing any held under their ID.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub items: Vec<Item>,
    /// Text streamed onto held text items.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub appends: Vec<TextAppend>,
    /// What the conversation offers to switch to and run, with `reset` and
    /// whenever it changes; a client keeps the last one a watch sent. Sent
    /// under [`Feature::ChatSettings`] or [`Feature::SlashCommands`], with
    /// the parts each covers.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub catalog: Option<Catalog>,
}

/// The choices a conversation offers, as [`ConversationUpdate::catalog`], or
/// those a new one can begin with, as [`Reply::catalog`].
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Catalog {
    /// The models the person can switch to, when the provider lets them;
    /// [`ConversationState::model`] names the current one by
    /// [`ModelChoice::id`]. Under [`Feature::ChatSettings`].
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub models: Vec<ModelChoice>,
    /// The permission modes the person can switch to, in the provider's
    /// order. Under [`Feature::ChatSettings`].
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub permission_modes: Vec<PermissionMode>,
    /// The provider's slash commands, which `conversation.send` runs. Under
    /// [`Feature::SlashCommands`].
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub commands: Vec<SlashCommand>,
    /// The skills the provider loads when a message names them by
    /// [`Skill::invocation`]. Under [`Feature::SlashCommands`].
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub skills: Vec<Skill>,
}

/// More text for a held [`ItemBody::Text`] item.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TextAppend {
    pub id: String,
    /// The held text's length in UTF-16 code units, as a check. A client
    /// whose copy differs has missed something and should watch again.
    pub offset: u64,
    pub text: String,
    /// The item's new [`Item::at`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub at: Option<u64>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ConversationState {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    pub activity: Activity,
    /// What goes on while the agent does nothing itself, as
    /// [`Session::background`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub background: Option<String>,
    /// As [`Session::standing`], of what the conversation itself shows:
    /// `starting`, `stopping`, `failed`, or what goes on in the background.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub standing: Option<Standing>,
    /// A turn is running.
    pub busy: bool,
    /// The provider takes messages now.
    pub ready: bool,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub can_attach_image: bool,
    pub exited: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    /// Why the conversation is shown read-only, when it is.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub read_only: Option<String>,
    /// Older items exist beyond the window; `conversation.load_earlier`
    /// fetches them.
    pub has_earlier: bool,
    /// Newer items exist beyond the window, whose last item says so. A
    /// computer that sends this takes `conversation.latest`, which shows them.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub has_later: bool,
    pub loading_earlier: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    /// What the conversation is waiting for the person to decide.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub requests: Vec<PendingRequest>,
    /// Messages held until the running turn can take them.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub queued: Vec<QueuedMessage>,
    /// The plan the conversation is working to, newest only. Empty once a
    /// later turn has put it away, as the desktop does.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub plan: Vec<PlanStep>,
    /// Agents this conversation started.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub subagents: Vec<Subagent>,
    /// What the conversation's provider lets the person do with a message
    /// while a turn runs, and with what is queued. Sent under
    /// [`Feature::QueueControl`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub controls: Option<Controls>,
    /// How the last `conversation.send_queued_now` stands, while it matters.
    /// Sent under [`Feature::QueueControl`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub send_now: Option<SendNow>,
    /// The current reasoning level, one of the current model's
    /// [`ModelChoice::reasoning`] in [`ConversationUpdate::catalog`]. Sent
    /// under [`Feature::ChatSettings`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reasoning: Option<String>,
    /// The current permission mode by [`PermissionMode::id`] in
    /// [`ConversationUpdate::catalog`], when the provider has said. Sent under [`Feature::ChatSettings`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub permission_mode: Option<String>,
    /// The provider's fast mode, when it has one. Sent under
    /// [`Feature::ChatSettings`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fast_mode: Option<FastMode>,
    /// How the last turn ended and when, once the conversation is at rest:
    /// what closes the desktop's transcript, "Finished 5 min ago". Sent under
    /// [`Feature::StepTitles`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub finished: Option<TurnEnd>,
    /// Last work in the newest exchange, in Unix milliseconds, when the chat
    /// is at rest but nobody saw a turn end. Absent on older computers.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_active: Option<u64>,
}

/// How a settled conversation's last turn ended, as
/// [`ConversationState::finished`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct TurnEnd {
    pub outcome: TurnOutcome,
    /// Unix milliseconds when it ended.
    pub at: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TurnOutcome {
    Finished,
    /// An ordinary finish beside an error that still stands.
    FinishedWithError,
    /// The person stopped it.
    Stopped,
    Failed,
    /// It ended without its provider saying how; also what a client reads
    /// an outcome from a newer server as.
    #[serde(other)]
    Unknown,
}

/// What a conversation's provider supports, as [`ConversationState::controls`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct Controls {
    /// A message sent with [`SendMode::Steer`] reaches the running turn.
    #[serde(default)]
    pub steer: bool,
    /// A message sent with [`SendMode::Queue`] waits for the turn to end.
    #[serde(default)]
    pub queue: bool,
    /// `conversation.remove_queued` can take a queued message back.
    #[serde(default)]
    pub remove_queued: bool,
    /// `conversation.send_queued_now` can be asked for now: the provider
    /// would take the queue into the running turn, or, holding it after a
    /// stop, start a turn with it, and something is queued that no earlier
    /// request is still carrying or was declined for.
    #[serde(default)]
    pub send_queued_now: bool,
    /// `conversation.compact` can summarise the history.
    #[serde(default)]
    pub compact: bool,
}

/// What became of the last request to send the queued messages now.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SendNow {
    /// The provider hasn't yet said how the turn makes way.
    Requested,
    /// The running turn takes the messages in without stopping.
    Delivering,
    /// The turn couldn't take them in, so it stopped and they start the next.
    Stopped,
    /// No message could go early. The queue keeps its original timing.
    Declined,
    #[serde(other)]
    Unknown,
}

/// A model a conversation can switch to, or an agent start on.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ModelChoice {
    /// What `conversation.set_model` and `session.start` name.
    pub id: String,
    pub label: String,
    /// The reasoning levels it offers, lowest first; empty when it offers no
    /// choice of level.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub reasoning: Vec<String>,
    /// The one of `reasoning` it runs at unless another is chosen, where
    /// the provider says. Only in [`StartOffer::models`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub default_reasoning: Option<String>,
    /// The [`ModelChoice::id`] of the alias in the same list that this dated
    /// model repeats under the same name, such as `claude-opus-4-5` for
    /// `claude-opus-4-5-20251101`. Clients hide a marked model unless the chat
    /// or choice uses it, in which case they hide the alias instead.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub repeats: Option<String>,
}

/// A permission mode, named and described as the desktop names it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PermissionMode {
    /// What `conversation.set_permission_mode` names.
    pub id: String,
    pub label: String,
    /// What the agent may do in it, in a line.
    pub description: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FastMode {
    pub state: FastModeState,
    /// Why it can't be turned on, in words for the person, when only the
    /// provider can change that. Turning it off is always possible.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub disabled_reason: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FastModeState {
    Off,
    On,
    /// On, but resting after heavy use; it resumes by itself.
    Cooldown,
    #[serde(other)]
    Unknown,
}

/// A provider command, run by sending `/` and its name with `conversation.send`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SlashCommand {
    /// Without the leading `/`.
    pub name: String,
    pub description: String,
}

/// A skill the provider loads when a message names it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Skill {
    pub name: String,
    pub description: String,
    /// How a message names it, such as `/review` or `$review`. A message
    /// that starts with it loads it with every provider.
    pub invocation: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct QueuedMessage {
    pub id: String,
    pub text: String,
    /// The names of files that go with it. `text` names its images itself.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub files: Vec<String>,
    /// Already sent into the running turn, for the agent to read at its next
    /// step: it can no longer be removed, and Send now does not count it.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub with_agent: bool,
    /// Absent on older computers. This says when a message goes. Only
    /// `with_agent` says whether the computer has already handed it over.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub timing: Option<QueueTiming>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum QueueTiming {
    NextStep,
    NextTurn,
    AfterCompaction,
    /// A stop or refusal left the message waiting for the person to send it.
    Held,
    #[serde(other)]
    Unknown,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PlanStep {
    pub text: String,
    pub status: PlanStatus,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PlanStatus {
    Pending,
    Active,
    Done,
    #[serde(other)]
    Unknown,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Subagent {
    pub id: String,
    /// The provider's agent type, such as `Explore`.
    pub kind: String,
    pub description: String,
    pub status: ToolStatus,
    pub waiting: bool,
}

/// An approval, a question, or a consent the provider asks the person for.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PendingRequest {
    pub id: String,
    pub kind: RequestKind,
    pub title: String,
    pub description: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub fields: Vec<RequestField>,
    /// The decisions offered. There is no implicit default: an approval is
    /// given only by choosing one.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub actions: Vec<Choice>,
    /// What an approval asks, taken apart. `description` still says all of it
    /// in one text, and is the one with the patch. A server from before this
    /// leaves it out, and so does a request that authorizes nothing.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub parts: Option<RequestParts>,
}

/// What an approval asks, in parts to lay out, so that none of it has to be
/// read back out of a text. Every string is plain text.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct RequestParts {
    /// Who asks and what for, as `Codex wants to run a command`; empty for a
    /// plan.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub heading: String,
    /// Why, in the agent's own words; empty when it gave no reason.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub reason: String,
    /// The command to run, or a tool's input, exactly as asked; empty when the
    /// request is about files or permissions alone.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub literal: String,
    /// The path of each file it would change, in the patch's order.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub files: Vec<String>,
    /// What else would happen that the command or the patch doesn't show, a
    /// sentence each.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub notes: Vec<String>,
    /// Facts with a name, such as where a command runs.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub details: Vec<RequestDetail>,
    /// What of the request can't be shown, as a sentence to show with it;
    /// empty when the rest is all of it.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub unshown: String,
    /// The `actions` entry that allows the least, which comes first. Absent
    /// when none is known to be that.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub allows: Option<String>,
    /// `allows` again, when it may be drawn as the main answer. Absent when
    /// something is `unshown`, and then no answer may be.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub main: Option<String>,
    /// The `actions` entry that refuses this request and nothing more.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub refuses: Option<String>,
}

/// A fact about a request, with the name that sets it apart.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RequestDetail {
    pub label: String,
    /// One value to a line.
    pub value: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RequestKind {
    /// Authorize a tool action or more permissions.
    Approval,
    Question,
    Consent,
    #[serde(other)]
    Unknown,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RequestField {
    pub id: String,
    pub label: String,
    pub description: String,
    /// Offered values; free text when empty.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub choices: Vec<Choice>,
    pub multiple: bool,
    /// Don't echo the answer.
    pub secret: bool,
    pub initial: String,
    /// The answer is one of `choices` (or, when `multiple`, some of them)
    /// and nothing else. Otherwise a field with choices also takes an
    /// answer typed in their place. A field without choices takes typed
    /// text whatever this says. Sent under [`Feature::TypedAnswers`]; a
    /// server before it leaves it out.
    #[serde(default)]
    pub choices_only: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Choice {
    pub id: String,
    pub label: String,
    pub description: String,
    /// The action also takes a note the person writes to the agent, such as
    /// why they deny it. Sent under [`Feature::ActionNotes`].
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub note: bool,
}

// ---------------------------------------------------------------------------
// Transcript items
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Item {
    pub id: String,
    pub role: Role,
    #[serde(flatten)]
    pub body: ItemBody,
    /// Unix milliseconds when the item first appeared.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub started_at: Option<u64>,
    /// Unix milliseconds when it last changed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub at: Option<u64>,
    /// What a step's row says it did, for every item but text and
    /// deliveries. Sent under [`Feature::StepTitles`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub step: Option<StepTitle>,
    /// The pictures the item shows: the files on the computer that an
    /// agent's text names as Markdown images, or the one an image item is.
    /// Sent under [`Feature::Pictures`].
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub pictures: Vec<Picture>,
}

/// A picture an [`Item`] shows, to read with `conversation.image`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Picture {
    /// Names it within its item.
    pub id: String,
    /// The image address in the item's text that it stands for, as written
    /// there. Empty for an image item's own.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub address: String,
    /// Its size in pixels as it shows, turned as its file says; 0 when the
    /// computer couldn't tell.
    #[serde(default, skip_serializing_if = "is_zero")]
    pub width: u32,
    #[serde(default, skip_serializing_if = "is_zero")]
    pub height: u32,
    /// Changes when the file does, so a copy kept under it stays right.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub version: String,
    /// The file was written again after the text that shows it.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub changed: bool,
    /// Why it can't be read, in words for the person.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub unavailable: Option<String>,
}

/// A step as the desktop's row names it, "Read src/report.rs", and what it
/// counts as in its group's summary, "Edited 2 files, ran 3 commands".
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StepTitle {
    /// Said as the step stands: "Reading", "Read", "Tried to read". Empty
    /// where the label says it all.
    #[serde(default)]
    pub verb: String,
    #[serde(default)]
    pub label: String,
    /// The label is the path of the one file the step acted on, relative
    /// to the conversation's directory where it lies inside it.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub path: bool,
    pub tally: StepTally,
    /// How many of its tally it counts as: the files an edit names or a
    /// command reads. Absent for one.
    #[serde(default = "one", skip_serializing_if = "is_one")]
    pub count: u64,
}

fn one() -> u64 {
    1
}

fn is_one(count: &u64) -> bool {
    *count == 1
}

/// What a step counts as in its group's summary.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum StepTally {
    /// Changed files: "edited 2 files".
    Edit,
    /// An edit still describing itself: "preparing an edit".
    Preparing,
    /// "ran 3 commands".
    Run,
    /// "read a file".
    Read,
    /// "searched".
    Search,
    /// "listed a directory".
    List,
    /// "searched the web".
    Web,
    /// "used a tool".
    Tool,
    /// "read a skill".
    Skill,
    /// "added context".
    Context,
    /// "viewed an image".
    Image,
    #[serde(other)]
    Unknown,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Role {
    User,
    Assistant,
    System,
    #[serde(other)]
    Unknown,
}

/// What an item previews. `clipped` marks shortened content, and
/// `conversation.output` reads saved output on demand.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum ItemBody {
    Text {
        text: String,
        /// The model's reasoning rather than what it said.
        thinking: bool,
        /// Narration while the turn works, rather than its answer.
        commentary: bool,
    },
    /// A shell command the provider ran.
    Command {
        /// What it was applied to or the provider's summary; may be empty.
        label: String,
        command: String,
        action: CommandAction,
        status: ToolStatus,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        exit_code: Option<i32>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        duration_ms: Option<u64>,
        output: String,
        clipped: bool,
    },
    /// Edits the provider made.
    Changes {
        files: Vec<FileChange>,
        status: ToolStatus,
    },
    WebSearch {
        query: String,
        results: Vec<SearchResult>,
    },
    /// Any other tool call.
    Tool {
        name: String,
        input: String,
        output: String,
        clipped: bool,
        /// Whether the output preview is clipped independently of the input.
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        output_clipped: bool,
        status: ToolStatus,
    },
    Image {
        description: String,
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        available: bool,
    },
    /// Something delivered to the conversation that the person didn't write:
    /// an agent's report, another session's message, or a notice.
    Delivery {
        delivery: DeliveryKind,
        /// The sender's name; may be empty.
        from: String,
        /// What tells two senders of one name apart, never for display: a
        /// message's sending session as its short ID, or a report's task ID.
        /// Empty when there is none, and absent from older servers.
        #[serde(default, skip_serializing_if = "String::is_empty")]
        sender: String,
        summary: String,
        body: String,
        clipped: bool,
    },
    /// A kind this server can't describe to API version 1.
    #[serde(other)]
    Unknown,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ToolStatus {
    Running,
    Succeeded,
    Failed,
    Denied,
    Stopped,
    /// Stopped with background work of its own still running.
    Waiting,
    /// Superseded, with nothing left to wait for.
    Ended,
    #[serde(other)]
    Unknown,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CommandAction {
    Run,
    Read,
    Search,
    List,
    #[serde(other)]
    Unknown,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FileChange {
    pub path: String,
    pub change: ChangeKind,
    /// The path before a rename.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub from: Option<String>,
    pub added_lines: u64,
    pub removed_lines: u64,
    /// The first changed lines, as the desktop's edit card shows them: each
    /// led by `+` or `-`, without context lines or the indentation each
    /// hunk's lines share, and an empty string between lines from different
    /// hunks. Sent under [`Feature::StepTitles`].
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub preview: Vec<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ChangeKind {
    Added,
    Deleted,
    Updated,
    Renamed,
    #[serde(other)]
    Unknown,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SearchResult {
    pub title: String,
    pub url: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DeliveryKind {
    /// A delegated agent's final report.
    Report,
    /// A message from another session.
    Message,
    /// A provider notice, such as background work finishing or compaction.
    Notice,
    #[serde(other)]
    Unknown,
}

// ---------------------------------------------------------------------------
// Notifications
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Notifications {
    /// Unacknowledged notices, newest first.
    pub notices: Vec<Notice>,
}

/// Something that wants the person's attention, as the desktop would notify.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Notice {
    pub id: String,
    pub kind: NoticeKind,
    /// Whether the notice asks something of the person reading it.
    #[serde(default)]
    pub asks: bool,
    /// A short heading, such as `Agent needs your attention`.
    pub title: String,
    /// The session it is about, when it is about one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session: Option<String>,
    /// The conversation's name.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub conversation: Option<String>,
    /// An excerpt, when the person allows previews.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub preview: Option<String>,
    /// What a `waiting` notice asks for.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub request: Option<RequestKind>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub provider: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum NoticeKind {
    Succeeded,
    Failed,
    Cancelled,
    Waiting,
    ReviewRequested,
    Interrupted,
    MessageReceived,
    AutomationPaused,
    AutomationBlocked,
    NotResumed,
    MergedWorktree,
    #[serde(other)]
    Unknown,
}
