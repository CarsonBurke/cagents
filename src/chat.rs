//! Structured native-agent conversations. Provider JSON stays behind adapters;
//! the UI and daemon exchange bounded, typed messages rather than terminal text.
use crate::agent::{ActivityState, Provider, background::Background};
use crate::model::LaunchRecipe;
use serde::{Deserialize, Serialize};
use std::borrow::Cow;
pub mod acp_levels;
pub mod asked;
pub mod captions;
pub mod claude_login;
pub mod command_reading;
pub mod compose;
#[cfg(any(test, feature = "ui", feature = "test-support"))]
pub mod coordination;
#[cfg(any(test, feature = "ui", feature = "host"))]
pub mod cut_markdown;
pub mod draft_model;
pub mod draft_permission;
pub mod edit_preview;
pub mod failure;
pub mod find;
pub mod fresh;
pub mod harness;
pub mod instructions;
pub mod latest;
pub mod launch_permission;
pub mod managed_permission;
pub mod notification;
#[cfg(any(feature = "ui", feature = "host"))]
pub mod omp_rpc;
pub mod omp_task_result;
pub mod own_window;
pub mod permission_mode;
#[cfg(any(test, feature = "ui", feature = "host", feature = "test-support"))]
pub mod plan;
pub mod presentation;
pub mod pricing;
pub mod prompt_cache;
pub mod quotation;
mod read_only;
pub mod readable;
mod request_answer;
mod request_summary;
pub mod run_again;
pub mod running_commands;
pub mod schedule;
pub mod sent;
#[doc(hidden)]
pub mod shell;
pub mod step_title;
pub mod subject;
pub mod tool_title;
pub mod turn_outcome;
pub mod unanswered;
pub mod unfinished;
pub mod waiting_work;
pub use read_only::ReadOnlyReason;
pub use request_answer::{AnswerError, PlainAnswer, QUICK_CHOICES, QUICK_LABEL_CHARS, QuickAnswer};
pub use request_summary::{
    ApprovalLine, ApprovalTarget, CLAUDE_QUESTION_WAITING, CLAUDE_SINGLE_QUESTION_WAITING,
    CODEX_OPTIONAL_QUESTION, CODEX_QUESTION_WAITING, CONFIRM, QUESTION_WAITING, RequestReading,
    RequestSummary, SUMMARY_CHARS, is_claude_question_waiting, redact_credentials, runs_commands,
};
pub use schedule::{Schedule, ScheduledJob, Wakeup};
pub use subject::{Detail, Subject};

/// Grace periods shared with clients that must wait for confirmed teardown.
pub const INTERRUPT_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(30);
pub const TERMINATE_GRACE: std::time::Duration = std::time::Duration::from_secs(2);

/// Time for each frame of a native holder's startup exchange.
#[cfg(any(feature = "host", target_os = "macos", test))]
pub const NATIVE_HOLDER_START_IO_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(30);

#[cfg(any(
    feature = "ui",
    all(any(test, feature = "test-support"), feature = "host")
))]
pub mod client;
mod continuity;
pub mod draft_commands;
#[cfg(any(feature = "ui", feature = "host"))]
pub mod skills;
#[allow(unused_imports)]
use continuity::*;
pub use continuity::{
    OwnedCodexListener, is_account_recovery, is_confirmed_identity_update,
    is_first_stable_identity_update, is_prepared_resume, is_retained_resume_commit,
    is_retained_resume_successor, is_unnamed_successor, is_unstarted_resume_successor,
    is_upgrade_identity_learning, is_upgrade_recovery, recorded_codex_socket,
    requires_uuid_session_id, runs_elsewhere, supports_retained_json_lines, valid_acp_session_id,
    valid_retained_session_id,
};
mod file_change;
#[allow(unused_imports)]
use file_change::*;
pub use file_change::{
    ChangeKind, CommandAction, FileChange, FileChangeKey, FileChangePage, FileChangePatch,
    FileChangeReply, FileChangeSource, FileChangeSummary, FileChangesCoverage, FileChangesSummary,
    FilePatchCursor, LineOrigin, SearchResult,
};
mod session_launch;
#[allow(unused_imports)]
use session_launch::*;
#[cfg(feature = "host")]
pub(crate) use session_launch::{
    ClaudeSandbox, claude_settings_default_mode, claude_settings_sandbox,
};
#[cfg(feature = "host")]
pub use session_launch::{
    antigravity_account_settings, claude_environment_names_mode, claude_own_default_mode,
    managed_claude_attribution, vibe_configured_bypass,
};
pub use session_launch::{
    antigravity_bypasses, antigravity_names_permissions, claude_configured_default_mode,
};
#[cfg(any(feature = "host", feature = "ui"))]
pub use session_launch::{antigravity_configured_bypass, fresh_draft_session, fresh_session};
#[cfg(feature = "host")]
#[doc(hidden)]
pub use session_launch::{claude_launch_homes, claude_permission_settings_files};
mod work_hold;
pub use work_hold::{BackgroundStops, Held, HeldSubagent, WorkHold};

// The ACP adapter puts the permission kind in the option description, since
// option IDs and names are assigned by the provider.
pub const ACP_ALLOW_ONCE_DESCRIPTION: &str = "Allow this time";
pub const ACP_REJECT_ONCE_DESCRIPTION: &str = "Refuse this time";
/// How the description starts of an option an ACP agent keeps past its
/// request, whichever way it answers.
pub const ACP_LASTING_DESCRIPTION: &str = "Remembered after this request";

/// How a label starts for an answer that keeps a rule past its request. What
/// the rule covers follows, in words of the provider's choosing, so what such
/// an answer does is read from its start and never from the rest.
pub const ALLOW_AND_REMEMBER: &str = "Always allow";
pub const DENY_AND_REMEMBER: &str = "Always deny";
/// How a label ends for an answer that lasts until its conversation closes.
pub const FOR_THIS_CHAT: &str = " in this chat";

/// Action IDs that allow an MCP tool past the call Codex asks about: until the
/// conversation closes, and for good.
pub const ALLOW_TOOL_IN_CHAT: &str = "accept-in-chat";
pub const ALLOW_TOOL_ALWAYS: &str = "accept-remember";

/// Whether `choice` is a decision Codex offers with terms, so it does more
/// than answer its request, or one this version doesn't know. Codex's
/// decisions are numbered, and only those are described; one this version
/// can't read has no other sign of it.
pub fn decides_with_terms(choice: &Choice) -> bool {
    choice.id.starts_with("decision-") && !choice.description.is_empty()
}

/// Reserved prefix for daemon-originated sandbox-escape approval request IDs.
/// Prompt-answering automations and `cagents agent answer` never see these
/// requests; only a person's desktop or mobile answer can admit them.
pub const SANDBOX_REQUEST_ID_PREFIX: &str = "cagents:sandbox:";

/// Whether `request_id` names a daemon-originated sandbox-escape approval.
pub fn is_sandbox_request_id(request_id: &str) -> bool {
    request_id.starts_with(SANDBOX_REQUEST_ID_PREFIX)
}

/// Whether answering a request with `action` turns its work down rather than
/// authorizing it.
pub fn declines(action: &str) -> bool {
    matches!(action, "deny" | "decline" | "reject" | "cancel" | "abort")
}

/// Whether `text` is Codex's `/goal` command and leaves no goal to work on:
/// one that pauses, clears or only shows it.
pub fn rests_codex_goal(text: &str) -> bool {
    goal_arguments(text).is_some_and(|arguments| {
        ["", "pause", "clear"]
            .iter()
            .any(|rests| arguments.eq_ignore_ascii_case(rests))
    })
}

/// Whether a provider-level failure requires the reader to renew the login.
/// Only explicit authentication failures qualify: a bare HTTP 401 can describe
/// a tool or service unrelated to the conversation's provider account.
pub fn requires_sign_in(provider: Provider, message: &str) -> bool {
    // An ACP conversation words every sign-in failure the same way, from the
    // protocol's own `auth_required` error.
    if provider.speaks_acp() {
        return message.starts_with(ACP_SIGN_IN_PREFIX);
    }
    if provider == Provider::Claude {
        return claude_login::ClaudeLogin::parse(message)
            .is_some_and(claude_login::ClaudeLogin::renewed_by_sign_in);
    }
    if provider != Provider::Codex {
        return false;
    }
    if let Some((code, _)) = failure::codex_error_parts(message) {
        return code == failure::CodexErrorCode::Unauthorized;
    }
    let lower = message.to_ascii_lowercase();
    [
        "access token could not be refreshed",
        "refresh token has already been used",
        "refresh token has been revoked",
        "refresh token has expired",
        "refresh token is expired",
        "not logged in",
        "authentication required",
    ]
    .iter()
    .any(|phrase| lower.contains(phrase))
        || (["sign in again", "signing in again", "log in again"]
            .iter()
            .any(|phrase| lower.contains(phrase))
            && ["token", "authentication", "logged out"]
                .iter()
                .any(|phrase| lower.contains(phrase)))
}

/// Whether a sign-in failure says that there was a sign-in and it no longer
/// works. Most only say that one is needed, which is as true of an account
/// that never had one. Claude's reports say more, see
/// [`claude_login::ClaudeLogin`].
pub fn sign_in_lapsed(provider: Provider, message: &str) -> bool {
    if provider != Provider::Codex {
        return false;
    }
    // What a check on this computer added isn't the provider's report.
    let message = message
        .split_once(SIGN_IN_VERIFICATION_MARKER)
        .map_or(message, |(original, _)| original);
    let lower = message.to_ascii_lowercase();
    [
        "expired",
        "revoked",
        "already been used",
        "could not be refreshed",
        "logged out",
        "sign in again",
        "signing in again",
        "log in again",
    ]
    .iter()
    .any(|phrase| lower.contains(phrase))
}

/// Whether a sign-in failure comes from an agent that keeps its sign-in where
/// the agents cagents starts can't read it while the desktop keyring is
/// locked: an Antigravity too old to keep it in a file. Signing in again
/// cannot help until it is updated.
pub fn sign_in_needs_update(provider: Provider, message: &str) -> bool {
    provider == Provider::Antigravity
        && message.contains(crate::agent::antigravity::KEYRING_SIGN_IN)
}

/// How an ACP conversation's sign-in failure begins.
pub const ACP_SIGN_IN_PREFIX: &str = "Authentication required";

/// How an ACP conversation's failure begins when the provider refused a
/// turn because the login has no usage allowance, such as Muse's 402 for a
/// login without a subscription. The provider's own reason follows.
pub const ACP_NO_ALLOWANCE_PREFIX: &str = "No usage allowance: ";

/// What the error of a request that Codex refused starts with. A turn it
/// refused never began, so its message isn't in the conversation.
pub const CODEX_REFUSED_PREFIX: &str = "Codex RPC error: ";

/// What stands before the last line a provider printed as an error, in the
/// report of a run that ended because its process did.
pub const LAST_ERROR_OUTPUT: &str = ". Its last error output: ";

/// The provider's reason, when `message` is an ACP conversation's report of
/// a login with no usage allowance: only the adapter's own words begin one.
pub fn no_allowance_reason(provider: Provider, message: &str) -> Option<&str> {
    if !provider.speaks_acp() {
        return None;
    }
    message
        .strip_prefix(ACP_NO_ALLOWANCE_PREFIX)
        .map(str::trim)
        .filter(|reason| !reason.is_empty())
}

const SIGN_IN_VERIFICATION_MARKER: &str = "\nSign-in verification: ";

pub fn sign_in_verification_detail(message: &str) -> Option<&str> {
    message
        .split_once(SIGN_IN_VERIFICATION_MARKER)
        .map(|(_, detail)| detail)
}

pub fn sign_in_verification_failure(failure: &str, detail: &str) -> String {
    let original = failure
        .split_once(SIGN_IN_VERIFICATION_MARKER)
        .map_or(failure, |(original, _)| original);
    let mut chars = detail.chars().map(|character| {
        if character.is_whitespace() {
            ' '
        } else {
            character
        }
    });
    let mut bounded: String = chars.by_ref().take(512).collect();
    if chars.next().is_some() {
        bounded.pop();
        bounded.push('…');
    }
    format!("{original}{SIGN_IN_VERIFICATION_MARKER}{}", bounded.trim())
}

#[cfg(test)]
mod acp_permission_tests;
#[cfg(test)]
mod authentication_tests;

/// Local wall-clock time for a conversation stamp, as `14:32`.
///
/// A transcript is read while the work is happening, so the hour and minute
/// are what place an entry; the date would be noise in a conversation that
/// lasts an afternoon. It is in the reader's own timezone, the only one that
/// answers "when did this happen".
pub fn clock_label(unix_ms: u64) -> String {
    let seconds = i64::try_from(unix_ms / 1000).unwrap_or(i64::MAX);
    local_time(seconds).map_or_else(String::new, |time| time.clock())
}

/// The reader's local calendar position of a unix time.
pub struct LocalTime {
    pub day_of_year: i32,
    /// Years since 1900, as `struct tm` counts them.
    pub year: i32,
    /// Days since Sunday.
    pub weekday: usize,
    /// Months since January.
    pub month: usize,
    pub day: i32,
    pub hour: i32,
    pub minute: i32,
}

impl LocalTime {
    /// The time of day, as `14:32`.
    pub fn clock(&self) -> String {
        format!("{:02}:{:02}", self.hour, self.minute)
    }
}

/// Where `unix_seconds` falls on the reader's local calendar, or `None` for a
/// time the calendar cannot represent.
///
/// It is not asked of the C library: glibc parses the zone's rules again for
/// each time past the changes its file lists, which took an eighth of the
/// work of redrawing a sidebar with scheduled chats.
pub fn local_time(unix_seconds: i64) -> Option<LocalTime> {
    let at = jiff::Timestamp::from_second(unix_seconds)
        .ok()?
        .to_zoned(crate::moment::system_time_zone());
    Some(LocalTime {
        day_of_year: i32::from(at.day_of_year()) - 1,
        year: i32::from(at.year()) - 1900,
        weekday: usize::from(at.weekday().to_sunday_zero_offset().unsigned_abs()),
        month: usize::from((at.month() - 1).unsigned_abs()),
        day: i32::from(at.day()),
        hour: i32::from(at.hour()),
        minute: i32::from(at.minute()),
    })
}

/// Unix milliseconds now, or `None` from a clock set before the epoch.
///
/// The daemon stamps every item it observes with this, and the surface
/// measures how long a stretch of work has been running against it, so both
/// sides have to read the same clock: an elapsed time taken from a different
/// one would report the difference between two clocks rather than the time the
/// agent spent.
pub fn now_ms() -> Option<u64> {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .ok()
        .map(|elapsed| u64::try_from(elapsed.as_millis()).unwrap_or(u64::MAX))
}

mod launch;
#[allow(unused_imports)]
use launch::*;
pub use launch::{
    ANTIGRAVITY_BYPASS, Launch, acp_permission_mode, apply_acp_permission_mode, apply_claude_model,
    apply_claude_permission_mode, apply_native_permission_mode, apply_terminal_permission_mode,
    clear_claude_mode_options, clear_claude_permission_mode,
};

/// What a card is asking the daemon to do with a conversation.
///
/// The distinction is not "spawn or attach": a saved card cannot know which of
/// those is possible, because only the daemon's live proof says whether the
/// incarnation that hosted the conversation is still running. The card states
/// its intent and the connection works out how to honour it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Intent {
    /// Begin this launch. A conversation the launch names by id is resumed by
    /// the provider's own argv rather than by attaching to a daemon writer.
    Start,
    /// Mount the selected saved transcript without launching its provider.
    OpenHistory,
    /// Retry an exact, explicitly requested named launch. Resolve any existing
    /// owner first so a lost start reply cannot create a second provider.
    RetryStart,
    /// Put a saved card back on the conversation it was showing, by whichever
    /// route the live daemon still supports.
    Restore,
    /// Reattach a recovered pane only to an existing daemon-owned chat or its
    /// exact retained history. Failure never prepares or starts a provider.
    RestoreExisting,
    /// Start a new provider on the conversation of a card whose provider
    /// exited, in place of the ended actor the daemon still holds. The daemon
    /// retires that actor and proves it gone before the successor starts, and
    /// nothing it held is resubmitted.
    Resume,
}

/// A conversation that could not be put on screen, and the one thing left that
/// would recover it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StartFailure {
    /// The provider's, the adapter's or the daemon's own words. A card renders
    /// this verbatim, because a summary of a failure the reader has to act on
    /// is worth less than the sentence that named it.
    pub message: String,
    pub recovery: Recovery,
}

/// What the reader can still do about a conversation that did not come back.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Recovery {
    /// The account is unavailable. For an unlisted managed account, the
    /// daemon reports whether its home can be checked for restoration.
    Account(Option<crate::terminal_ipc::RemovedAccount>),
    /// Running the same start again is a real next step, because what refused
    /// it - a stopped daemon, a busy writer, a provider that failed to launch -
    /// can succeed on the next attempt.
    Retry,
    /// The daemon was finishing another operation and refused this start
    /// before admitting it ([`crate::terminal_ipc::DAEMON_BUSY`]). Unlike
    /// [`Self::Retry`], this proves the request changed nothing: the card
    /// keeps whatever it held, including a live conversation an account
    /// switch was about to move, and the same request may be sent again.
    Busy,
    /// The daemon took the connection but did not answer its handshake in
    /// time, so nothing was asked of it. As with [`Self::Busy`], the request
    /// changed nothing and may be sent again, but nothing says the daemon is
    /// finishing another operation: it may be hung.
    /// A send's account switch says so too when it was asked, went unanswered,
    /// and its conversation wasn't found on the other account: what the
    /// original shows then says whether it goes on.
    Unresponsive,
    /// An account switch could not reach a daemon to ask anything of it: the
    /// socket could not be found or connected, the connection closed before
    /// its handshake, or the daemon speaks another protocol. Nothing was
    /// requested, so the conversation it would have moved is untouched.
    /// A restore that reached no daemon says so too: what it waits on is the
    /// daemon, or the device that hosts it, and it is still to be made.
    Unreached,
    /// An attach-only restore reached the device, but no cagents daemon runs
    /// there, as after the device restarted or was updated. Nothing was
    /// started, and attaching again can only find the same: the daemon has
    /// to be started, which only the reader's own Reconnect does.
    DaemonStopped,
    /// The daemon refused an account switch, or the client gave it up before
    /// asking, for the reason the message gives, before anything changed
    /// ([`crate::terminal_ipc::ProtocolErrorCode::NotAdmitted`]). As with
    /// [`Self::Busy`], the conversation it would have moved is untouched.
    NotAdmitted,
    /// The original actor stopped before account history publication failed.
    /// Its exact conversation can be resumed without sending the draft.
    AccountSwitchSourceClosed,
    /// Terminal handoff closed the source, which can be resumed explicitly.
    TerminalHandoffSourceClosed,
    /// The daemon refused this start and reported that repeating it cannot help.
    /// Keep the saved conversation and diagnostic without offering a retry.
    Blocked,
    /// The daemon couldn't rule out an earlier owner. It can check again
    /// after that process ends. Older daemons also report this when they
    /// cannot check until the computer restarts.
    RecheckOwner,
    /// A [`Self::Blocked`] refusal that a restart of this computer lifts: the
    /// daemon cannot prove that an earlier process of this boot no longer
    /// holds the conversation, and a new boot proves every such process gone.
    /// Nothing reopens it before then, so it is offered no retry either.
    AfterRestart,
    /// The daemon has no free resident chat slots. Retrying preserves this
    /// conversation; capacity must become available before it can start.
    Capacity,
    /// The saved conversation cannot be reached by any retry. Only a new
    /// conversation in the same place is left, and the reader has to ask for
    /// it rather than find one started on their behalf.
    ///
    /// Asking for it destroys nothing. A provider keeps one conversation per
    /// file, named after its own identifier, and a new conversation takes a
    /// new identifier and therefore a new file; the session directory is a
    /// multi-conversation store that every native card of the same provider
    /// already shares. What the reader gives up is this card's pointer to the
    /// old conversation, because no surface re-opens a conversation by
    /// identifier afterwards except the Codex binding panel. So a card
    /// offering this says the old conversation isn't deleted and that it will
    /// stop being the way back to it, rather than implying either a deletion
    /// or a round trip that is not there.
    Fresh,
    /// The daemon is still restoring the conversations an update carried
    /// over, or holds that restore for recovery
    /// ([`STARTUP_RECOVERY_REFUSAL`]), and refused this before starting
    /// anything. Nothing about this conversation is wrong: the same request
    /// is admitted once the daemon's startup recovery has finished, which the
    /// client learns by asking the daemon's startup state.
    UpdateRecovery,
    /// The update's restore restarted this conversation, the restart failed,
    /// and the daemon stopped it again ([`UPDATE_RESTART_STOPPED`]). Nothing of
    /// it runs and nothing was resent. Attaching to it again, which is all a
    /// restore does, only meets the same refusal; an explicit start of the
    /// saved conversation reopens it, and the reader has to ask for that.
    UpdateStopped,
    /// The daemon that hosted the saved conversation is gone. The reader can
    /// ask to reopen it after checking for an exact current owner.
    DaemonLost,
}

impl Recovery {
    /// Whether repeating the same start cannot help until something outside
    /// this card changes.
    pub fn is_blocked(self) -> bool {
        matches!(
            self,
            Self::Blocked
                | Self::RecheckOwner
                | Self::AfterRestart
                | Self::UpdateRecovery
                | Self::UpdateStopped
                | Self::DaemonLost
        )
    }
}

/// How long the daemon takes over an automatic account switch, from when it is
/// asked until the conversation has opened on the other account and has the
/// settings it had. The rest of what the client waits for the answer is for
/// closing a process that didn't open it, and for a step that overruns.
pub const ACCOUNT_SWITCH_LIMIT: std::time::Duration = std::time::Duration::from_secs(55);

/// What the daemon found of a conversation's earlier process that left no
/// record of its end.
#[derive(Clone, Copy, Debug)]
pub enum Unproven<'a> {
    /// This process may be it.
    Process { pid: i32, name: &'a str },
    /// The processes that run couldn't be told apart.
    Unread,
    /// No look at them tells, as one paired with a terminal may have been
    /// opened there too.
    Untraceable,
}

/// The daemon's refusal to start `provider` on a conversation that `found` may
/// still have open. A later boot proves that process gone, by the proof every
/// such conversation is saved with.
pub fn unproven_owner_refusal(provider: Provider, found: Unproven<'_>) -> String {
    let provider = provider.label();
    match found {
        // A process names itself, so what doesn't print is spelled out.
        Unproven::Process { pid, name } => format!(
            "Process {pid} ({}) may still have this conversation open. Once it has ended, send again.",
            name.escape_debug()
        ),
        Unproven::Unread => format!(
            "cagents couldn't check whether an earlier {provider} still has this conversation open. Send again, or restart the computer it runs on."
        ),
        Unproven::Untraceable => format!(
            "cagents can't tell whether an earlier {provider} still has this conversation open. Restart the computer it runs on to go on with this chat."
        ),
    }
}

/// How the daemon's refusal begins for a conversation whose restart after an
/// update failed and was stopped again. Nothing of it runs and nothing was
/// resent, so an ordinary start of its saved conversation reopens it.
pub const UPDATE_RESTART_STOPPED: &str =
    "This conversation could not be restarted after the update";

/// The daemon's full refusal for [`UPDATE_RESTART_STOPPED`], naming the
/// provider's own reason.
pub fn update_restart_stopped(reason: &str) -> String {
    // What went wrong reads better before how the agent ended than after it.
    let ended = reason
        .strip_prefix(failure::PROVIDER_EXITED)
        .and_then(|report| report.split_once('\n'));
    let reason = match ended {
        Some((status, detail)) => format!("{} ({status})", detail.trim_end_matches('.')),
        None => reason.trim_end_matches('.').to_owned(),
    };
    format!("{UPDATE_RESTART_STOPPED}. {reason}. It isn't running, and nothing was resent.")
}

/// How the daemon's refusal under startup recovery's hold on original
/// ownership begins.
pub const STARTUP_RECOVERY_REFUSAL: &str = "Startup recovery retained original ownership";

/// The daemon's refusal to attach a chat it is still bringing up, or taking
/// down: its agent's pane may name the chat already, while whoever starts it
/// has not let go of it yet. Attaching again is admitted once it has.
pub const OWNERSHIP_CHANGING: &str =
    "Native chat ownership is changing; retry its normal attach after the transition finishes";

impl StartFailure {
    /// Whether the daemon refused this only for the moment, because it is
    /// still bringing the chat up ([`OWNERSHIP_CHANGING`]) or taking it over
    /// from the daemon before it. An attach-only attempt adds its own words
    /// after the daemon's.
    pub fn is_ownership_changing(&self) -> bool {
        self.recovery == Recovery::Retry
            && [OWNERSHIP_CHANGING, crate::terminal_ipc::DAEMON_TAKING_OVER]
                .iter()
                .any(|refusal| self.message.starts_with(refusal))
    }

    pub fn retry(message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
            recovery: Recovery::Retry,
        }
    }
    pub fn fresh(message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
            recovery: Recovery::Fresh,
        }
    }
}

/// Every bare string error on the start path is a condition that can pass, so
/// `?` classifies one as retryable without each call site saying so.
impl From<String> for StartFailure {
    fn from(message: String) -> Self {
        Self::retry(message)
    }
}

impl From<&str> for StartFailure {
    fn from(message: &str) -> Self {
        Self::retry(message)
    }
}

/// A conversation on a device that isn't connected to the window waits on
/// that device. Nothing was asked of any daemon.
impl From<crate::device::DeviceUnavailable> for StartFailure {
    fn from(unavailable: crate::device::DeviceUnavailable) -> Self {
        Self {
            message: unavailable.to_string(),
            recovery: Recovery::Unreached,
        }
    }
}

/// A cagents-owned immutable image identity. The UUID receipt is authority;
/// the device-wide number is only its stable, human-readable label.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ImageReference {
    pub id: uuid::Uuid,
    pub number: u64,
    pub device: uuid::Uuid,
    pub name: String,
    pub sha256: String,
    pub extension: String,
}

impl ImageReference {
    pub fn label(&self) -> String {
        format!("Image {}", self.number)
    }

    pub fn token(&self) -> String {
        format!("[{}]", self.label())
    }

    pub fn validate(&self) -> Result<(), String> {
        if self.id.is_nil() || self.device.is_nil() || self.number == 0 {
            return Err("The image reference has no valid identity.".into());
        }
        if !matches!(self.extension.as_str(), "png" | "jpg" | "gif" | "webp")
            || self.name.len() > 256
            || self.name.chars().any(char::is_control)
            || self.sha256.len() != 64
            || !self
                .sha256
                .bytes()
                .all(|byte| byte.is_ascii_hexdigit() && !byte.is_ascii_uppercase())
        {
            return Err("The image reference metadata is invalid.".into());
        }
        Ok(())
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Attachment {
    pub path: std::path::PathBuf,
    /// Absent on files the person chose that are not images, which a draft
    /// keeps by path, and on legacy provider files such as images a provider
    /// names by a path cagents does not own. Legacy text that happens to say
    /// `[Image N]` never manufactures an image reference.
    #[serde(default)]
    pub reference: Option<ImageReference>,
}

impl Attachment {
    /// Whether `other` is this very picture or file, whatever else is known
    /// of either.
    pub fn is_same_file(&self, other: &Self) -> bool {
        match (&self.reference, &other.reference) {
            (Some(a), Some(b)) => a.id == b.id && a.device == b.device,
            (None, None) => self.path == other.path,
            _ => false,
        }
    }

    pub fn file(path: impl Into<std::path::PathBuf>) -> Self {
        Self {
            path: path.into(),
            reference: None,
        }
    }

    pub fn label(&self) -> String {
        self.reference
            .as_ref()
            .map(ImageReference::label)
            .unwrap_or_else(|| {
                self.path
                    .file_name()
                    .unwrap_or(self.path.as_os_str())
                    .to_string_lossy()
                    .into_owned()
            })
    }
}

/// `text` naming every image of `attachments`. An image is sent where the text
/// names it, and text that leaves one unnamed is refused; whoever wrote it may
/// not have known the number the image store gave it. Each is named after the
/// text, unless the text already does.
pub fn naming_images(mut text: String, attachments: &[Attachment]) -> String {
    for reference in attachments
        .iter()
        .filter_map(|attachment| attachment.reference.as_ref())
    {
        let token = reference.token();
        if text.contains(&token) {
            continue;
        }
        if !text.is_empty() && !text.ends_with(char::is_whitespace) {
            // On a line of its own, it cannot fall on a closing code fence.
            text.push(if text.contains('\n') { '\n' } else { ' ' });
        }
        text.push_str(&token);
    }
    text
}

pub mod attachment_assets;

/// The file extensions every provider's image input recognises.
pub const IMAGE_EXTENSIONS: [&str; 5] = ["png", "jpg", "jpeg", "gif", "webp"];

const MIB: u64 = 1024 * 1024;

/// The size of `path`, when it is a file any provider can be given: a
/// regular file whose path is text. Reads the local filesystem.
///
/// Any regular file can be attached to any provider, and in any number. What
/// a provider's transport takes inline, such as an image, a PDF or a short
/// text file, the driver sends inline; everything else, and anything past
/// what one request carries inline, the driver names by its absolute path,
/// as a person in a terminal would, and the agent opens it with its own
/// tools. Neither a file's type, its size nor how many there are keeps it
/// out of a prompt.
pub fn attachable_size(path: &std::path::Path) -> Option<u64> {
    path.to_str()?;
    let metadata = std::fs::metadata(path).ok()?;
    metadata.is_file().then_some(metadata.len())
}

/// Whether `path` names an image by its extension.
pub fn is_image_path(path: &std::path::Path) -> bool {
    path.extension()
        .and_then(|extension| extension.to_str())
        .is_some_and(|extension| {
            IMAGE_EXTENSIONS
                .iter()
                .any(|image| extension.eq_ignore_ascii_case(image))
        })
}

/// The largest image an ACP prompt carries inline.
pub const ACP_MAX_IMAGE_BYTES: u64 = 16 * MIB;

/// A provider's [`Event::Status`] detail while its turn waits only on
/// commands the agent left running in the background, having said all it
/// will until they finish. The turn is still open.
pub const WAITING_ON_BACKGROUND_WORK: &str = "Waiting on background work";

/// Inline tool images are spooled to private files before entering a snapshot.
pub const MAX_INLINE_IMAGE_BYTES: usize = 16 * 1024 * 1024;
pub const MAX_INLINE_IMAGE_URL_BYTES: usize = (MAX_INLINE_IMAGE_BYTES.div_ceil(3) * 4) + 128;

/// Whether `path` names an inline image the host's transcript store decoded
/// into a conversation's private cache (`chat-<uuid>/image-<sha256>.<ext>`).
/// Such a file lives only as long as that cache, so it is no path to hand to
/// anyone else.
#[cfg(any(
    feature = "ui",
    all(any(test, feature = "test-support"), feature = "host")
))]
pub fn is_cached_inline_image(path: &std::path::Path) -> bool {
    let name = |part: Option<&std::ffi::OsStr>, prefix: &str| {
        part.and_then(|part| part.to_str())
            .and_then(|part| part.strip_prefix(prefix))
            .map(str::to_owned)
    };
    let image = name(path.file_name(), "image-").is_some_and(|name| {
        name.split_once('.').is_some_and(|(digest, extension)| {
            digest.len() == 64
                && digest.bytes().all(|byte| byte.is_ascii_hexdigit())
                && matches!(extension, "png" | "jpg" | "webp" | "gif")
        })
    });
    image
        && name(path.parent().and_then(|parent| parent.file_name()), "chat-")
            .is_some_and(|id| uuid::Uuid::parse_str(&id).is_ok())
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Session {
    pub id: crate::model::TerminalId,
    pub launch: Launch,
    pub proof: Option<crate::model::HostSessionProof>,
    /// Original terminal identity for an explicit return to the CLI view.
    /// Boxed because it is rarely present and would otherwise more than double
    /// every session, and every enum that carries one.
    #[serde(default)]
    pub terminal: Option<Box<crate::model::TerminalSession>>,
    /// Daemon-issued allocation evidence, independent of the reader's TMPDIR.
    #[serde(default)]
    pub owned_codex_listener: Option<OwnedCodexListener>,
    /// Promoted only after the private owner acknowledges a verified server
    /// and exact conversation. A durable source may never silently relaunch.
    #[serde(default)]
    pub native_continuity: NativeContinuity,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub enum NativeContinuity {
    #[default]
    ReconnectOnly,
    Durable {
        provider_version: String,
    },
    /// The exact JSON-lines reducer, Store and pipes remain in an authenticated
    /// helper, including before the provider reports a conversation ID.
    ///
    /// Wire variant name is kept frozen across protocols 156..=308; the
    /// enclosing `Session.launch.provider` identifies the provider.
    RetainedClaudeActor {
        protocol: u32,
    },
}

impl NativeContinuity {
    /// Current retained-actor helper protocol version.
    ///
    /// Stays as it is: a helper runs on across updates and the way back, and
    /// every version takes only a helper with its own number. What a later
    /// helper can do besides is a method that an earlier one doesn't know.
    pub const RETAINED_ACTOR_PROTOCOL: u32 = 2;

    /// Returns the retained-actor protocol version if this continuity is
    /// backed by an out-of-process retained actor helper.
    pub fn retained_actor_protocol(&self) -> Option<u32> {
        match self {
            Self::RetainedClaudeActor { protocol } => Some(*protocol),
            Self::ReconnectOnly | Self::Durable { .. } => None,
        }
    }

    /// Whether this continuity is backed by an out-of-process retained actor
    /// helper (regardless of protocol version).
    pub fn is_retained_actor(&self) -> bool {
        self.retained_actor_protocol().is_some()
    }

    /// Whether `version` can be that of a provider in a chat that is
    /// [`Self::Durable`]: a release's digits and dots. Every version of
    /// cagents takes a saved chat with any other for damaged.
    pub fn names_a_release(version: &str) -> bool {
        !version.is_empty()
            && version.len() <= 64
            && version
                .bytes()
                .all(|byte| byte.is_ascii_digit() || byte == b'.')
    }

    /// Whether this continuity uses the currently supported retained-actor
    /// helper protocol version.
    pub fn is_supported_retained_actor(&self) -> bool {
        self.retained_actor_protocol() == Some(Self::RETAINED_ACTOR_PROTOCOL)
    }

    pub fn retains_provider(&self) -> bool {
        matches!(self, Self::Durable { .. }) || self.is_retained_actor()
    }
}

impl Session {
    /// Whether both name one conversation of one provider process, on one
    /// account.
    ///
    /// A helper and a daemon of another version may each know something of a
    /// chat that the other doesn't, and leaves out when it repeats a
    /// descriptor or saves it. So a field added to one of these types later is
    /// not compared here, unless the chat would be another without it; then an
    /// absent one must match.
    pub fn names_same_chat(&self, other: &Self) -> bool {
        self.id == other.id
            && self.proof == other.proof
            && self.launch.provider == other.launch.provider
            && self.launch.session_id == other.launch.session_id
            && self.launch.recipe.starts_the_same(&other.launch.recipe)
            && self.owned_codex_listener == other.owned_codex_listener
            && self.native_continuity == other.native_continuity
    }

    /// Whether this names the chat that one of `known` names; see
    /// [`Self::names_same_chat`].
    pub fn names_one_of<'a>(&self, known: impl IntoIterator<Item = &'a Self>) -> bool {
        known.into_iter().any(|known| known.names_same_chat(self))
    }

    /// A holder or listener outside the daemon's actors can answer a close of
    /// this session. Anything else has only a lost actor, which proves nothing.
    pub fn closes_without_hosted_actor(&self) -> bool {
        self.owned_codex_listener.is_some()
            || matches!(self.native_continuity, NativeContinuity::Durable { .. })
    }
}

/// Marks, in its recipe's environment, a draft whose project is still to be
/// chosen, since the one it was written for isn't on this device. It stays
/// with the draft as it is saved and shown in other windows. A window takes it
/// out once a project is chosen, and the daemon starts no draft that has it.
pub const PROJECT_UNCHOSEN: &str = "CAGENTS_DRAFT_PROJECT_UNCHOSEN";

impl Session {
    /// Whether this is a draft whose project is still to be chosen.
    pub fn awaits_project(&self) -> bool {
        self.is_unstarted()
            && self
                .launch
                .recipe
                .environment
                .contains_key(PROJECT_UNCHOSEN)
    }

    /// Compare a read-only projection with its saved source. The daemon still
    /// verifies that the saved source ended before admitting history access.
    pub fn is_saved_history_projection_of(&self, source: &Self) -> bool {
        if self.id != source.id
            || self.native_continuity != NativeContinuity::ReconnectOnly
            || !self
                .proof
                .as_ref()
                .is_some_and(crate::model::HostSessionProof::is_complete)
            || !source
                .proof
                .as_ref()
                .is_some_and(crate::model::HostSessionProof::is_complete)
        {
            return false;
        }
        let mut reader = source.clone();
        reader.proof = self.proof.clone();
        reader.native_continuity = NativeContinuity::ReconnectOnly;
        reader == *self
    }

    /// Whether no daemon has ever held this conversation: it has no provider
    /// identity, no proof of a host that ran it, and no terminal it came
    /// from. A conversation is proven the moment its start is answered, which
    /// is before anything can be sent to it, so nothing a reader wrote can be
    /// in one that is still unstarted.
    pub fn is_unstarted(&self) -> bool {
        self.launch.session_id.is_none()
            && self.proof.is_none()
            && self.terminal.is_none()
            && self.owned_codex_listener.is_none()
            && self.native_continuity == NativeContinuity::ReconnectOnly
    }

    /// An endpoint allocated for this exact cagents thread, retained in both views.
    pub fn owns_codex_listener(&self) -> bool {
        self.launch.provider == Provider::Codex
            && self
                .owned_codex_listener
                .as_ref()
                .is_some_and(|owned| owned.matches(self.id, &self.launch.recipe))
    }

    /// The endpoint in the saved launch, including panes predating allocator
    /// records. Reading it grants no authority to replace an external server.
    pub fn recorded_codex_socket(&self) -> Option<std::path::PathBuf> {
        if self.launch.provider != Provider::Codex {
            return None;
        }
        recorded_codex_socket(&self.launch.recipe)
    }

    /// A typed descriptor shape, never proof of an authenticated live helper.
    /// Adoption and persistence callers must also resolve its exact actor owner.
    pub fn has_unnamed_retained_actor(&self) -> bool {
        self.launch.session_id.is_none()
            && self.native_continuity.is_supported_retained_actor()
            && self.has_valid_native_continuity()
            && std::path::Path::new(&self.launch.recipe.program)
                .file_name()
                .and_then(|name| name.to_str())
                == Some(self.launch.provider.executable())
    }

    pub fn has_valid_native_continuity(&self) -> bool {
        self.valid_native_continuity(&self.native_continuity)
    }

    /// A saved transcript is eligible for the forced, read-only history API.
    /// This shape is never authority to launch, close or resume a provider.
    pub fn is_saved_claude_history(&self) -> bool {
        (self.launch.provider == Provider::Claude
            || crate::upgrade::floor::load().is_ok_and(|ledger| ledger.source(self.id).is_some()))
            && matches!(self.native_continuity, NativeContinuity::ReconnectOnly)
            && self.terminal.is_none()
            && self.owned_codex_listener.is_none()
            && self
                .proof
                .as_ref()
                .is_some_and(crate::model::HostSessionProof::is_complete)
            && (self
                .launch
                .session_id
                .as_ref()
                .is_some_and(|id| id.len() == 36 && uuid::Uuid::parse_str(id).is_ok())
                || crate::upgrade::floor::load().is_ok_and(|ledger| {
                    ledger
                        .resume_source(self)
                        .is_some_and(|source| source.launch.session_id == self.launch.session_id)
                }))
    }

    /// Import an installed capability observed on this exact authenticated
    /// attachment. A missing capability never revokes one already recorded.
    /// Validation applies to the resulting descriptor, including pre-ID
    /// Claude actors; a valid ReconnectOnly source alone grants nothing.
    pub(crate) fn learn_native_continuity(&mut self, observed: &NativeContinuity) {
        if observed.retains_provider() && self.valid_native_continuity(observed) {
            self.native_continuity = observed.clone();
        }
    }

    /// Whether `self` and `other` name the exact same allocation, daemon
    /// epoch, account/recipe, paired terminal, and Codex listener so native
    /// continuity learned on `other` may be imported onto `self`.
    pub fn same_continuity_identity(&self, other: &Self) -> bool {
        self.id == other.id
            && self.proof == other.proof
            && self.launch.provider == other.launch.provider
            && self.launch.recipe == other.launch.recipe
            && self.terminal == other.terminal
            && self.owned_codex_listener == other.owned_codex_listener
    }

    /// Runtime projections may learn provider identity/capability, but may
    /// never borrow it from another allocation, account or daemon epoch.
    pub fn learn_native_continuity_from(&mut self, observed: &Self) {
        if self.same_continuity_identity(observed) {
            self.learn_native_continuity(&observed.native_continuity);
        }
    }

    fn valid_native_continuity(&self, continuity: &NativeContinuity) -> bool {
        match continuity {
            NativeContinuity::ReconnectOnly => true,
            NativeContinuity::RetainedClaudeActor { protocol } => {
                *protocol == NativeContinuity::RETAINED_ACTOR_PROTOCOL
                    && supports_retained_json_lines(self.launch.provider)
                    && self.owned_codex_listener.is_none()
                    && self
                        .proof
                        .as_ref()
                        .is_some_and(crate::model::HostSessionProof::is_complete)
                    && self
                        .launch
                        .session_id
                        .as_ref()
                        .is_none_or(|id| valid_retained_session_id(self.launch.provider, id))
            }
            NativeContinuity::Durable { provider_version } => {
                self.owns_codex_listener()
                    && self
                        .proof
                        .as_ref()
                        .is_some_and(crate::model::HostSessionProof::is_complete)
                    && self
                        .launch
                        .session_id
                        .as_ref()
                        .is_some_and(|id| !id.is_empty() && id.len() <= 1024)
                    && NativeContinuity::names_a_release(provider_version)
            }
        }
    }

    /// Authenticated native adoption rotates only daemon ownership. Its paired
    /// terminal has its own holder lineage and keeps the same logical recipe.
    pub fn retains_native_pair_from(&self, previous: &Self) -> bool {
        let (Some(old), Some(new)) = (&previous.terminal, &self.terminal) else {
            return false;
        };
        previous.native_continuity.retains_provider()
            && self.native_continuity == previous.native_continuity
            && previous.has_valid_native_continuity()
            && self.has_valid_native_continuity()
            && previous
                .proof
                .as_ref()
                .zip(self.proof.as_ref())
                .is_some_and(|(old, new)| old.boot_id == new.boot_id)
            && old.id == new.id
            && new.id == self.id
            && old.launch == new.launch
            && old.owned_codex_listener == new.owned_codex_listener
            && old.continuity.live_proof().as_ref() == previous.proof.as_ref()
            && new.continuity.live_proof().as_ref() == self.proof.as_ref()
    }

    /// Give up the allocation when an unnamed, lost conversation returns to a
    /// draft. Its next start receives a fresh identity and asks the daemon for
    /// a new listener rather than reusing the abandoned conversation's socket.
    pub fn reset_owned_codex_listener(&mut self) {
        // The picker also reopens legacy panes, whose launch records their
        // pane-specific endpoint but predates owned listener provenance.
        let pane_endpoint = self.recorded_codex_socket().is_some_and(|socket| {
            socket
                .file_name()
                .is_some_and(|name| name == "control.sock")
                && socket
                    .parent()
                    .and_then(std::path::Path::file_name)
                    .is_some_and(|name| name == format!("cagents-codex-{}", self.id).as_str())
        });
        if self.owns_codex_listener() || pane_endpoint {
            let (index, _) = codex_remote_argument(&self.launch.recipe.arguments)
                .expect("pane listener has a remote argument");
            set_codex_remote(&mut self.launch.recipe.arguments, index, "unix://".into());
        }
        self.owned_codex_listener = None;
        self.native_continuity = NativeContinuity::ReconnectOnly;
    }

    /// The arguments with which this Codex thread asks for its server.
    ///
    /// Without a remote, a begun thread joins the account's shared daemon just
    /// as a bare `unix://` does. A Codex that a person ran by hand in a
    /// terminal is saved that way.
    pub(crate) fn codex_arguments_naming_remote(&self) -> Vec<String> {
        let mut arguments = self.launch.recipe.arguments.clone();
        if self.launch.provider == Provider::Codex
            && self.launch.session_id.is_some()
            && codex_remote_argument(&arguments).is_none()
        {
            arguments.extend(["--remote".into(), "unix://".into()]);
        }
        arguments
    }

    /// Whether `started` resolved this Codex pane's requested allocation.
    ///
    /// A new or resumed pane asks for a listener with a bare `unix://`
    /// remote, which the daemon resolves to its reported owned endpoint
    /// before it launches anything; that resolution is the one change the
    /// launch undergoes, and the rest of the recipe is exactly as asked.
    pub fn resolved_to_owned_codex_listener(&self, started: &Self) -> bool {
        if self.launch.session_id.is_some() && self.launch.session_id != started.launch.session_id
            || self.terminal.is_some()
            || started.id != self.id
            || !started.owns_codex_listener()
            || !started
                .proof
                .as_ref()
                .is_some_and(crate::model::HostSessionProof::is_complete)
        {
            return false;
        }
        let mut recipe = self.launch.recipe.clone();
        recipe.arguments = self.codex_arguments_naming_remote();
        let Some((index, remote)) = codex_remote_argument(&recipe.arguments) else {
            return false;
        };
        if self.launch.provider != Provider::Codex || remote != "unix://" {
            return false;
        }
        let address = format!(
            "unix://{}",
            started
                .owned_codex_listener
                .as_ref()
                .unwrap()
                .socket
                .display()
        );
        set_codex_remote(&mut recipe.arguments, index, address);
        recipe == started.launch.recipe
    }

    /// Point this Codex thread's first `--remote` at its own listener.
    /// A new thread's bare `unix://` requests an allocation. Begun threads
    /// require the daemon's separate shared-service and writer checks.
    ///
    /// Only the daemon chooses `root`. Existing evidence must have come from
    /// trusted retained/checkpointed state before invoking this method. Legacy
    /// recipes can be promoted only at this daemon's exact allocation path.
    pub fn claim_owned_codex_listener(
        &mut self,
        root: &std::path::Path,
        allocator: &crate::model::HostSessionProof,
    ) -> bool {
        let new_thread = self.launch.session_id.is_none();
        self.claim_codex_listener(root, allocator, new_thread)
    }

    /// Point this existing Codex thread's bare `unix://` at its own listener.
    ///
    /// A begun thread's bare or absent remote names the account's shared
    /// daemon, which owns the thread whenever it is running. Only the daemon
    /// calls this, after finding the shared endpoint unserved and checking for
    /// another process writing the thread. This method only assigns the
    /// listener; the caller remains responsible for those launch checks.
    pub fn claim_owned_codex_listener_for_unserved_thread(
        &mut self,
        root: &std::path::Path,
        allocator: &crate::model::HostSessionProof,
    ) -> bool {
        if self.launch.session_id.is_none() || self.terminal.is_some() {
            return false;
        }
        let asking = self.codex_arguments_naming_remote();
        let saved = std::mem::replace(&mut self.launch.recipe.arguments, asking);
        let claimed = self.claim_codex_listener(root, allocator, true);
        if !claimed {
            self.launch.recipe.arguments = saved;
        }
        claimed
    }

    fn claim_codex_listener(
        &mut self,
        root: &std::path::Path,
        allocator: &crate::model::HostSessionProof,
        allocate: bool,
    ) -> bool {
        if self.launch.provider != Provider::Codex {
            return false;
        }
        if self.owns_codex_listener() {
            return true;
        }
        if !root.is_absolute() || !allocator.is_complete() {
            return false;
        }
        let socket = root
            .join(format!("cagents-codex-{}", self.id))
            .join("control.sock");
        let owned = format!("unix://{}", socket.display());
        let arguments = &mut self.launch.recipe.arguments;
        let Some((index, remote)) = codex_remote_argument(arguments) else {
            return false;
        };
        if remote != owned && !(allocate && remote == "unix://") {
            return false;
        }
        set_codex_remote(arguments, index, owned);
        self.owned_codex_listener = Some(OwnedCodexListener {
            socket,
            allocator: allocator.clone(),
        });
        true
    }
}

/// Read-only provider metadata plus an expiring, single-use daemon capability.
/// The token binds explicit user confirmation to the observed source process.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BindingPreview {
    pub token: String,
    pub session_id: String,
    pub title: String,
    pub working_directory: std::path::PathBuf,
}

/// One conversation a Codex account's shared server is currently holding open.
/// Listing carries no token because enumeration authorizes nothing; an attach
/// still requires the separate confirmed preview capability.
///
/// `title` is the thread's own name where it has one and the server's own
/// preview of the conversation where it does not, because an unnamed thread
/// has nothing else to tell one conversation from another by. Listing
/// therefore carries a little conversation text, within the same account and
/// the same user, in exchange for being choosable at all.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BindingCandidate {
    pub session_id: String,
    pub title: String,
    pub working_directory: std::path::PathBuf,
}

/// An optional next prompt from the current provider process. This is not a
/// draft or transcript entry and is never sent until the user accepts it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PromptSuggestion {
    pub session_id: String,
    pub source: String,
    pub turn_generation: u64,
    pub text: String,
}

impl PromptSuggestion {
    pub const MAX_BYTES: usize = 4096;

    pub fn valid_text(text: &str) -> bool {
        !text.trim().is_empty()
            && text.len() <= Self::MAX_BYTES
            && !text
                .chars()
                .any(|character| character.is_control() && character != '\n' && character != '\t')
    }
}

/// A turn its provider said it started, and then that it ended.
#[cfg(feature = "host")]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct EndedTurn {
    /// Its [`Snapshot::turn_generation`].
    pub turn: u64,
    /// The last [`Snapshot::generation`] published before it ended. What was
    /// on screen at or before it shows that turn or an earlier one.
    pub generation: u64,
}

#[cfg(feature = "host")]
impl EndedTurn {
    /// Whether a Stop given at the publication `seen` was for a turn that is
    /// over, while something later would be stopped by it: `current`, a turn
    /// that has started since, or a prompt that waits to be given, where
    /// `next_waiting` says that there is one.
    pub fn stop_came_late(self, seen: u64, current: u64, next_waiting: bool) -> bool {
        seen <= self.generation && (current > self.turn || (next_waiting && current == self.turn))
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(remote = "Self")]
pub struct Snapshot {
    /// Resident live-turn excerpt; never transcript serialization or wire state.
    #[serde(skip)]
    #[doc(hidden)]
    pub notification_preview: std::sync::Arc<notification::Preview>,
    /// Daemon wall-clock milliseconds sampled for this publication. Clients
    /// advance this with their monotonic clock instead of comparing timestamps
    /// from two machines. Absent only in older data and synthetic snapshots.
    #[serde(default)]
    pub sampled_at: Option<u64>,
    pub generation: u64,
    /// Turn starts observed by this provider process. Unlike publication
    /// generation, this changes only at a turn boundary, including queued
    /// and autonomous turns, even when publications coalesce the idle state.
    #[serde(default)]
    pub turn_generation: u64,
    /// Whether `turn_generation` was started by [`Command::RunScheduled`].
    #[cfg(feature = "host")]
    #[serde(skip)]
    #[doc(hidden)]
    pub scheduled_turn: bool,
    /// Whether that generation still has an unsettled parent turn.
    #[cfg(feature = "host")]
    #[serde(skip)]
    #[doc(hidden)]
    pub parent_turn_active: bool,
    /// Whether the provider has confirmed that this generation started.
    #[cfg(feature = "host")]
    #[serde(skip)]
    #[doc(hidden)]
    pub turn_confirmed: bool,
    /// The last confirmed turn known to have ended.
    #[cfg(feature = "host")]
    #[serde(skip)]
    #[doc(hidden)]
    pub ended_turn: Option<EndedTurn>,
    /// How the provider said the parent's last turn ended, until the next
    /// one starts. A conversation at rest says it in its `detail`, whatever
    /// the provider's own idle status reads; see [`TURN_OUTCOME_UNKNOWN`].
    #[cfg(feature = "host")]
    #[serde(skip)]
    #[doc(hidden)]
    pub turn_outcome: Option<crate::notifications::Kind>,
    /// Whether a parent turn has started and not yet said how it ended:
    /// only such a turn's outcome is said, not that of a message withdrawn
    /// before it started.
    #[cfg(feature = "host")]
    #[serde(skip)]
    #[doc(hidden)]
    pub turn_awaits_outcome: bool,
    /// The provider accepted a reader Stop for this parent turn.
    #[cfg(feature = "host")]
    #[serde(skip)]
    #[doc(hidden)]
    pub reader_stop_accepted: bool,
    /// The provider's own last status detail, which `detail` returns to
    /// once no outcome is said in its place. Absent until the provider has
    /// given one in this process.
    #[cfg(feature = "host")]
    #[serde(skip)]
    #[doc(hidden)]
    pub provider_detail: Option<String>,
    /// Daemon wall-clock time when a provider-confirmed turn and its delegated
    /// work finished. Historical imports without an observed turn have no time.
    #[serde(default)]
    pub finished_at: Option<u64>,
    /// Immutable payloads are shared by daemon, client and retained UI snapshots.
    /// Updating one answer must not copy the finished transcript around it.
    pub items: Vec<std::sync::Arc<Item>>,
    #[serde(default)]
    pub text_copy_sources: TextCopySources,
    pub requests: Vec<Request>,
    /// How the provider reads each pending request, by request ID, kept by
    /// the conversation that reads them; a request without one offers no
    /// answer in one tap. See [`RequestReading`].
    #[serde(skip)]
    #[doc(hidden)]
    pub request_readings: std::collections::BTreeMap<String, RequestReading>,
    /// Unix milliseconds when each pending request was first observed, by request ID.
    #[serde(skip)]
    #[doc(hidden)]
    pub request_asked_at: std::collections::BTreeMap<String, u64>,
    pub capabilities: Capabilities,
    pub models: Vec<Model>,
    pub selected_model: Option<String>,
    /// Provider-confirmed model status arrives independently of the frozen
    /// snapshot wire layout, including when this chat is hidden.
    #[serde(skip)]
    pub active_model: Option<ActiveModel>,
    #[serde(skip)]
    #[doc(hidden)]
    pub active_model_revision: u64,
    pub reasoning: Option<String>,
    #[serde(default)]
    pub fast_mode: Option<FastMode>,
    #[serde(default)]
    pub permission_mode: Option<String>,
    #[serde(default)]
    pub permissions: Option<PermissionSettings>,
    #[serde(default)]
    pub permission_denials: Vec<PermissionDenial>,
    pub commands: Vec<SlashCommand>,
    pub skills: Vec<Skill>,
    pub usage: Usage,
    pub busy: bool,
    pub detail: String,
    pub session_id: Option<String>,
    #[serde(default)]
    pub native_continuity: NativeContinuity,
    pub title: Option<String>,
    /// Whether the current conversation's provider explicitly cleared its name.
    #[cfg(feature = "host")]
    #[serde(skip)]
    pub provider_title_cleared: bool,
    /// The first meaningful user prompt, kept independently of loaded pages.
    #[cfg(feature = "host")]
    #[serde(skip)]
    pub opening_title: Option<OpeningTitle>,
    pub error: Option<String>,
    /// Why this snapshot shows saved history without an executable provider.
    /// Carried over IPC so every client explains the same read-only state;
    /// [`ReadOnlyReason`] reads its kind back.
    #[serde(default)]
    pub read_only_reason: Option<String>,
    pub exited: bool,
    pub has_earlier: bool,
    pub has_later: bool,
    pub composer: Option<String>,
    #[serde(default)]
    pub prompt_suggestion: Option<PromptSuggestion>,
    pub open_url: Option<(String, String)>,
    /// Provider-confirmed user attention, including requests not yet delivered.
    pub waiting: bool,
    /// The steps of the plan the conversation is working to, newest only.
    ///
    /// Defaulted so a snapshot written before plans were carried still loads.
    #[serde(default)]
    pub plan: Vec<PlanStep>,
    /// Child conversations associated with this exact parent conversation.
    #[serde(default)]
    pub subagents: Vec<Subagent>,
    /// How many background tasks the provider last reported live, of every
    /// kind: shells, monitors and the agents above. They run in its process
    /// group, so stopping the provider ends them, and with them whatever
    /// they would have reported to the conversation.
    ///
    /// Only the daemon reads it, from the actor it runs or from a retained
    /// helper's resident metadata, so it never goes on the client wire: the
    /// count belongs to the provider process, and a saved or relayed
    /// snapshot outlives it.
    #[serde(skip)]
    pub background_tasks: usize,
    /// The shell commands among [`Self::background_tasks`] that end by
    /// themselves as far as the provider knows, by what each does: never a
    /// watcher, which the provider marks. Closing the provider loses their
    /// work. Kept when it exits, as what it was still running, and off the
    /// client wire for the same reason as the count.
    #[serde(skip)]
    pub background_commands: Vec<String>,
    /// Whether the conversation was at work, or waiting on the user, when
    /// its provider ended: `None` while it runs. Recorded before the actor
    /// takes anything down, since closing a run clears what it was doing.
    /// Off the client wire for the same reason as the count.
    #[serde(skip)]
    pub worked_at_exit: Option<bool>,
    /// What it was last asked and last said, as this process saw it. Off the
    /// client wire for the same reason as the commands.
    #[serde(skip)]
    pub latest: std::sync::Arc<latest::Latest>,
    /// Whether the provider takes commands, so that what waits to be sent
    /// can wait for it rather than for a refusal.
    pub ready: bool,
    #[serde(default)]
    pub queued_messages: Vec<QueuedMessage>,
    /// What was sent and not yet read that [`Self::queued_messages`] doesn't
    /// list, which no reader is shown. Kept off every wire: the daemon asks
    /// for it with a conversation's newest messages.
    #[cfg(feature = "host")]
    #[serde(skip)]
    #[doc(hidden)]
    pub unread_prompts: UnreadPrompts,
    /// How the provider answered recent requests to remove a queued message,
    /// oldest first. A message leaving `queued_messages` does not say whether
    /// it was removed or delivered; this does.
    #[serde(default)]
    pub queue_removals: Vec<QueueRemoval>,
    /// A provider history request remains in flight after its command was
    /// acknowledged. Cached pages do not enter this state.
    #[serde(default)]
    pub history_loading: bool,
    #[serde(default)]
    pub interrupt_mode: Option<String>,
    #[serde(default)]
    pub branch_points: Vec<BranchPoint>,
    #[serde(default)]
    pub forked: Option<String>,
    /// Provider-reported edits in the owned cache, independent of transcript paging.
    #[serde(default)]
    pub file_changes: std::sync::Arc<FileChangesSummary>,
    /// How a request to hand the queued messages to the running turn stands.
    #[serde(
        default,
        skip_serializing_if = "crate::terminal_ipc::before_send_queued_now"
    )]
    pub send_now: Option<SendNow>,
    /// ACP reasoning reports, stamped when received by the actor. Models
    /// without a stamp have yet to report their levels in this conversation.
    #[serde(
        default,
        skip_serializing_if = "crate::terminal_ipc::before_acp_reasoning_observations"
    )]
    pub reasoning_observed_at: Option<std::sync::Arc<std::collections::BTreeMap<String, u64>>>,
    /// Where the presented window sits in the whole conversation.
    #[serde(
        default,
        skip_serializing_if = "crate::terminal_ipc::before_history_extents"
    )]
    pub history: HistoryExtent,
    /// What the provider will run in this conversation by itself; see
    /// [`schedule`]. The schedule describes work for the running provider.
    #[serde(default, skip_serializing_if = "crate::terminal_ipc::before_schedules")]
    pub schedule: Schedule,
    /// The provider stopped after an idle retirement. The conversation can
    /// start again for its next input.
    #[serde(
        default,
        skip_serializing_if = "crate::terminal_ipc::before_provider_parking"
    )]
    pub provider_parked: bool,
    /// The last turn ended with an unknown outcome after the reader stopped it.
    #[serde(
        default,
        skip_serializing_if = "crate::terminal_ipc::before_reader_stop_attribution"
    )]
    pub unknown_turn_stopped_by_reader: bool,
    /// The provider says it is compacting the conversation, by itself or
    /// when asked to, and has not said that it is done. What the running
    /// turn is to take in, such as a Send now's messages, waits for it.
    #[serde(
        default,
        skip_serializing_if = "crate::terminal_ipc::before_compaction_status"
    )]
    pub compacting: bool,
    /// The `turn_generation` in which `plan` last changed, or `None` when no
    /// plan is recorded or an older daemon did not report it.
    #[serde(default, skip_serializing_if = "crate::terminal_ipc::before_plan_turn")]
    pub plan_turn: Option<u64>,
    /// The commands and other tasks the agent left running, as its provider
    /// last reported them, without its subagents, which `subagents` holds.
    /// They belong to the provider process, so none outlives it.
    #[serde(
        default,
        skip_serializing_if = "crate::terminal_ipc::before_background_work"
    )]
    pub left_running: crate::agent::background::Tasks,
    /// What of `composer` the person wrote themselves, which the provider
    /// dropped unread. It comes first there. `None` when none of it is, or an
    /// older daemon did not say.
    #[serde(
        default,
        skip_serializing_if = "crate::terminal_ipc::before_returned_drafts"
    )]
    pub returned_draft: Option<String>,
    /// The permission mode chosen for what comes next, while a turn runs or
    /// could still begin in `permission_mode`, which the provider can't change
    /// under it. `None` once it is in force.
    #[serde(
        default,
        skip_serializing_if = "crate::terminal_ipc::before_next_permission_mode"
    )]
    pub next_permission_mode: Option<String>,
    /// The permission mode asked for last, where the provider answered that it
    /// doesn't take it. `None` once one is asked for again, or shows. An
    /// answer that only holds for now isn't told here.
    #[serde(
        default,
        skip_serializing_if = "crate::terminal_ipc::before_next_permission_mode"
    )]
    pub refused_permission_mode: Option<String>,
    /// What the conversation's next process has to finish if this one ends now,
    /// in the words of the provider's own adapter, which reads it back. Empty
    /// once nothing is left, and `None` where this process never spoke of it.
    #[serde(
        default,
        skip_serializing_if = "crate::terminal_ipc::before_next_permission_mode"
    )]
    pub left_to_do: Option<String>,
    /// The fork the provider made last of this conversation, told before
    /// `forked` names it and again with that. `None` as well where this process
    /// doesn't tell.
    #[serde(
        default,
        skip_serializing_if = "crate::terminal_ipc::before_next_permission_mode"
    )]
    pub fork_made: Option<ForkMade>,
    /// Which work keeps an earlier grant, even while full access covers it.
    /// An older connection cannot identify the holder.
    #[serde(
        default,
        skip_serializing_if = "crate::terminal_ipc::before_granted_access"
    )]
    pub granted_access: Option<permission_mode::GrantedAccess>,
}

impl Snapshot {
    /// The permission mode the conversation goes on in: the one chosen for its
    /// next turn, or the one in force.
    pub fn permission_mode_ahead(&self) -> Option<&str> {
        self.next_permission_mode
            .as_deref()
            .or(self.permission_mode.as_deref())
    }

    /// A grant can outlast the parent turn. After reconnecting, the daemon
    /// remembers it before the provider reports any running subagents.
    pub fn waiting_on_subagent_access(&self) -> bool {
        self.granted_access.as_ref().map_or_else(
            || {
                self.permission_mode.is_none()
                    && self.next_permission_mode.is_some()
                    && self.a_subagent_runs()
            },
            |access| access.holder != permission_mode::GrantHolder::Turn,
        )
    }

    /// Whether an agent that the conversation started runs, as far as is known.
    pub fn a_subagent_runs(&self) -> bool {
        self.subagents
            .iter()
            .any(|agent| agent.status == ToolStatus::Running)
    }
}

impl Serialize for Snapshot {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        Self::serialize(self, serializer)
    }
}

impl<'de> Deserialize<'de> for Snapshot {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        use crate::terminal_ipc::{
            ACP_REASONING_OBSERVATIONS, BACKGROUND_WORK, COMPACTION_STATUS, GRANTED_ACCESS,
            HISTORY_EXTENTS, NEXT_PERMISSION_MODE, PLAN_TURN, PROVIDER_PARKING,
            READER_STOP_ATTRIBUTION, RETURNED_DRAFTS, SCHEDULES, SEND_QUEUED_NOW, WithoutTrailing,
            decoding_before,
        };

        if decoding_before(SEND_QUEUED_NOW) {
            return Self::deserialize(WithoutTrailing::new(deserializer, 15));
        }
        if decoding_before(ACP_REASONING_OBSERVATIONS) {
            return Self::deserialize(WithoutTrailing::new(deserializer, 14));
        }
        if decoding_before(HISTORY_EXTENTS) {
            return Self::deserialize(WithoutTrailing::new(deserializer, 13));
        }
        if decoding_before(SCHEDULES) {
            return Self::deserialize(WithoutTrailing::new(deserializer, 12));
        }
        if decoding_before(PROVIDER_PARKING) {
            return Self::deserialize(WithoutTrailing::new(deserializer, 11));
        }
        if decoding_before(READER_STOP_ATTRIBUTION) {
            return Self::deserialize(WithoutTrailing::new(deserializer, 10));
        }
        if decoding_before(COMPACTION_STATUS) {
            return Self::deserialize(WithoutTrailing::new(deserializer, 9));
        }
        if decoding_before(PLAN_TURN) {
            return Self::deserialize(WithoutTrailing::new(deserializer, 8));
        }
        if decoding_before(BACKGROUND_WORK) {
            return Self::deserialize(WithoutTrailing::new(deserializer, 7));
        }
        if decoding_before(RETURNED_DRAFTS) {
            return Self::deserialize(WithoutTrailing::new(deserializer, 6));
        }
        if decoding_before(NEXT_PERMISSION_MODE) {
            return Self::deserialize(WithoutTrailing::new(deserializer, 5));
        }
        if decoding_before(GRANTED_ACCESS) {
            // chat.open_history.v1 recorded this snapshot as a named struct.
            return Self::deserialize(WithoutTrailing::new(deserializer, 1).keeping_names());
        }
        Self::deserialize(deserializer)
    }
}

/// What became of a request to hand the queued messages to the running turn
/// ([`Command::SendQueuedNow`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum SendNow {
    /// Asked for. The provider has not yet said how the turn will make way,
    /// or is still admitting a queued message the request has to name.
    Requested,
    /// The turn takes the messages in without being stopped: whatever it was
    /// waiting on carries on out of its way.
    Delivering,
    /// The turn could not take them in, so it was stopped and the messages
    /// start the next one.
    Stopped,
    /// Nothing was waiting that could go early; what is queued goes when the
    /// turn reaches it.
    Declined,
}

impl SendNow {
    /// Whether the request is still being carried out, so asking again would
    /// only repeat it.
    pub fn in_flight(self) -> bool {
        self != Self::Declined
    }
}

/// How many transcript items lie on each side of the presented window.
///
/// An item the window shows only some parts of counts as inside it.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct HistoryExtent {
    /// Cached items before the window.
    pub before: u64,
    /// Cached items after the window.
    pub after: u64,
    /// Items before the cached ones that the provider has not handed over,
    /// as it reported them: `None` when it cannot tell how many, although
    /// `has_earlier` then still says that there are some.
    pub unfetched: Option<u64>,
}

impl HistoryExtent {
    /// How many items the whole cached conversation holds, given how many
    /// the window holds. That is items, not rows: a long message the window
    /// shows as several parts is one item.
    pub fn total(self, window_items: usize) -> u64 {
        self.before + window_items as u64 + self.after
    }
    /// How many items, cached or not, are known to come before the window.
    pub fn earlier(self) -> u64 {
        self.before + self.unfetched.unwrap_or(0)
    }
}

/// When a provider takes a message it is holding.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Deserialize)]
pub enum QueueDelivery {
    /// At the provider's next delivery boundary inside the running turn.
    NextStep,
    /// As a turn of its own, once the running one has ended.
    #[default]
    NextTurn,
    /// Already handed to the running turn or provider process (for example an
    /// ACP steered message or an OMP external follow-up), which the agent reads
    /// at its next step. Presented under the unified `"Queued"` / `"Next step"`
    /// UI while gating out local edit, remove, reorder, and Send now actions
    /// that cannot act on an already-handed message.
    WithAgent,
}

/// As derived, except that a client from before `WithAgent` was added is sent
/// `NextStep`, which it shows as going in at the agent's next step.
impl Serialize for QueueDelivery {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let delivery = match self {
            Self::WithAgent
                if crate::terminal_ipc::encoding_before(crate::terminal_ipc::QUEUE_WITH_AGENT) =>
            {
                Self::NextStep
            }
            delivery => *delivery,
        };
        let name = match delivery {
            Self::NextStep => "NextStep",
            Self::NextTurn => "NextTurn",
            Self::WithAgent => "WithAgent",
        };
        serializer.serialize_unit_variant("QueueDelivery", delivery as u32, name)
    }
}

/// The messages the person sent into the running turn that its provider has
/// yet to say it read, besides those in its queue.
#[cfg(feature = "host")]
#[derive(Debug, Clone, Default, PartialEq, Eq)]
#[doc(hidden)]
pub enum UnreadPrompts {
    /// Nothing says: the conversation's helper predates the question, or its
    /// provider's adapter has no answer.
    #[default]
    Unsaid,
    /// The adapter joined the turn under way, so there may be some that it
    /// never saw.
    Lost,
    /// These, oldest first, with an attachment for each picture.
    Known(Vec<QueuedMessage>),
}

/// The provider's answer to a request to remove a queued message.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct QueueRemoval {
    pub id: String,
    /// Whether the message left the queue without being delivered.
    pub removed: bool,
}

impl QueueRemoval {
    /// Answers kept for a client that reads snapshots rather than events.
    pub const LIMIT: usize = 32;
}

/// A bounded preview of pending provider input, independent of history pages.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct QueuedMessage {
    pub id: String,
    pub text: String,
    /// Whether `text` and `attachments` are the whole message, so that taking
    /// it back puts in the composer exactly what was queued.
    #[serde(default)]
    pub editable: bool,
    #[serde(default)]
    pub delivery: QueueDelivery,
    /// The files queued with the message, where the provider names them.
    #[serde(default)]
    pub attachments: Vec<Attachment>,
}

/// Authenticated final input of one retired provider, with the account
/// identity the daemon captured when that provider started, if available.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ExitedQueue {
    pub messages: Vec<QueuedMessage>,
    pub account_scope: Option<[u8; 32]>,
    /// The provider's final thread, which may differ from an issued alias.
    pub confirmed_session: Option<String>,
}

/// Identity of the exact ordered input in a retired queue. A direct actor can
/// be replaced at the same session ID, so the session alone is insufficient.
pub fn exited_queue_fingerprint<'a>(ids: impl IntoIterator<Item = &'a str>) -> [u8; 32] {
    use sha2::{Digest, Sha256};

    let mut hash = Sha256::new();
    for id in ids {
        hash.update((id.len() as u64).to_le_bytes());
        hash.update(id.as_bytes());
    }
    hash.finalize().into()
}

/// A fork, and what its own process has to put right before anything begins
/// there.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ForkMade {
    /// Its conversation's ID.
    pub id: String,
    /// The permission mode it is to have, which is the one chosen last in the
    /// chat it was made from. `None` where that has none with a name.
    pub permission_mode: Option<String>,
    /// Whether the provider has taken that mode for it.
    pub confirmed: bool,
    /// What its process has to finish, as [`Snapshot::left_to_do`] tells it.
    pub left_to_do: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BranchPoint {
    pub id: String,
    pub label: String,
}

/// A denied tool call is advisory evidence, never a pending approval to replay.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PermissionDenial {
    pub tool_use_id: String,
    pub tool_name: String,
    /// Exact JSON, represented as text for the postcard IPC codec.
    pub tool_input: Option<String>,
    pub reason: String,
    pub reason_type: Option<String>,
    pub agent_id: Option<String>,
}

impl PermissionDenial {
    pub const LIMIT: usize = 64;
    pub const INPUT_LIMIT: usize = 64 * 1024;
}

impl QueuedMessage {
    pub const LIMIT: usize = 128;
    pub const PREVIEW_BYTES: usize = 16 * 1024;
    /// What ends the text of a message that is only listed by its beginning.
    pub const CUT: &str = "\n[Queue preview truncated]";
    pub fn new(mut id: String, mut text: String) -> Self {
        id.truncate(id.floor_char_boundary(256));
        let whole = text.len() <= Self::PREVIEW_BYTES;
        if !whole {
            text.truncate(text.floor_char_boundary(Self::PREVIEW_BYTES));
            text.push_str(Self::CUT);
        }
        Self {
            id,
            text,
            editable: whole,
            delivery: QueueDelivery::default(),
            attachments: Vec::new(),
        }
    }

    /// What of this the person wrote, or `None` when another agent or cagents
    /// itself sent all of it, by what its text says of its sender. A helper
    /// from before v0.2.23 lists an agent's prompt with the person's messages,
    /// and saved queues still hold such ones. Words that may be the person's
    /// are never taken for another's.
    pub fn persons_text(&self) -> Option<Cow<'_, str>> {
        // The end of a cut message is gone, and with it what would tell whether
        // more follows a frame. No agent's prompt is queued with files.
        if self.cut_text().is_some()
            || !self.attachments.is_empty()
            || !asked::sent_by_others(&self.text)
        {
            return Some(Cow::Borrowed(&self.text));
        }
        crate::agent_execution::mailbox::persons_words(&self.text).map(Cow::Owned)
    }

    /// Whether [nothing in this](Self::persons_text) is the person's.
    pub fn sent_by_others(&self) -> bool {
        self.persons_text().is_none()
    }

    /// Which agent, or cagents, the text says [sent all of
    /// it](Self::sent_by_others), as a notice names them.
    pub fn named_sender(&self) -> Option<String> {
        if !self.sent_by_others() {
            return None;
        }
        if worded_by_cagents(&self.text) {
            return Some(crate::agent_execution::mailbox::Party::cagents().label());
        }
        crate::agent_execution::mailbox::named_sender(&self.text)
    }

    /// The beginning of the message, when that is all its text holds of it.
    pub fn cut_text(&self) -> Option<&str> {
        self.text.strip_suffix(Self::CUT).filter(|_| !self.editable)
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Subagent {
    /// The parent conversation's tool-use ID, which also keys child frames.
    pub id: String,
    pub kind: String,
    pub description: String,
    pub status: ToolStatus,
    #[serde(default)]
    pub model: Option<String>,
    #[serde(default)]
    pub waiting: bool,
    #[serde(default)]
    pub detail: String,
    /// Whether it runs apart from the turn that started it, so that the turn
    /// ending, or being cancelled, does not of itself end it.
    #[serde(default)]
    pub background: bool,
    pub items: Vec<std::sync::Arc<Item>>,
}

/// A subagent as its provider's tools address it, where that is not by the ID
/// its conversation lists it under: Claude Code names an agent to
/// `SendMessage`, `TaskStop` and `TaskOutput` by its agent ID, not by the tool
/// call that started it. Not part of a snapshot, whose layout older peers
/// share; see `ServerMessage::ChatAgentAddresses`.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub struct AgentAddress {
    /// What the provider calls the agent.
    pub address: String,
    /// The ID the conversation's snapshot lists the agent under.
    pub subagent: String,
}

/// The tool an Antigravity step ran. The ACP adapter shows its name, or the
/// title Antigravity gives it, "Run send_message", where that came alone.
pub fn antigravity_tool(name: &str) -> &str {
    name.strip_prefix("Run ").unwrap_or(name)
}

/// The task a Codex agent was given, in words, as its agent path names it:
/// `/root/descendants_design` reads as Descendants design. Codex's second
/// multi-agent version gives each agent a path from the root agent, whose
/// last part is the name its parent chose for the task.
pub fn codex_agent_task(path: &str) -> Option<String> {
    // The root agent is the conversation itself, not a task.
    if path.trim_matches('/') == "root" {
        return None;
    }
    let task = path
        .rsplit('/')
        .find(|part| !part.trim().is_empty())?
        .split(['_', '-', ' '])
        .filter(|word| !word.is_empty())
        .take(32)
        .collect::<Vec<_>>()
        .join(" ");
    let mut letters = task.chars();
    let first = letters.next()?;
    Some(first.to_uppercase().chain(letters).take(120).collect())
}

/// A thread-listing observation for a child whose transcript and later
/// status changes aren't subscribed. It travels in the existing detail field.
pub const UNLOADED_CHILD_RUNNING: &str = "Last seen running · transcript not loaded";

/// As [`UNLOADED_CHILD_RUNNING`], for a child the listing reported not to be
/// running. Nothing has read how its last turn ended.
pub const UNLOADED_CHILD: &str = "Transcript not loaded";

/// Where a subagent stands, as every surface that counts or groups
/// subagents reads it: the conversation's status line, the subagent strip and
/// its chooser, and what the conversation waits for. Reading it from one place
/// keeps them from disagreeing about the same child.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum SubagentPhase {
    /// Running, and asking nothing of anyone.
    Working,
    /// Alive, waiting on its own background work; it asks nothing of anyone
    /// either.
    OnBackgroundWork,
    /// Running, and waiting for the reader's answer.
    Asking,
    Failed,
    /// Succeeded, stopped, ended or denied: its work is over.
    Finished,
    /// Known only from its provider's listing, whose transcript this
    /// connection doesn't follow: neither at work nor over, as far as anything
    /// here knows. A failure the listing reports is [`Self::Failed`].
    Earlier,
}

impl SubagentPhase {
    /// Whether the child is still going: working, asking, or waiting on its
    /// own background work.
    pub fn is_live(self) -> bool {
        matches!(self, Self::Working | Self::OnBackgroundWork | Self::Asking)
    }
}

impl Subagent {
    /// What stands in for the state of a child known only from its provider's
    /// thread listing, whose transcript this connection doesn't follow. A
    /// failure is an outcome the listing itself reports, so it is shown.
    pub fn unloaded(&self) -> Option<&'static str> {
        match self.status {
            ToolStatus::Running => self.last_seen_running().then_some(UNLOADED_CHILD_RUNNING),
            ToolStatus::Failed => None,
            _ => self.listed_only().then_some(UNLOADED_CHILD),
        }
    }

    /// Whether the child is known only from its provider's thread listing.
    pub fn listed_only(&self) -> bool {
        self.last_seen_running()
            || self.status != ToolStatus::Running && self.detail == UNLOADED_CHILD
    }

    pub fn last_seen_running(&self) -> bool {
        self.status == ToolStatus::Running && self.detail == UNLOADED_CHILD_RUNNING
    }

    /// Live work that this connection can still observe and act on, as its
    /// [`Self::phase`] shows: a child known only from a listing is not.
    pub fn is_live(&self) -> bool {
        self.phase().is_live()
    }

    pub fn is_running(&self) -> bool {
        self.status == ToolStatus::Running && !self.last_seen_running()
    }

    /// Where the child stands; see [`SubagentPhase`].
    pub fn phase(&self) -> SubagentPhase {
        if self.unloaded().is_some() {
            return SubagentPhase::Earlier;
        }
        match self.status {
            ToolStatus::Running if self.waiting => SubagentPhase::Asking,
            ToolStatus::Running => SubagentPhase::Working,
            ToolStatus::Waiting => SubagentPhase::OnBackgroundWork,
            ToolStatus::Failed => SubagentPhase::Failed,
            ToolStatus::Succeeded
            | ToolStatus::Stopped
            | ToolStatus::Ended
            | ToolStatus::Denied => SubagentPhase::Finished,
        }
    }

    /// Delegated work, running or waiting on its own background work, that
    /// cancelling the parent's turn would also stop, where the provider's
    /// interrupt does not spare it. Claude Code's interrupt kills a waiting
    /// agent and its own background work as it does a running one.
    pub fn stopped_by_interrupt(&self, capabilities: &Capabilities) -> bool {
        self.is_live() && self.background && capabilities.interrupt_stops_background
    }
}

#[cfg(feature = "host")]
impl Event {
    /// The subagent this brings whole items of, live or from its history,
    /// and those items.
    pub fn subagent_items(&self) -> Option<(&str, &[Item])> {
        match self {
            Self::SubagentItem { id, item } => Some((id, std::slice::from_ref(item))),
            Self::SubagentHistory { id, items } => Some((id, items)),
            _ => None,
        }
    }
}

/// Route transcript content without letting child status, identity or usage
/// overwrite the parent conversation. Adapters keep independent child state.
#[cfg(feature = "host")]
pub fn child_events(id: &str, events: Vec<Event>) -> Vec<Event> {
    events
        .into_iter()
        .flat_map(|event| match event {
            Event::Item(item) => vec![Event::SubagentItem {
                id: id.into(),
                item,
            }],
            Event::TextDelta {
                id: item_id,
                role,
                thinking,
                delta,
            } => vec![Event::SubagentTextDelta {
                id: id.into(),
                item_id,
                role,
                thinking,
                delta,
            }],
            Event::OutputDelta {
                id: item_id,
                offset,
                delta,
            } => vec![Event::SubagentOutputDelta {
                id: id.into(),
                item_id,
                offset,
                delta,
            }],
            Event::ItemsRemoved { ids } => vec![Event::SubagentItemsRemoved { id: id.into(), ids }],
            Event::History { items, .. } | Event::LatestHistory { items, .. } => {
                vec![Event::SubagentHistory {
                    id: id.into(),
                    items,
                }]
            }
            _ => Vec::new(),
        })
        .collect()
}

/// What this conversation currently waits for in its direct delegated work.
#[derive(Debug, Default)]
pub struct SubagentActivity<'a> {
    pub working: usize,
    pub waiting: usize,
    pub on_background_work: usize,
    pub failed: Vec<&'a Subagent>,
}

impl Snapshot {
    pub fn subagent_activity(&self) -> SubagentActivity<'_> {
        let mut activity = SubagentActivity::default();
        for agent in &self.subagents {
            match agent.phase() {
                SubagentPhase::Working => activity.working += 1,
                SubagentPhase::Asking => activity.waiting += 1,
                SubagentPhase::OnBackgroundWork => activity.on_background_work += 1,
                SubagentPhase::Failed => activity.failed.push(agent),
                SubagentPhase::Finished | SubagentPhase::Earlier => {}
            }
        }
        activity
    }

    /// Drop renderable history while retaining provider continuity, controls,
    /// activity and pending interactions. Only the UI client's disposable copy
    /// uses this: the daemon still owns paging and the authoritative transcript.
    #[cfg(any(
        feature = "ui",
        all(any(test, feature = "test-support"), feature = "host")
    ))]
    pub fn evict_transcript(&mut self) {
        self.items = Vec::new();
        for child in &mut self.subagents {
            child.items = Vec::new();
        }
    }

    /// [`Self::evict_transcript`] for a snapshot others may hold. One without
    /// a transcript stays shared: copying it repeats every list of models,
    /// commands and skills.
    #[cfg(any(
        feature = "ui",
        all(any(test, feature = "test-support"), feature = "host")
    ))]
    pub fn evict_shared_transcript(this: &mut std::sync::Arc<Self>) {
        if !this.items.is_empty() || this.subagents.iter().any(|child| !child.items.is_empty()) {
            std::sync::Arc::make_mut(this).evict_transcript();
        }
    }

    /// Logical body bytes referenced by this owner, not unique heap bytes:
    /// immutable items can be Arc-shared with other snapshots and caches.
    #[cfg(any(
        feature = "ui",
        all(any(test, feature = "test-support"), feature = "host")
    ))]
    pub fn transcript_bytes(&self) -> usize {
        self.items
            .iter()
            .chain(self.subagents.iter().flat_map(|child| &child.items))
            .fold(0usize, |bytes, item| {
                bytes.saturating_add(item.content.byte_len())
            })
    }

    /// Whether the conversation's own turn is under way or awaiting the user,
    /// apart from its background children: the states in which it takes no
    /// prompt, and which no usage limit from an earlier turn stops.
    pub fn turn_accepted(&self) -> bool {
        self.busy || self.waiting || !self.open_requests().is_empty()
    }
    /// The requests an answer can still reach. One whose provider exited
    /// stays among `requests` for its reader, with whatever they typed for
    /// it, but nothing waits on it any more.
    pub fn open_requests(&self) -> &[Request] {
        if self.exited { &[] } else { &self.requests }
    }
    /// Whether closing the conversation now would end or abandon something:
    /// its turn, a question to the user, or a subagent working or waiting on
    /// its own background work.
    pub fn holds_work(&self) -> bool {
        self.turn_accepted() || self.subagents.iter().any(Subagent::is_live)
    }
    /// Whether the running turn is being stopped: see [`TURN_STOPPING`].
    pub fn stopping(&self) -> bool {
        self.busy && self.detail == TURN_STOPPING
    }
    /// Whether the provider would take what is queued ahead of its turn:
    /// into the running turn, or, held after a stop or a refusal, with no
    /// turn under way to carry it.
    pub fn queue_can_go_early(&self) -> bool {
        let capabilities = &self.capabilities;
        (capabilities.send_queued_now && self.busy) || (capabilities.queue_holds && !self.busy)
    }
    /// Whether Send now can be asked for this moment: one already on its way
    /// is not asked for twice, one the provider declined is not asked again
    /// until the queue changes, and a turn being stopped takes nothing until
    /// it has.
    pub fn send_now_askable(&self) -> bool {
        self.queue_can_go_early()
            // What is already with the agent has nowhere earlier to go.
            && self
                .queued_messages
                .iter()
                .any(|message| message.delivery != QueueDelivery::WithAgent)
            && self.send_now.is_none()
            && !self.stopping()
            && !self.exited
            && self.read_only_reason.is_none()
    }
    /// Parent prompt controls use `busy`; card activity includes delegated
    /// work. A subagent waiting on its own background work, such as a test
    /// run or a server it started, is still at work: it reports back when
    /// that work ends, so the conversation it serves has not finished.
    pub fn is_working(&self) -> bool {
        self.busy || self.subagents.iter().any(Subagent::is_live)
    }
    pub fn activity(&self) -> ActivityState {
        if self.exited {
            ActivityState::Unknown
        } else if let Some(request) = leading_request(&self.requests) {
            request.wait()
        } else if self.waiting
            || self
                .subagents
                .iter()
                .any(|agent| agent.waiting && agent.is_running())
        {
            ActivityState::Waiting
        } else if self.model_at_work() {
            ActivityState::Working
        } else if self.is_working() {
            ActivityState::Background
        } else if !self.left_running.is_empty() {
            ActivityState::LeftRunning
        } else if !self.schedule.paused && self.schedule.pending_until().is_some() {
            ActivityState::Scheduled
        } else {
            ActivityState::Idle
        }
    }

    /// Whether the agent is done with what it was asked, whatever it left
    /// running or scheduled: no turn is open, nothing is asked of the user,
    /// and no subagent goes on.
    pub fn has_finished(&self) -> bool {
        let activity = self.activity();
        activity.at_rest() && !activity.is_unfinished()
    }

    /// Whether the agent or a subagent of it works itself, rather than
    /// waiting for what it left running.
    fn model_at_work(&self) -> bool {
        (self.busy && !self.waits_on_background_work())
            || self
                .subagents
                .iter()
                .any(|agent| agent.phase() == SubagentPhase::Working)
    }

    /// Whether the running turn is held open only by tasks the agent left in
    /// the background; see [`WAITING_ON_BACKGROUND_WORK`].
    pub fn waits_on_background_work(&self) -> bool {
        self.busy && self.detail == WAITING_ON_BACKGROUND_WORK
    }

    /// Whether the plan is pinned over the conversation, and if so whether
    /// the agent is at work on its step in hand. The plan last changed in
    /// `plan_turn`, or in `fallback_plan_turn` where the daemon didn't say.
    ///
    /// It is pinned through the turn that last changed it. Only that turn is
    /// at work on its step in hand: a later one may be about anything else
    /// until it changes the plan again. A finished plan is put away once a
    /// later turn starts; an unfinished one stays while the next turn runs,
    /// which may take it up again, and is put away once a turn has ended
    /// without touching it.
    pub fn pinned_plan(&self, fallback_plan_turn: u64) -> Option<bool> {
        if self.plan.is_empty() {
            return None;
        }
        let plan_turn = self.plan_turn.unwrap_or(fallback_plan_turn);
        let current = plan_turn == self.turn_generation;
        let finished = self.plan.iter().all(|step| step.status == PlanState::Done);
        let resumable = !finished
            && self.turn_accepted()
            && self.turn_generation.checked_sub(plan_turn) == Some(1);
        (current || resumable).then(|| current && self.works_on_plan())
    }

    /// Whether the agent is at work on its plan's step in hand. A turn that
    /// ended, or one waiting on the reader, leaves the step pointed at
    /// instead: a spinner there would say work goes on that doesn't.
    /// A turn kept open only by background commands is not at work on it
    /// either.
    pub fn works_on_plan(&self) -> bool {
        self.busy && !self.waiting && self.requests.is_empty() && !self.waits_on_background_work()
    }

    /// What goes on for an agent that does nothing itself, in the states
    /// that say so: [`ActivityState::Background`],
    /// [`ActivityState::LeftRunning`] and [`ActivityState::Scheduled`].
    pub fn background(&self) -> Option<Background> {
        matches!(
            self.activity(),
            ActivityState::Background | ActivityState::LeftRunning | ActivityState::Scheduled
        )
        .then(|| Background {
            tasks: self.left_running.clone(),
            subagents: u32::try_from(self.subagent_activity().on_background_work)
                .unwrap_or(u32::MAX),
            wakes_at: self.schedule.next_run(0),
        })
    }
}
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum PromptMode {
    Send,
    Steer,
    Queue,
}
/// A logical text source, independent of loaded transcript part IDs.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub enum TextCopyScope {
    Conversation,
    Subagent { id: String },
}

/// Owned-source authority for the exact committed prefix shown by a publication.
/// Appends preserve the revision; authoritative replacement invalidates it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TextCopySource {
    pub cache: uuid::Uuid,
    pub scope: TextCopyScope,
    pub token: u64,
    pub revision: u64,
    pub bytes: u64,
}

/// A message's body is presented in parts of at most this many bytes, so one
/// enormous message stays pageable. A step's input and output are never cut
/// into parts: a long one is presented as an excerpt of its start and end.
pub const TRANSCRIPT_PART_BYTES: usize = 128 * 1024;

/// A transcript window presents items of at most this many bytes in all; the
/// reader pages to see more.
pub const TRANSCRIPT_WINDOW_BYTES: usize = 3 * 1024 * 1024;

/// A size in bytes, rounded for reading at a glance: `4.2 MB`, `850 KB`.
pub fn approximate_size(bytes: u64) -> String {
    const UNITS: [&str; 4] = ["B", "KB", "MB", "GB"];
    let mut value = bytes as f64;
    let mut unit = 0;
    while value >= 1000.0 && unit + 1 < UNITS.len() {
        value /= 1000.0;
        unit += 1;
    }
    if unit == 0 || value >= 100.0 {
        format!("{value:.0} {}", UNITS[unit])
    } else {
        format!("{value:.1} {}", UNITS[unit])
    }
}

const EXCERPT_GAP_OPEN: &str = "\u{22ef} ";
const EXCERPT_GAP_CLOSE: &str = " not shown \u{22ef}";

/// The line a step's long input or output is shown with between its start
/// and end, saying how much of it lies between them.
pub fn excerpt_gap(omitted: u64) -> String {
    format!(
        "{EXCERPT_GAP_OPEN}{}{EXCERPT_GAP_CLOSE}\n",
        approximate_size(omitted)
    )
}

/// Whether a step's input or output, as a transcript row presents it, is an
/// excerpt: it holds a line [`excerpt_gap`] wrote.
pub fn is_excerpt(text: &str) -> bool {
    text.match_indices(EXCERPT_GAP_CLOSE).any(|(at, _)| {
        text[text[..at].rfind('\n').map_or(0, |start| start + 1)..at]
            .strip_prefix(EXCERPT_GAP_OPEN)
            .is_some_and(|size| !size.is_empty())
    })
}

/// Where a presented part after the first sits in its transcript item. The
/// first part keeps the item's own ID; each later part's ID names the item,
/// the part's position, the item's layout and the byte range it shows of each
/// paged field.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TranscriptPart<'a> {
    pub item: &'a str,
    pub index: usize,
    pub layout: &'a str,
    pub fields: [(usize, usize); 2],
}

impl<'a> TranscriptPart<'a> {
    const MARKER: &'static str = ":native-part:";

    pub fn id(&self) -> String {
        let [(start0, end0), (start1, end1)] = self.fields;
        format!(
            "{}{}{}:{}:{start0}-{end0}:{start1}-{end1}",
            self.item,
            Self::MARKER,
            self.index,
            self.layout
        )
    }

    /// Reads a later part's ID. A provider's own ID can contain the marker,
    /// so a match is only a claim that callers check against the bytes.
    pub fn parse(id: &'a str) -> Option<Self> {
        let (item, rest) = id.rsplit_once(Self::MARKER)?;
        let mut fields = rest.split(':');
        let index = fields.next()?.parse().ok().filter(|index| *index > 0)?;
        let layout = fields.next()?;
        let mut range = || {
            let (start, end) = fields.next()?.split_once('-')?;
            let range = (start.parse().ok()?, end.parse().ok()?);
            (range.0 <= range.1).then_some(range)
        };
        let ranges = [range()?, range()?];
        fields.next().is_none().then_some(Self {
            item,
            index,
            layout,
            fields: ranges,
        })
    }
}

/// Keep each reply at the existing transcript chunk size, far below the IPC
/// frame ceiling. A single clipboard operation may collect one 30 MiB Claude
/// envelope, with headroom; longer accumulated streams fail explicitly.
pub const TEXT_COPY_PAGE_BYTES: usize = TRANSCRIPT_PART_BYTES;
pub const TEXT_COPY_LIMIT_BYTES: usize = 32 * 1024 * 1024;
/// Why a copy whose text changed before it finished put nothing on the
/// clipboard. The store refuses with it, and the UI shows it.
pub const TEXT_COPY_CHANGED: &str = "This text changed while copying. Copy it again.";
/// Why a copy whose text the local cache no longer holds put nothing on the
/// clipboard. The stores refuse with it, and the UI shows it. It names no
/// kind of text: it answers a message's Copy, a step's output and a
/// subagent's text alike.
pub const TEXT_COPY_UNAVAILABLE: &str = "This text is no longer saved here, so it can't be copied.";

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TextCopyPage {
    pub source: TextCopySource,
    pub offset: u64,
    pub text: String,
    pub done: bool,
}

/// Body-free authority aligned with the items of the same snapshot. Keeping
/// source identity outside Item avoids changing provider-owned item IDs.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct TextCopySources {
    /// Changes only when canonical parent text is rewritten, removed, or reset.
    /// Paging and verified append preserve pending clipboard authority. An
    /// unrelated destructive edit conservatively cancels a pending copy too.
    #[serde(default)]
    pub conversation_revision: u64,
    pub conversation: Vec<Option<TextCopySource>>,
    pub children: std::collections::BTreeMap<String, Vec<Option<TextCopySource>>>,
}

/// Codex's command for the goal it keeps working on.
pub const GOAL_COMMAND: &str = "goal";

/// What follows `/goal`, when `text` is that command.
pub fn goal_arguments(text: &str) -> Option<&str> {
    let rest = text.trim().strip_prefix('/')?;
    let end = rest.find(char::is_whitespace).unwrap_or(rest.len());
    let (name, arguments) = rest.split_at(end);
    name.eq_ignore_ascii_case(GOAL_COMMAND)
        .then(|| arguments.trim_start())
}

impl Command {
    /// The pending request this answers, whichever way it does.
    pub fn answered_request(&self) -> Option<&str> {
        match self {
            Self::Answer { request_id, .. } | Self::RevisePlan { request_id, .. } => {
                Some(request_id)
            }
            _ => None,
        }
    }

    /// Whether a person who sends this directs the agent from then on, rather
    /// than only reading its conversation.
    pub fn directs_agent(&self) -> bool {
        match self {
            Self::Prompt { .. }
            | Self::Interrupt
            | Self::StopSubagent { .. }
            | Self::Answer { .. }
            | Self::RevisePlan { .. }
            | Self::SetModel { .. }
            | Self::SetFastMode { .. }
            | Self::SetPermissionMode { .. }
            | Self::UpdatePermissionSettings { .. }
            | Self::DismissPermissionDenial { .. }
            | Self::Compact
            | Self::Slash { .. }
            | Self::RemoveQueued { .. }
            | Self::StartQueued { .. }
            | Self::SetInterruptMode { .. }
            | Self::Branch { .. }
            | Self::SendQueuedNow => true,
            // Showing another part of the conversation, or reading what is
            // known about it.
            Self::Refresh
            | Self::LoadEarlier
            | Self::LoadLater
            | Self::Seek { .. }
            | Self::LoadFileChanges { .. }
            | Self::LoadFileChangePatches { .. }
            | Self::ReadTextCopy { .. }
            | Self::ListBranches
            | Self::RefreshPermissions => false,
            // Verifying sign-in recovery repairs the conversation's account
            // state without sending work or speaking for the person, so held
            // agent and automation runs keep their owner and can go on.
            Self::ResumeAfterLogin { .. } => false,
            // A side question reads the conversation without joining it, so
            // asking one takes no agent over from its owner.
            Self::SideQuestion(_) => false,
            // Stopping a scheduled run, or running one the agent missed now,
            // leaves who directs the agent as it is. Only the daemon shows or
            // runs a schedule, so a person's request for either is refused
            // without taking anything over.
            Self::StopScheduled(_)
            | Self::RunMissed(_)
            | Self::ShowSchedule(_)
            | Self::RunScheduled { .. } => false,
        }
    }

    /// Whether this needs the provider back in a conversation the daemon let
    /// it go from while it was idle. Anything else is answered from what the
    /// conversation still holds.
    pub fn resumes_parked(&self) -> bool {
        matches!(
            self,
            Self::Prompt { .. }
                | Self::Slash { .. }
                | Self::Compact
                | Self::Branch { .. }
                | Self::ListBranches
                | Self::SetModel { .. }
                | Self::SetFastMode { .. }
                | Self::SetPermissionMode { .. }
                | Self::RefreshPermissions
                | Self::UpdatePermissionSettings { .. }
                | Self::DismissPermissionDenial { .. }
                | Self::SetInterruptMode { .. }
        )
    }

    /// Whether files go to the provider with this command.
    pub fn carries_attachments(&self) -> bool {
        matches!(
            self,
            Self::Prompt { attachments, .. } | Self::RevisePlan { attachments, .. }
                if !attachments.is_empty()
        )
    }

    /// Whether the message this carries is answered by the provider's own
    /// reply to it, rather than once it is written: one Oh My Pi is sent, or
    /// one Codex is given for its running turn, its queue or its goal. Without
    /// that reply the provider may have the message all the same, so its
    /// outcome is unknown and not a refusal.
    pub fn awaits_prompt_receipt(&self, provider: crate::agent::Provider) -> bool {
        use crate::agent::Provider;
        matches!(
            (provider, self),
            (
                Provider::Omp,
                Self::Prompt {
                    mode: PromptMode::Send,
                    ..
                }
            ) | (
                Provider::Codex,
                Self::Prompt {
                    mode: PromptMode::Steer | PromptMode::Queue,
                    ..
                } | Self::Slash { .. }
            )
        )
    }

    /// Whether `provider` only answers the command: no turn starts, and what
    /// the conversation does next stays as it was. Codex tells its goal for a
    /// bare `/goal`, and refuses `/goal edit`. Every other slash command that
    /// reaches a provider starts a turn there or changes something.
    pub fn only_asks(&self, provider: Provider) -> bool {
        let (Self::Slash { command: text } | Self::Prompt { text, .. }) = self else {
            return false;
        };
        provider == Provider::Codex
            && goal_arguments(text).is_some_and(|arguments| {
                arguments.is_empty() || arguments.eq_ignore_ascii_case("edit")
            })
    }

    /// Whether the command gives the provider work: a turn, a reply to its
    /// question, or a queued or provider command it runs.
    ///
    /// Exhaustive on purpose, so that a new command has to be classified.
    pub fn gives_work(&self) -> bool {
        match self {
            Self::ResumeAfterLogin { .. }
            | Self::Prompt { .. }
            | Self::Answer { .. }
            | Self::RevisePlan { .. }
            | Self::Compact
            | Self::Slash { .. }
            | Self::StartQueued { .. }
            | Self::Branch { .. }
            | Self::RunScheduled { .. } => true,
            Self::Interrupt
            | Self::StopSubagent { .. }
            | Self::SetModel { .. }
            | Self::SetFastMode { .. }
            | Self::SetPermissionMode { .. }
            | Self::RefreshPermissions
            | Self::UpdatePermissionSettings { .. }
            | Self::DismissPermissionDenial { .. }
            | Self::Refresh
            | Self::LoadEarlier
            | Self::RemoveQueued { .. }
            | Self::SetInterruptMode { .. }
            | Self::ListBranches
            | Self::LoadLater
            | Self::LoadFileChanges { .. }
            | Self::LoadFileChangePatches { .. }
            | Self::ReadTextCopy { .. }
            // The messages it hurries gave their work when they were queued,
            // and asking twice changes nothing.
            | Self::Seek { .. }
            | Self::SendQueuedNow
            // A side question is answered beside the conversation: no turn
            // starts, and nothing the provider does on it lasts.
            | Self::SideQuestion(_)
            // Stopping takes work away, and showing changes nothing. A
            // missed run the reader runs now is handed over by the daemon,
            // as any scheduled run is.
            | Self::StopScheduled(_)
            | Self::RunMissed(_)
            | Self::ShowSchedule(_) => false,
        }
    }

    /// Whether the command is the changed files panel's query of the cached
    /// edit metadata, answered without involving the provider.
    ///
    /// Exhaustive on purpose, so that a new command has to be classified.
    pub fn queries_file_changes(&self) -> bool {
        match self {
            Self::LoadFileChanges { .. } | Self::LoadFileChangePatches { .. } => true,
            Self::ResumeAfterLogin { .. }
            | Self::Prompt { .. }
            | Self::Answer { .. }
            | Self::RevisePlan { .. }
            | Self::Compact
            | Self::Slash { .. }
            | Self::StartQueued { .. }
            | Self::Branch { .. }
            | Self::Interrupt
            | Self::StopSubagent { .. }
            | Self::SetModel { .. }
            | Self::SetFastMode { .. }
            | Self::SetPermissionMode { .. }
            | Self::RefreshPermissions
            | Self::UpdatePermissionSettings { .. }
            | Self::DismissPermissionDenial { .. }
            | Self::Refresh
            | Self::LoadEarlier
            | Self::RemoveQueued { .. }
            | Self::SetInterruptMode { .. }
            | Self::ListBranches
            | Self::LoadLater
            | Self::ReadTextCopy { .. }
            | Self::Seek { .. }
            | Self::SendQueuedNow
            | Self::SideQuestion(_)
            | Self::StopScheduled(_)
            | Self::RunMissed(_)
            | Self::ShowSchedule(_)
            | Self::RunScheduled { .. } => false,
        }
    }
}

/// The refusal of a schedule command by a provider cagents keeps no
/// schedule for.
pub const SCHEDULE_UNOWNED: &str = "cagents keeps no schedule for this conversation";

/// The refusal of a plan's changes by a conversation with no such plan.
pub const NO_PLAN: &str = "There is no plan here waiting to be changed";

/// What the sender of a message calls one send of it, the same each time it
/// asks: asked again under the same key, the actor reports what became of the
/// first send rather than sending it twice.
pub type DeliveryKey = uuid::Uuid;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum Command {
    /// Verify login on the same live actor without replaying any failed prompt.
    ResumeAfterLogin {
        failure: String,
        expected: Option<crate::account::Identity>,
    },
    Prompt {
        text: String,
        attachments: Vec<Attachment>,
        mode: PromptMode,
    },
    Interrupt,
    /// Stops one subagent, addressed by [`Subagent::id`], and nothing else:
    /// the parent's turn and the other subagents carry on.
    StopSubagent {
        id: String,
    },
    Answer {
        request_id: String,
        action: String,
        answers: Vec<Answer>,
    },
    SetModel {
        model: String,
        reasoning: Option<String>,
    },
    SetFastMode {
        enabled: bool,
    },
    SetPermissionMode {
        mode: String,
    },
    RefreshPermissions,
    UpdatePermissionSettings {
        update: PermissionSettingsUpdate,
    },
    DismissPermissionDenial {
        tool_use_id: String,
    },
    Compact,
    Refresh,
    LoadEarlier,
    /// Provider slash commands are sent through its own command dispatcher.
    Slash {
        command: String,
    },
    /// Mutate an authoritative provider queue entry, never a transcript item.
    RemoveQueued {
        id: String,
    },
    StartQueued {
        id: String,
    },
    SetInterruptMode {
        mode: String,
    },
    ListBranches,
    Branch {
        id: Option<String>,
    },
    /// Read the next bounded window of already cached transcript history.
    LoadLater,
    /// Read cached provider edit metadata; never asks the provider to do work.
    LoadFileChanges {
        request_id: u64,
        after: Option<FileChangeKey>,
    },
    LoadFileChangePatches {
        request_id: u64,
        key: FileChangeKey,
        cursor: Option<FilePatchCursor>,
        revision: u64,
    },
    /// Read only the exact Store-owned source prefix; never invokes a provider.
    ReadTextCopy {
        source: TextCopySource,
        offset: u64,
    },
    /// Hand everything queued to the running turn now, without stopping its
    /// subagents or background work. Carried only where
    /// [`Capabilities::send_queued_now`] says so; [`Snapshot::send_now`]
    /// says how it went.
    SendQueuedNow,
    /// Present the cached window around the item at `index`, counted from the
    /// start of the cached conversation; never asks the provider for history.
    Seek {
        index: u64,
    },
    /// Asks a question beside the conversation, answered from its context
    /// without tools and kept out of its history: see [`SideQuestion`]. It
    /// neither waits for nor interrupts a running turn. Carried only where
    /// [`Capabilities::side_questions`] says so; the answer arrives as an
    /// [`Event::SideAnswer`] under the same `id`.
    SideQuestion(SideQuestion),
    /// Stops what the reader chose of the schedule cagents keeps for the
    /// conversation, at once and without a word to its agent. The daemon
    /// carries it out; a client sends it only where
    /// [`Capabilities::stops_schedule`] says so.
    StopScheduled(schedule::Stop),
    /// The schedule the daemon keeps for the conversation, which its actor
    /// shows as the provider's own. Only the daemon sends it.
    ShowSchedule(Schedule),
    /// Runs a prompt the daemon kept on schedule, as the next turn of an idle
    /// conversation: a job's, or with `wakeup` the loop's wakeup's. Only the
    /// daemon sends it.
    RunScheduled {
        prompt: String,
        wakeup: bool,
    },
    /// Runs what the reader chose of the jobs and wakeup that came due while
    /// the conversation's agent had exited ([`ScheduledJob::missed`]), as
    /// soon as the conversation can take it, late. The daemon carries it
    /// out; a client sends it only for what its schedule says was missed.
    RunMissed(schedule::Stop),
    /// Declines the plan `request_id` proposes with what the person wants
    /// changed, and hands over the files that go with it. One command, so a
    /// plan is never declined with half of what was said about it.
    RevisePlan {
        request_id: String,
        text: String,
        attachments: Vec<Attachment>,
    },
}

/// A question asked beside a conversation, the way Claude Code's `/btw` asks
/// one: the provider answers it from the conversation's context in a single
/// reply, uses no tools, and records neither the question nor the answer.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SideQuestion {
    /// The asker's name for this question, which its answer carries back.
    pub id: String,
    pub question: String,
    /// The side questions asked before this one in the same thread, oldest
    /// first, so a follow-up can refer to them.
    pub history: Vec<SideExchange>,
}

/// One side question and the answer it got.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SideExchange {
    pub question: String,
    pub answer: String,
}

impl SideQuestion {
    /// Whether `provider` has a native way to answer one at all; whether
    /// this conversation's version of it does is in its
    /// [capabilities](Capabilities::side_questions).
    pub fn native(provider: crate::agent::Provider) -> bool {
        use crate::agent::Provider;
        matches!(provider, Provider::Claude | Provider::Codex)
    }

    /// Why `provider` can't answer one here, for a person who asked.
    pub fn unavailable(provider: crate::agent::Provider) -> String {
        use crate::agent::Provider;
        let label = provider.label();
        match provider {
            _ if !Self::native(provider) => format!("{label} doesn't support side questions."),
            Provider::Claude => format!(
                "This version of {label} can't answer side questions. Update it to 2.1.268 or later."
            ),
            _ => format!("{label} can't answer side questions in this conversation."),
        }
    }

    /// `provider` refused one for `reason`, said as one sentence. A failure
    /// cagents recognises, such as a usage limit, is said as the transcript
    /// says it; any other reason is the provider's own first sentence, in
    /// its own words.
    pub fn refused(provider: crate::agent::Provider, reason: &str) -> String {
        if let Some(failure) = failure::Failure::parse(provider, reason) {
            return format!("{}.", failure.summary);
        }
        let label = provider.label();
        let headline = failure::headline(reason);
        let headline = headline.as_ref();
        let first = headline
            .find(". ")
            .map_or(headline, |end| &headline[..end])
            .trim()
            .trim_end_matches(['.', '!', ':'])
            .trim_end();
        if first.is_empty() {
            format!("{label} couldn't answer this side question.")
        } else {
            format!("{label} couldn't answer ({first}).")
        }
    }

    /// The longest question, in bytes, the composer sends.
    pub const MAX_QUESTION: usize = 16 * 1024;
    /// How many earlier exchanges a follow-up carries.
    pub const MAX_HISTORY: usize = 8;
    /// The most bytes of earlier exchanges a follow-up carries.
    pub const MAX_HISTORY_BYTES: usize = 256 * 1024;

    /// Refuses a question no provider should be sent.
    pub fn validate(&self) -> Result<(), &'static str> {
        if self.id.is_empty() || self.id.len() > 128 {
            return Err("Malformed side question identifier");
        }
        if self.question.trim().is_empty() {
            return Err("Write a question after /btw");
        }
        if self.question.len() > Self::MAX_QUESTION {
            return Err("This side question is too long");
        }
        let bytes: usize = self
            .history
            .iter()
            .map(|exchange| exchange.question.len() + exchange.answer.len())
            .sum();
        if self.history.len() > Self::MAX_HISTORY || bytes > Self::MAX_HISTORY_BYTES {
            return Err("This side question carries too much earlier conversation");
        }
        Ok(())
    }
}

/// What became of a [`SideQuestion`]. It is shown beside the conversation and
/// never enters its transcript, snapshot or history.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SideAnswer {
    /// The [`SideQuestion::id`] it answers.
    pub id: String,
    pub outcome: SideOutcome,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum SideOutcome {
    /// The provider's answer, as Markdown.
    Answered(String),
    /// Why there is no answer, in words for the person who asked.
    Failed(String),
}

impl SideAnswer {
    const MAX_TEXT_BYTES: usize = 256 * 1024;

    pub fn answered(id: impl Into<String>, text: impl Into<String>) -> Self {
        Self {
            id: id.into(),
            outcome: SideOutcome::Answered(text.into()),
        }
        .bounded()
    }

    pub fn failed(id: impl Into<String>, reason: impl Into<String>) -> Self {
        Self {
            id: id.into(),
            outcome: SideOutcome::Failed(reason.into()),
        }
        .bounded()
    }

    pub fn bounded(mut self) -> Self {
        self.outcome = match self.outcome {
            SideOutcome::Answered(text) if text.len() > Self::MAX_TEXT_BYTES => {
                SideOutcome::Failed("This side answer exceeds the size limit.".into())
            }
            SideOutcome::Failed(reason) if reason.len() > Self::MAX_TEXT_BYTES => {
                SideOutcome::Failed("The provider's explanation exceeds the size limit.".into())
            }
            outcome => outcome,
        };
        self
    }
}
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Answer {
    pub field: String,
    pub values: Vec<String>,
}

/// An answer given in the person's place, such as the Permission
/// reviewer's. The conversation takes it only while `expected`, exactly as
/// the reviewer read it, is still pending: an answer the person gave first,
/// or a request the provider withdrew or replaced, refuses it with
/// [`REVIEW_SUPERSEDED`]. The answer then goes the way the person's own
/// would, and `note` joins the transcript to say who gave it. Without an
/// answer, only the note is added, while the request is still pending.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReviewedAnswer {
    pub expected: Request,
    /// A [`Command::Answer`] to `expected`, or none to leave it pending.
    pub answer: Option<Command>,
    /// Whether the reviewer reads its answer as refusing the work, as its
    /// note says. The provider's own reading must agree.
    pub declines: bool,
    pub note: Item,
    /// When the reviewer stops waiting for this answer, in milliseconds since
    /// the epoch. An actor that takes it up later refuses it, so an answer
    /// whose sender gave up never lands after the reviewer is turned off.
    pub expires_at_ms: u64,
}

/// How a request to stop one task left running went.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum TaskStop {
    /// The agent took it. The task leaves
    /// [`Snapshot::left_running`] once it has ended.
    Taken,
    /// It wasn't stopped, and why.
    Refused(String),
    /// Nobody said whether it was.
    Unanswered,
}

/// How a request for a conversation from before one of the reader's messages
/// went.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum BranchedBefore {
    /// The conversation `chat` was made, and is to open in the permission
    /// `mode`, which was read after that. [`Snapshot::forked`] can name it
    /// earlier, but says nothing of a mode, so nobody opens it for that.
    Made { chat: String, mode: String },
    /// It wasn't, and why.
    Refused(String),
    /// Nobody said whether it was.
    Unanswered,
    /// Nothing came before the message, so there is nothing to copy. A new
    /// conversation may take it, in this permission mode.
    New(String),
}

/// The refusal of a conversation from before a message by an agent that can't
/// make one.
pub const BRANCHES_ELSEWHERE: &str = "This chat can't start a new one from an earlier message.";

/// The refusal of a second one while the first is being made.
pub const BRANCH_UNDER_WAY: &str = "A new chat is already starting from this one.";

/// Why one task left running wasn't stopped: it had ended by itself.
pub const TASK_NOT_RUNNING: &str = "It's no longer running";

/// Why an answer was refused: no prompt waits under the id it was read by.
/// An id names one prompt as it was asked, so another in its place has its own.
pub const PROMPT_GONE: &str = "That prompt is no longer waiting: it was answered, withdrawn or changed after you read it. Nothing was answered. Read what the chat asks now.";
/// Why a [`ReviewedAnswer`] was refused: its request is no longer pending
/// as it was read.
pub const REVIEW_SUPERSEDED: &str = "The request was already answered or has changed";
/// Why an answer that isn't the person's own was refused: its action grants
/// or refuses more than this one request, which only the person may do.
pub const REVIEW_LASTING: &str = "Only the person can give a lasting permission";
/// Why a [`ReviewedAnswer`] was refused: the provider reads its action the
/// other way from [`ReviewedAnswer::declines`], so its note would mislabel
/// it.
pub const REVIEW_DECLINES_OTHERWISE: &str = "The provider reads this answer the other way";
/// Why a [`ReviewedAnswer`] was refused: it reached the session after its
/// sender stopped waiting for it.
pub const REVIEW_LATE: &str = "The reviewer's answer reached the session too late";
/// Why an answer that isn't the person's own was refused: its request is
/// theirs alone; see [`Request::only_a_person_answers`].
pub const PERSON_ONLY: &str = "Only a person can answer this request";

impl ReviewedAnswer {
    /// Whether the answer, if any, answers `expected` and nothing else.
    pub fn is_consistent(&self) -> bool {
        self.answer
            .as_ref()
            .is_none_or(|answer| answers_only(&self.expected, answer))
    }
}

/// The person's answer to a request they read outside its conversation,
/// such as from a phone's notification. The conversation takes it only
/// while `expected`, exactly as they read it, is still pending, refusing it
/// otherwise with [`REVIEW_SUPERSEDED`]; and only for this one request,
/// refusing a lasting permission with [`ANSWER_LASTING`], which is given in
/// the conversation, and any action the provider reads as neither allowing
/// nor refusing it with [`ANSWER_NOT_PLAIN`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PendingAnswer {
    pub expected: Request,
    /// A [`Command::Answer`] to `expected`.
    pub answer: Command,
    /// When the sender stops waiting for it, in milliseconds since the
    /// epoch; refused with [`ANSWER_LATE`] after.
    pub expires_at_ms: u64,
}

impl PendingAnswer {
    /// Whether the answer answers `expected` and nothing else.
    pub fn is_consistent(&self) -> bool {
        answers_only(&self.expected, &self.answer)
    }
}

/// Whether `answer` answers `expected` with an action it offers.
fn answers_only(expected: &Request, answer: &Command) -> bool {
    match answer {
        Command::Answer {
            request_id, action, ..
        } => {
            *request_id == expected.id && expected.actions.iter().any(|choice| choice.id == *action)
        }
        _ => false,
    }
}

/// Why a [`PendingAnswer`] was refused: its action grants or refuses more
/// than this one request, or approves a plan into a mode that edits
/// unasked.
pub const ANSWER_LASTING: &str =
    "A lasting permission or a wider permission mode can only be given in the conversation";
/// Why a [`PendingAnswer`] was refused: its action neither allows nor
/// refuses this one request as the provider reads it, as one that ends the
/// turn does.
pub const ANSWER_NOT_PLAIN: &str =
    "Only allowing or refusing this one request can be answered outside the conversation";
/// Why a [`PendingAnswer`] may or may not have reached the provider: the
/// conversation took it but did not confirm it in time.
pub const ANSWER_UNCONFIRMED: &str =
    "The session didn't confirm the answer in time; it may or may not have been given";
/// Why a [`PendingAnswer`] was refused: it reached the session after its
/// sender stopped waiting for it.
pub const ANSWER_LATE: &str = "The answer reached the session too late";

/// Permission metadata supplied by the provider, without unrelated settings
/// such as environment variables, hooks, or account credentials.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct PermissionSettings {
    pub rules: Vec<PermissionRule>,
    pub environment: Vec<PermissionEnvironment>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PermissionBehavior {
    Allow,
    Ask,
    Deny,
}

impl PermissionBehavior {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Allow => "allow",
            Self::Ask => "ask",
            Self::Deny => "deny",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PermissionRule {
    pub behavior: PermissionBehavior,
    pub rule: String,
    /// Claude source identity. Only `flagSettings` is editable in this view.
    pub source: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PermissionEnvironment {
    pub text: String,
    pub source: String,
}

/// Changes affect this running conversation's flag settings, never files.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum PermissionSettingsUpdate {
    AddRule {
        behavior: PermissionBehavior,
        rule: String,
    },
    RemoveRule {
        behavior: PermissionBehavior,
        rule: String,
    },
    AddEnvironment {
        text: String,
    },
    RemoveEnvironment {
        text: String,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum Role {
    User,
    Assistant,
    System,
}
/// Where a message sits within its turn.
///
/// Providers narrate continuously while they work and only a small fraction of
/// what they emit is the answer to the question. Measured over this
/// workstation's own Codex history, 101 227 assistant messages were commentary
/// against 13 750 final answers. A transcript that renders both identically
/// buries the answer in the narration, so the distinction has to reach the
/// view rather than being flattened away in the adapter.
///
/// A reader's message is `Final` unless it reached a turn already at work,
/// when it is `Steer`.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Deserialize)]
pub enum Phase {
    /// The answer a turn was asked for, or the reader's message that began
    /// an exchange.
    #[default]
    Final,
    /// Progress narration emitted while the turn is still working.
    Commentary,
    /// A reader's message that reached a turn the reader had begun and the
    /// agent was still working on: it steered that work rather than following
    /// it. What the agent said in that turn before it is not its answer, as
    /// nothing had finished.
    ///
    /// Only a reader's message is marked so, and only where the daemon saw
    /// the turn at work when the message arrived or the provider's history
    /// records the turn it joined.
    Steer,
}

/// Encoded as the derived implementation would, except that a client from
/// before [`Phase::Steer`] existed is sent it as `Final`, as every reader
/// message was before.
impl Serialize for Phase {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let phase = match self {
            Self::Steer
                if crate::terminal_ipc::encoding_before(crate::terminal_ipc::READER_STEERS) =>
            {
                Self::Final
            }
            phase => *phase,
        };
        let name = match phase {
            Self::Final => "Final",
            Self::Commentary => "Commentary",
            Self::Steer => "Steer",
        };
        serializer.serialize_unit_variant("Phase", phase as u32, name)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Deserialize)]
pub enum ToolStatus {
    Running,
    Succeeded,
    Failed,
    Denied,
    /// Ended before it finished: cancelled by the user, interrupted with the
    /// work that started it, or cut short because its provider stopped.
    Stopped,
    /// A delegated agent that stopped with background work of its own still
    /// running. It's alive and what it has reported may be interim: it
    /// reports again when that work ends, which, for a server it started,
    /// may be never. Its conversation reads as working, not finished, though
    /// nothing is asked of the person. A later notice settles it, any sign
    /// of life returns it to `Running`, and a Stop or the provider exiting
    /// ends it as `Stopped`. Its parent's turn ending doesn't change it.
    Waiting,
    /// An earlier or superseded run that has no current work to wait for.
    /// Its transcript retains the outcome, when one was recorded. Unlike
    /// `Stopped`, this does not claim someone cancelled the run.
    Ended,
}

/// As derived, except that a client from before `Waiting` was added is sent
/// `Running`: the agent hasn't finished.
impl Serialize for ToolStatus {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let status = match self {
            Self::Waiting
                if crate::terminal_ipc::encoding_before(
                    crate::terminal_ipc::WAITING_TOOL_STATUS,
                ) =>
            {
                Self::Running
            }
            Self::Ended
                if crate::terminal_ipc::encoding_before(crate::terminal_ipc::ENDED_TOOL_STATUS) =>
            {
                Self::Stopped
            }
            status => *status,
        };
        let name = match status {
            Self::Running => "Running",
            Self::Succeeded => "Succeeded",
            Self::Failed => "Failed",
            Self::Denied => "Denied",
            Self::Stopped => "Stopped",
            Self::Waiting => "Waiting",
            Self::Ended => "Ended",
        };
        serializer.serialize_unit_variant("ToolStatus", status as u32, name)
    }
}

/// Characters of a task kept in its short name.
const SHORT_NAME_CHARS: usize = 60;

/// The first non-empty line of the first text that has one, cut to the
/// length a list of names can show.
pub fn short_name<'a>(texts: impl IntoIterator<Item = &'a str>) -> Option<String> {
    let line = texts
        .into_iter()
        .find_map(|text| text.lines().map(str::trim).find(|line| !line.is_empty()))?;
    let mut chars = line.chars();
    let mut name: String = chars.by_ref().take(SHORT_NAME_CHARS).collect();
    if chars.next().is_some() {
        name.push('…');
    }
    Some(name)
}

impl Subagent {
    /// Whether it holds its conversation apart from the turn: it runs in the
    /// background, or waits on background work of its own.
    pub fn outlives_turn(&self) -> bool {
        self.status == ToolStatus::Waiting || self.background && self.is_live()
    }
}

impl ToolStatus {
    /// Whether the agent or tool has yet to end.
    pub fn is_live(self) -> bool {
        matches!(self, Self::Running | Self::Waiting)
    }
}

/// Reads whether an image steered, which a source from before
/// [`IMAGE_STEERS`](crate::terminal_ipc::IMAGE_STEERS) never encodes.
fn image_steered<'de, D: serde::Deserializer<'de>>(deserializer: D) -> Result<bool, D::Error> {
    if crate::terminal_ipc::decoding_before(crate::terminal_ipc::IMAGE_STEERS) {
        return Ok(false);
    }
    bool::deserialize(deserializer)
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum ItemContent {
    Text {
        text: String,
        thinking: bool,
        /// Defaulted so transcripts stored before phases existed still load.
        #[serde(default)]
        phase: Phase,
    },
    /// A shell command the provider ran on the user's behalf.
    Command {
        /// What the command was applied to, or the provider's own summary of
        /// it: `src/app.rs` for a read, `TODO in src` for a search, `Run the
        /// tests` for a shell command the provider described. The view puts
        /// the verb `action` implies in front, so the label carries none.
        /// Empty when the provider offered nothing, in which case the view
        /// falls back to `command`.
        label: String,
        command: String,
        /// Where it runs, or empty where that is not known, as while the
        /// agent still writes the command; see [`Item::being_written`].
        working_directory: String,
        action: CommandAction,
        status: ToolStatus,
        exit_code: Option<i32>,
        duration_ms: Option<u64>,
        output: String,
    },
    /// A provider edit, one entry per touched path.
    Changes {
        changes: Vec<FileChange>,
        status: ToolStatus,
    },
    WebSearch {
        query: String,
        results: Vec<SearchResult>,
    },
    /// Every other tool call, including MCP. The fallback that keeps an
    /// unrecognized provider item renderable instead of dropped.
    Tool {
        name: String,
        input: String,
        output: String,
        status: ToolStatus,
    },
    Image {
        path: String,
        description: String,
        #[serde(default)]
        reference: Option<ImageReference>,
        /// Whether the reader sent it into work they had already begun:
        /// [`Phase::Steer`], for a picture rather than words.
        #[serde(
            default,
            skip_serializing_if = "crate::terminal_ipc::before_image_steers",
            deserialize_with = "image_steered"
        )]
        steered: bool,
    },
    /// Something another agent or the provider harness delivered to this
    /// conversation: a report, a message, a background-work notice, or where
    /// the provider compacted its context, with the summary that replaced it.
    ///
    /// It can arrive in the user's slot and the agent acts on it as on a
    /// prompt; a compaction uses the System role. The user did not write
    /// either. Typesetting it as their own
    /// message, wrapped in the framing the harness adds for the model,
    /// made the transcript read as though they had.
    Delivery {
        kind: DeliveryKind,
        /// The name the sender goes by: a subagent's type, a teammate's or a
        /// session's name. Empty when it has none.
        from: String,
        /// An opaque identifier telling this sender apart from others of the
        /// same name, such as a subagent's task ID. Empty when there is none.
        sender: String,
        /// A one-line account of the delivery: the harness's own, such as
        /// `Agent "Review" finished`, or the one a teammate wrote for its
        /// message. Empty when there is none.
        summary: String,
        /// A report/message with harness framing removed, a notice's quoted
        /// output, or a compaction's summary retained verbatim.
        body: String,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum DeliveryKind {
    /// A delegated agent's final report to the conversation that started it.
    Report,
    /// A message from a teammate or another session.
    Message,
    /// A provider/harness notice, including background-work events and
    /// compaction. An empty sender makes no agent-origin claim.
    Notice,
}

impl DeliveryKind {
    /// The words a delivery's heading opens with; a notice's own summary
    /// stands in their place.
    pub fn verb(self) -> &'static str {
        match self {
            Self::Report => "Report from",
            Self::Message => "Message from",
            Self::Notice => "",
        }
    }
}

/// The summary of the notice that marks where a provider put a summary in the
/// place of all that the conversation held before.
pub const COMPACTED_NOTICE: &str = "Context compacted";

/// Whether `content` is the marker of [`COMPACTED_NOTICE`].
pub fn is_compacted_notice(content: &ItemContent) -> bool {
    matches!(
        content,
        ItemContent::Delivery {
            kind: DeliveryKind::Notice,
            summary,
            ..
        } if summary.trim() == COMPACTED_NOTICE
    )
}

/// The summary of the notice that marks where the person stopped a turn.
/// It says who stopped it, so it neither repeats the stopped step's own
/// "Stopped" just above it nor reads as the agent giving up.
pub const STOPPED_NOTICE: &str = "You stopped this turn";

/// The summary of that notice where nothing says who stopped the turn: a
/// provider records any stop as the person's, whoever asked for it, so a stop
/// cagents has no account of is told as no one's.
pub const STOPPED_UNATTRIBUTED_NOTICE: &str = "This turn was stopped";

/// The summary of that notice where cagents stopped the turn for its own
/// ends, such as to close the conversation as it exits.
pub const STOPPED_BY_CAGENTS_NOTICE: &str = "cagents stopped this turn";

/// What an agent's stop of a turn says after the agent's name. The notice
/// carries the name as its sender too, so that it reads whole on a client
/// that doesn't know these words, and is recognized here without parsing it.
const STOPPED_BY_AGENT: &str = "stopped this turn";

/// Who stopped a turn, as cagents knew when it asked the provider to: a
/// provider's record of an interruption says nothing of that.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum StopCause {
    /// The person, in this app or in a shell they opened.
    Person,
    /// An agent session, such as the one that started this conversation,
    /// by the name the person knows it by.
    Agent { name: String },
    /// cagents itself, for its own ends.
    Cagents,
}

impl StopCause {
    /// The cause of a stop that `name`, an agent session, asked for. One
    /// with no name yet is another agent.
    pub fn agent(name: &str) -> Self {
        Self::Agent {
            name: agent_name(name).into(),
        }
    }

    /// The marker [`stopped_notice`] makes as this cause tells it.
    fn notice(&self) -> (String, String) {
        match self {
            Self::Person => (String::new(), STOPPED_NOTICE.into()),
            // One that came without a name, as over the wire, is another
            // agent's still.
            Self::Agent { name } => {
                let name = agent_name(name);
                (name.into(), format!("{name} {STOPPED_BY_AGENT}"))
            }
            Self::Cagents => (String::new(), STOPPED_BY_CAGENTS_NOTICE.into()),
        }
    }
}

/// The name a stop gives the agent `name`.
fn agent_name(name: &str) -> &str {
    match name.trim() {
        "" => "Another agent",
        name => name,
    }
}

/// The summary of that notice where a cagents update stopped the turn.
pub const STOPPED_BY_UPDATE_NOTICE: &str = "cagents stopped this turn to update";

/// The summary of that notice where the turn ended with its process, because
/// cagents or the computer stopped.
pub const CUT_OFF_NOTICE: &str = "This turn was cut off";

/// The summary of that notice where the reply made way for messages the
/// person asked to send now. An older client that doesn't know these words
/// shows them as any other notice.
pub const CUT_SHORT_NOTICE: &str = "This reply was cut short for your next message";

/// The status detail of a conversation whose last turn was stopped before it
/// finished, whichever provider ran it.
pub const TURN_INTERRUPTED: &str = "Turn interrupted";

/// The status detail of a conversation whose last turn ended without its
/// provider saying how: its work may have finished, partly or not at all.
///
/// Clients read it from a snapshot's `detail`, as they read
/// [`TURN_INTERRUPTED`]; an older client takes it for an ordinary finish.
pub const TURN_OUTCOME_UNKNOWN: &str = "Turn outcome unknown";

/// The status detail of a conversation whose last turn the provider ended
/// with a failure, whichever provider ran it. Clients read it from a
/// snapshot's `detail`, as they read [`TURN_INTERRUPTED`].
pub const TURN_FAILED: &str = "Turn failed";

/// The status detail of a Codex conversation that came to rest on an error,
/// in the words the daemon's Codex adapter gives it. Codex says how the turn
/// ended right after, as [`TURN_FAILED`] does.
pub const CODEX_SYSTEM_ERROR: &str = "Codex reported a system error";

/// Evidence kept when a turn settled without a confirmed provider outcome.
#[cfg(feature = "host")]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct UnknownTurnOutcome {
    pub finished_at: u64,
    #[serde(default)]
    pub stopped_by_reader: bool,
}

/// What a person can ask a conversation whose last turn ended with
/// [`TURN_OUTCOME_UNKNOWN`]: to look at what it got done before going on,
/// rather than repeat work that may already have happened.
pub const CHECK_AND_CONTINUE: &str = "Your last turn ended without reporting whether it finished. Check what you had already done, then carry on from where you left off.";

/// The status detail of a turn the provider has been asked to stop and has
/// not yet ended. It takes no message meanwhile: what is queued waits for
/// the turn to stop.
///
/// Clients read it from a snapshot's `detail` to tell a stopping turn from a
/// working one, so it is part of the wire contract: changing it leaves an
/// older client offering Send now to a turn that cannot take it.
pub const TURN_STOPPING: &str = "Stopping";

/// A snapshot's `detail` while the provider makes a request again that failed:
/// `why` it did, and which attempt of `most` comes next. As with
/// [`TURN_STOPPING`], clients know it by its words.
pub fn trying_again(why: &str, attempt: u64, most: u64) -> String {
    format!("{why}{TRYING_AGAIN}{attempt} of {most})")
}

const TRYING_AGAIN: &str = ". Trying again (";

/// Whether `detail` is [`trying_again`]'s.
pub fn is_trying_again(detail: &str) -> bool {
    detail.contains(TRYING_AGAIN)
}

/// How the ID of the row that tells of Codex's attempts to reach the model
/// again starts.
pub const CODEX_RETRY_PREFIX: &str = "codex-retry:";
/// How the ID of the row that tells of Oh My Pi's attempts starts.
pub const OMP_RETRY_PREFIX: &str = "retry:";

/// Whether `item` is a row about reaching the model again, which is nothing
/// the agent did for a message.
pub fn is_retry_notice(item: &Item) -> bool {
    matches!(
        item.content,
        ItemContent::Delivery {
            kind: DeliveryKind::Notice,
            ..
        }
    ) && [CODEX_RETRY_PREFIX, OMP_RETRY_PREFIX]
        .iter()
        .any(|prefix| item.id.starts_with(prefix))
}

/// The name of the step that replaces a conversation's context with a summary.
pub const COMPACT_CONTEXT: &str = "Compact context";
/// The step that shows context a hook added for the model, whichever
/// provider ran the hook.
pub const HOOK_CONTEXT: &str = "Hook context";

/// Whether `item` is such a step that didn't get to its end.
pub fn is_unfinished_compaction(item: &Item) -> bool {
    matches!(
        &item.content,
        ItemContent::Tool { name, status, .. }
            if name == COMPACT_CONTEXT && *status != ToolStatus::Succeeded
    )
}

/// Where a turn was stopped: a quiet marker in the timeline, in place of the
/// provider's own record of the interruption, which reads as a message the
/// person never typed or as a failure when nothing failed. It says no one
/// stopped it until [`attribute_stop`] or [`explain_stop`] says who did.
pub fn stopped_notice(id: String) -> Item {
    Item {
        id,
        role: Role::System,
        content: ItemContent::Delivery {
            kind: DeliveryKind::Notice,
            from: String::new(),
            sender: String::new(),
            summary: STOPPED_UNATTRIBUTED_NOTICE.into(),
            body: String::new(),
        },
        started_at: None,
        at: None,
    }
}

/// Whether `item` is the marker of a stopped turn that doesn't yet say who
/// stopped it, which [`attribute_stop`] can tell.
pub fn is_unattributed_stop(item: &Item) -> bool {
    matches!(
        &item.content,
        ItemContent::Delivery { summary, .. } if summary == STOPPED_UNATTRIBUTED_NOTICE
    ) && is_stopped_notice(&item.content)
}

/// Has the marker of a stopped turn that says no one stopped it say that
/// `cause` did. A marker that already says why the turn stopped, such as
/// for an update, keeps that. Whether that changed it.
pub fn attribute_stop(item: &mut Item, cause: &StopCause) -> bool {
    if !is_unattributed_stop(item) {
        return false;
    }
    let ItemContent::Delivery { from, summary, .. } = &mut item.content else {
        return false;
    };
    (*from, *summary) = cause.notice();
    true
}

/// Who the marker of a stopped turn says stopped it, where it says one did.
pub fn stop_cause(content: &ItemContent) -> Option<StopCause> {
    let ItemContent::Delivery { from, summary, .. } = content else {
        return None;
    };
    if !is_stopped_notice(content) {
        return None;
    }
    // An agent's name first: one may be called anything, "You" too.
    if !from.is_empty() {
        return Some(StopCause::Agent { name: from.clone() });
    }
    match summary.as_str() {
        STOPPED_NOTICE => Some(StopCause::Person),
        STOPPED_BY_CAGENTS_NOTICE => Some(StopCause::Cagents),
        _ => None,
    }
}

/// What the daemon asks a conversation, in place of a run's own prompt, to
/// carry on the turn a cagents update stopped. The provider records it in
/// the user's slot, as it records any prompt.
pub const CONTINUE_AFTER_UPDATE: &str = "cagents was updated while you were working on this, and the update stopped your turn before it finished. Check what you had already done, then carry on with the task from where you left off.";

/// The summary of the notice that stands for [`CONTINUE_AFTER_UPDATE`].
pub const CONTINUED_AFTER_UPDATE_NOTICE: &str = "Carried on after the cagents update";

/// What the daemon asks a conversation it moved to another account, because
/// the one it was on ran out during a turn. [`continue_on_account`] puts the
/// line the reader sees before it.
///
/// A message sent in the moment before the move is in the conversation
/// without an answer, which only the conversation itself can tell.
pub const CONTINUE_ON_ACCOUNT: &str = "cagents moved this conversation to another account because the one it was using ran out of usage, and that stopped your turn before it finished. Check what you had already done, then carry on with the task from where you left off. If a subagent was working for you, it may have stopped at the same limit: have it continue, or start it again. If a message above has no answer yet, answer it.";

/// The same, where the account it was on has to sign in again. The person asked
/// for that move: no conversation leaves such an account by itself.
pub const CONTINUE_SIGNED_OUT: &str = "The user moved this conversation to another account because the one it was using was signed out, and that stopped your turn before it finished. Check what you had already done, then carry on with the task from where you left off. If a subagent was working for you, it stopped for the same reason: have it continue, or start it again. If a message above has no answer yet, answer it.";

/// What the daemon asks an automation's agent it moved to another account
/// because the one it was on was signed out or had no capacity for its model.
pub const CONTINUE_ELSEWHERE: &str = "cagents moved this conversation to another account because the one it was using could take no more work, and that stopped your turn before it finished. Check what you had already done, then carry on with the task from where you left off. If a subagent was working for you, it may have stopped for the same reason: have it continue, or start it again. If a message above has no answer yet, answer it.";

/// What the daemon asks an agent whose turn a usage limit stopped, once that
/// limit has lifted where the agent is.
///
/// A provider that queues messages itself starts each once the turn before it
/// has ended, so those lined up before the stop were refused after it. They are
/// in the conversation without an answer, and sending them again would have
/// them twice.
pub const CONTINUE_PAST_LIMIT: &str = "Your account ran out of usage, and that stopped your turn before it finished. There is usage again. Check what you had already done, then carry on with the task from where you left off. If a subagent was working for you, it may have stopped at the same limit: have it continue, or start it again. If a message above has no answer yet, answer it.";

/// How [`CONTINUE_PAST_LIMIT`] ends, which conversations asked before that
/// was added don't have.
const ANSWER_THOSE_ABOVE: &str = " If a message above has no answer yet, answer it.";

/// The summary of the notice that stands for [`CONTINUE_PAST_LIMIT`].
pub const CONTINUED_PAST_LIMIT_NOTICE: &str = "Carried on now that there is usage again";

/// What the daemon asks an agent whose turn ended with its process, as when
/// the computer lost power, once its conversation is open again. Nothing says
/// how far its last step got, so it looks before it does anything again.
pub const CONTINUE_AFTER_CUT: &str = "You were cut off while working on this, because cagents or this computer stopped. It may have happened in the middle of a step. Check what you had already done, then carry on with the task from where you left off. A command, push, message or comment may have gone through even if its result isn't above, so find out before you do it again. Commands and subagents you had running may have stopped, and agents you started with cagents go on by themselves, so look at which still run before you start any again. If you had asked a question or for permission and it has no answer above, ask again.";

/// How the notice that stands for [`CONTINUE_AFTER_CUT`] begins. One asked
/// before [`continue_after_cut`] said more has only this.
pub const CONTINUED_AFTER_CUT_NOTICE: &str = "Carried on after being cut off";

/// What [`continue_after_cut`] adds where the computer went down under the
/// agent, which its own work can have done.
const COMPUTER_WENT_DOWN: &str = "The computer went down without being shut down. If something you were running may have caused that, for example by using up its memory, don't run it the same way again.";

/// What an agent that was cut off is asked. The reader sees its first line,
/// which says that nobody asked for this but cagents, at what time, as in
/// `15:03 on 24 December`, and which of how many attempts it is.
#[cfg(feature = "host")]
pub fn continue_after_cut(at: &str, cut: &crate::agent_execution::CutOff) -> String {
    let mut text = format!(
        "{CONTINUED_AFTER_CUT_NOTICE}. cagents did this by itself at {at} (attempt {} of {}).\n\n{CONTINUE_AFTER_CUT}",
        cut.times,
        crate::agent_execution::MOST_CUTS,
    );
    if cut.went_down {
        text.push_str("\n\n");
        text.push_str(COMPUTER_WENT_DOWN);
    }
    text
}

/// How [`ask_again`] ends.
const ASKED_AGAIN: &str = "This conversation may have lost its end when the computer went down, so what you were working on stands above once more. Some or all of it may be done even if nothing here says so. Look at the files and everything else it is about to find out.";

/// `prompt` for a conversation that may have lost it with what it did about
/// it, then `notice`, the prompt of cagents' own that has the agent go on. The
/// prompt comes first, as a command is one only where it opens the message.
#[cfg(feature = "host")]
pub fn ask_again(prompt: &str, notice: &str) -> String {
    let gap = if prompt.is_empty() { "" } else { "\n\n" };
    format!("{prompt}{gap}{notice}\n\n{ASKED_AGAIN}")
}

/// What a message that another agent or cagents sent says of itself, before
/// the end of its first line, where [`ask_again`] would say it of a person's.
#[cfg(feature = "host")]
pub const GIVEN_AGAIN: &str = "; given to you again, because you were cut off while working on it when the computer went down, and this conversation may have lost it: some or all of it may be done already, so find out before you do any of it again, and don't run again in the same way what may have brought the computer down";

/// The prompt in what [`ask_again`] made of it, if `text` is that and the
/// prompt has any words.
fn asked_again(text: &str) -> Option<&str> {
    let text = text.trim_end();
    if !text.ends_with(ASKED_AGAIN) || internal_notice(text).is_some() {
        return None;
    }
    // The notice is a few paragraphs, of which a later one can read as a
    // notice by itself.
    text.rmatch_indices("\n\n")
        .take(6)
        .filter(|(gap, _)| internal_notice(&text[gap + 2..]).is_some())
        .last()
        .map(|(gap, _)| &text[..gap])
}

/// What the daemon asks an automation's agent whose turn a sign-in that had
/// ended stopped, once its account is signed in again.
pub const CONTINUE_SIGNED_IN: &str = "Your account was signed out, and that stopped your turn before it finished. It is signed in again. Check what you had already done, then carry on with the task from where you left off.";

/// The summary of the notice that stands for [`CONTINUE_SIGNED_IN`].
pub const CONTINUED_SIGNED_IN_NOTICE: &str = "Carried on now that the account is signed in";

/// What the daemon asks an automation's agent whose turn ended because its
/// provider had no capacity for its model.
pub const CONTINUE_WITH_CAPACITY: &str = "Your model had no capacity, and that stopped your turn before it finished. Check what you had already done, then carry on with the task from where you left off.";

/// The summary of the notice that stands for [`CONTINUE_WITH_CAPACITY`].
pub const CONTINUED_WITH_CAPACITY_NOTICE: &str = "Carried on after the model had no capacity";

/// What the daemon asks an automation's agent whose turn ended because its
/// provider's service could not be reached, as on a computer without a
/// network.
pub const CONTINUE_CONNECTED: &str = "The connection to your model was lost, and that stopped your turn before it finished. Check what you had already done, then carry on with the task from where you left off.";

/// The summary of the notice that stands for [`CONTINUE_CONNECTED`].
pub const CONTINUED_CONNECTED_NOTICE: &str = "Carried on after the connection was lost";

/// The sentence every prompt [`internal_prompt`] recognizes contains, for a
/// search of encoded items that opens only those that may hold one.
pub const CARRY_ON: &str =
    "Check what you had already done, then carry on with the task from where you left off.";

/// What a prompt after a move says of the commands that ended with it, and
/// before and after how many there were.
const MOVE_ENDED_ONE: &str = "\n\nThe move ended a command you had running in the background. Start it again if you still need it.";
const MOVE_ENDED: [&str; 2] = [
    "\n\nThe move ended ",
    " commands you had running in the background. Start again what you still need.",
];

/// How the first line of a prompt after a move opens. A line that opens
/// otherwise isn't cagents', even right before those words.
pub const CONTINUED_ON: &str = "Continued on ";

/// The prompt that carries a conversation on after a move to another
/// account. `notice` is one line that opens with [`CONTINUED_ON`] and says what
/// happened to a reader, `why` is [`CONTINUE_ON_ACCOUNT`],
/// [`CONTINUE_SIGNED_OUT`] or [`CONTINUE_ELSEWHERE`], and `ended` is how many
/// background commands ended with the account's process.
#[cfg(feature = "host")]
pub fn continue_on_account(notice: &str, why: &str, ended: usize) -> String {
    let ended = match ended {
        0 => String::new(),
        1 => MOVE_ENDED_ONE.into(),
        ended => format!("{}{ended}{}", MOVE_ENDED[0], MOVE_ENDED[1]),
    };
    format!("{notice}\n\n{why}{ended}")
}

/// How the message opens that a window sends a conversation, once its reader
/// asks for it, to pick up the work an update stopped.
pub const RESUME_STOPPED_WORK: &str = "cagents was updated while you were working, and the update stopped work that was still under way here:";

/// The last line of that message.
pub const RESUME_STOPPED_WORK_ENDS: &str =
    "Check what finished and what didn't, then carry on from where you left off.";

/// Whether cagents worded the prompt that opens with `text`, whoever had it
/// sent.
pub fn worded_by_cagents(text: &str) -> bool {
    internal_notice(text).is_some() || text.trim_start().starts_with(RESUME_STOPPED_WORK)
}

/// The line a reader sees for a prompt of cagents' own, and the words it
/// stands for.
fn internal_notice(text: &str) -> Option<(&str, &str)> {
    let text = text.trim();
    let line = text.find('\n').unwrap_or(text.len());
    let (length, notice) = leading_prompt(text, line)?;
    if length != text.len() {
        return None;
    }
    // Of a move, the reader's line is the prompt's first.
    Some(notice.map_or_else(
        || (&text[..line], &text[line + 2..]),
        |notice| (notice, text),
    ))
}

/// Where the prompt of cagents' own ends that `text` opens with.
fn prompt_end(text: &str) -> Option<usize> {
    let opening = text.trim_start();
    let line = opening.find('\n').unwrap_or(opening.len());
    let length = leading_prompt(opening, line)
        .map(|(length, _)| length)
        .or_else(|| run_again::opening(opening))?;
    Some(text.len() - opening.len() + length)
}

/// How long the prompt of cagents' own is that `text` opens with, and the
/// notice that stands for it where it doesn't say that itself. `line` is where
/// the first line of `text` ends. Every one of these is fixed text or ends in
/// it, so where it ends is certain.
fn leading_prompt(text: &str, line: usize) -> Option<(usize, Option<&'static str>)> {
    let (length, notice) = leading_notice(text, line)?;
    let again = text[length..]
        .strip_prefix("\n\n")
        .and_then(|added| added.strip_prefix(ASKED_AGAIN));
    Some((again.map_or(length, |rest| text.len() - rest.len()), notice))
}

/// As [`leading_prompt`], without what [`ask_again`] adds.
fn leading_notice(text: &str, line: usize) -> Option<(usize, Option<&'static str>)> {
    for (prompt, notice) in [
        (CONTINUE_AFTER_UPDATE, CONTINUED_AFTER_UPDATE_NOTICE),
        (CONTINUE_PAST_LIMIT, CONTINUED_PAST_LIMIT_NOTICE),
        (CONTINUE_AFTER_CUT, CONTINUED_AFTER_CUT_NOTICE),
        (CONTINUE_SIGNED_IN, CONTINUED_SIGNED_IN_NOTICE),
        (CONTINUE_WITH_CAPACITY, CONTINUED_WITH_CAPACITY_NOTICE),
        (CONTINUE_CONNECTED, CONTINUED_CONNECTED_NOTICE),
    ] {
        if text.starts_with(prompt) {
            return Some((prompt.len(), Some(notice)));
        }
    }
    if let Some(asked_before) = CONTINUE_PAST_LIMIT.strip_suffix(ANSWER_THOSE_ABOVE)
        && text.starts_with(asked_before)
    {
        return Some((asked_before.len(), Some(CONTINUED_PAST_LIMIT_NOTICE)));
    }
    let words = text[line..].strip_prefix("\n\n")?;
    if text.starts_with(CONTINUED_AFTER_CUT_NOTICE)
        && let Some(rest) = words.strip_prefix(CONTINUE_AFTER_CUT)
    {
        let rest = rest
            .strip_prefix("\n\n")
            .and_then(|added| added.strip_prefix(COMPUTER_WENT_DOWN))
            .unwrap_or(rest);
        return Some((text.len() - rest.len(), None));
    }
    if !text.starts_with(CONTINUED_ON) {
        return None;
    }
    let rest = [CONTINUE_ON_ACCOUNT, CONTINUE_SIGNED_OUT, CONTINUE_ELSEWHERE]
        .iter()
        .find_map(|why| words.strip_prefix(why))?;
    Some((
        text.len() - after_ended_commands(rest).unwrap_or(rest).len(),
        None,
    ))
}

/// What follows the sentence about ended commands that `text` opens with, as
/// [`continue_on_account`] words it.
fn after_ended_commands(text: &str) -> Option<&str> {
    if let Some(rest) = text.strip_prefix(MOVE_ENDED_ONE) {
        return Some(rest);
    }
    let counted = text.strip_prefix(MOVE_ENDED[0])?;
    let rest = counted.trim_start_matches(|digit: char| digit.is_ascii_digit());
    (rest.len() < counted.len())
        .then(|| rest.strip_prefix(MOVE_ENDED[1]))
        .flatten()
}

/// A prompt cagents itself sent a conversation, as the notice a reader sees
/// in its place: the person did not write it, so it must not read as their
/// message. Its words stay in the notice's body for whoever opens it.
///
/// A person's prompt that cagents gave the conversation again is their message
/// as it was, without the words that are not theirs.
///
/// Messages between agents are the courier's, which seals them, so this
/// recognizes only prompts that name no sender. A person who types one of
/// these prompts word for word sees it as cagents' own, which claims
/// nothing about anyone else.
pub fn internal_prompt(item: &Item) -> Option<ItemContent> {
    let ItemContent::Text {
        text,
        thinking: false,
        phase,
    } = &item.content
    else {
        return None;
    };
    if item.role != Role::User {
        return None;
    }
    if let Some(prompt) = asked_again(text) {
        return Some(ItemContent::Text {
            text: prompt.into(),
            thinking: false,
            phase: *phase,
        });
    }
    let (summary, body) = internal_notice(text)?;
    Some(ItemContent::Delivery {
        kind: DeliveryKind::Notice,
        from: String::new(),
        sender: String::new(),
        summary: summary.into(),
        body: body.into(),
    })
}

/// As [`internal_prompt`], in place. Whether cagents worded any of `item`.
pub fn recognize_internal_prompt(item: &mut Item) -> bool {
    match internal_prompt(item) {
        Some(content) => {
            item.content = content;
            true
        }
        None => false,
    }
}

/// The ID of the notice that the message `id`, shown in the conversation, may
/// not have gone. An ended chat still gives that message back.
pub fn may_not_have_gone_id(id: &str) -> String {
    format!("{id}:may-not-have-gone")
}

/// Whether `content` is the marker [`stopped_notice`] makes, whoever it says
/// stopped the turn.
pub fn is_stopped_notice(content: &ItemContent) -> bool {
    let ItemContent::Delivery {
        kind: DeliveryKind::Notice,
        from,
        sender,
        summary,
        body,
    } = content
    else {
        return false;
    };
    if !body.is_empty() || !sender.is_empty() {
        return false;
    }
    if from.is_empty() {
        return matches!(
            summary.as_str(),
            STOPPED_NOTICE
                | STOPPED_UNATTRIBUTED_NOTICE
                | STOPPED_BY_CAGENTS_NOTICE
                | STOPPED_BY_UPDATE_NOTICE
                | CUT_OFF_NOTICE
                | CUT_SHORT_NOTICE
        );
    }
    // An agent's stop: its name, then what it did.
    summary
        .strip_prefix(from.as_str())
        .and_then(|rest| rest.strip_prefix(' '))
        == Some(STOPPED_BY_AGENT)
}

/// Whether `content` marks where a turn was stopped for good, rather than cut
/// short for the message that carries it on.
pub fn ends_turn(content: &ItemContent) -> bool {
    is_stopped_notice(content)
        && !matches!(content, ItemContent::Delivery { summary, .. } if summary == CUT_SHORT_NOTICE)
}

/// What the marker of a stopped turn says when `next` is what the
/// conversation was asked after it.
///
/// A provider records only that a turn was interrupted, so its marker says
/// no one stopped it. The prompt with which cagents carries on a turn
/// that an update stopped, or that was cut off, stays in the conversation
/// right after the marker and tells those stops from theirs.
pub fn stop_explained_by(next: &Item) -> Option<&'static str> {
    if next.role != Role::User {
        return None;
    }
    let recognized = internal_prompt(next);
    match recognized.as_ref().unwrap_or(&next.content) {
        ItemContent::Delivery {
            kind: DeliveryKind::Notice,
            from,
            sender,
            summary,
            ..
        } if from.is_empty() && sender.is_empty() => match summary.as_str() {
            CONTINUED_AFTER_UPDATE_NOTICE => Some(STOPPED_BY_UPDATE_NOTICE),
            summary if summary.starts_with(CONTINUED_AFTER_CUT_NOTICE) => Some(CUT_OFF_NOTICE),
            _ => None,
        },
        _ => None,
    }
}

/// Has `item` say `notice` if it is the marker of a stopped turn. Whether
/// that changed it.
pub fn explain_stop(item: &mut Item, notice: &str) -> bool {
    if !is_stopped_notice(&item.content) {
        return false;
    }
    match &mut item.content {
        ItemContent::Delivery { from, summary, .. } if summary != notice => {
            from.clear();
            *summary = notice.into();
            true
        }
        _ => false,
    }
}

/// Who sent a delivery, as one phrase: its name, or failing that its
/// identifier, which is shortened because a task ID is only ever needed to
/// tell two senders apart at a glance.
pub fn delivery_sender(from: &str, sender: &str) -> String {
    let short: String = sender.chars().take(8).collect();
    match (from.is_empty(), short.is_empty()) {
        (false, _) => from.into(),
        (true, false) => format!("agent {short}"),
        (true, true) => "another agent".into(),
    }
}

/// A delivery's heading as plain text. A named sender leads, followed by
/// the summary it wrote, as in `Message from tester: Suite passes`; an
/// unnamed one is described by the harness's own summary where it wrote one,
/// such as `Agent "Review" finished`, and otherwise by its identifier. A
/// permission request is the chat that asks, then what it asks for.
pub fn delivery_heading(kind: DeliveryKind, from: &str, sender: &str, summary: &str) -> String {
    if let Some(asked) = crate::agent_execution::mailbox::asks_permission(kind, sender, summary) {
        return format!("{}: {asked}", delivery_sender(from, sender));
    }
    match (kind, from.is_empty(), summary.is_empty()) {
        (DeliveryKind::Notice, _, false) | (_, true, false) => summary.into(),
        (DeliveryKind::Notice, _, true) => "Background work changed state".into(),
        (_, false, false) => format!("{} {from}: {summary}", kind.verb()),
        (_, _, true) => format!("{} {}", kind.verb(), delivery_sender(from, sender)),
    }
}

impl ItemContent {
    /// A file the reader attached by its path that is no picture, such as a
    /// spreadsheet or an archive: the provider was given its absolute path
    /// rather than its contents, so the transcript names it, with nothing to
    /// preview. An attached picture, sent inline or by its path, is `None`.
    pub fn attached_file(&self) -> Option<&str> {
        match self {
            Self::Image {
                path,
                reference: None,
                ..
            } if path.starts_with('/') && !is_image_path(std::path::Path::new(path)) => Some(path),
            _ => None,
        }
    }

    /// Byte cost of the payload, which is what an adapter charges an item
    /// against its per-item ceiling before the item reaches the store.
    pub fn byte_len(&self) -> usize {
        fn diff_bytes(changes: &[FileChange]) -> usize {
            changes.iter().fold(0, |total, change| {
                total
                    .saturating_add(change.path.len())
                    .saturating_add(change.diff.len())
            })
        }
        match self {
            Self::Text { text, .. } => text.len(),
            Self::Command {
                label,
                command,
                working_directory,
                output,
                ..
            } => label
                .len()
                .saturating_add(command.len())
                .saturating_add(working_directory.len())
                .saturating_add(output.len()),
            Self::Changes { changes, .. } => diff_bytes(changes),
            Self::WebSearch { query, results } => {
                results.iter().fold(query.len(), |total, result| {
                    total
                        .saturating_add(result.title.len())
                        .saturating_add(result.url.len())
                        .saturating_add(result.snippet.len())
                })
            }
            Self::Tool {
                name,
                input,
                output,
                ..
            } => name
                .len()
                .saturating_add(input.len())
                .saturating_add(output.len()),
            Self::Image {
                path,
                description,
                reference,
                ..
            } => path.len().saturating_add(description.len()).saturating_add(
                reference.as_ref().map_or(0, |r| {
                    r.name
                        .len()
                        .saturating_add(r.sha256.len())
                        .saturating_add(96)
                }),
            ),
            Self::Delivery {
                from,
                sender,
                summary,
                body,
                ..
            } => from
                .len()
                .saturating_add(sender.len())
                .saturating_add(summary.len())
                .saturating_add(body.len()),
        }
    }

    /// Whether the item is something the agent did rather than something it
    /// wrote.
    ///
    /// Steps collapse into a group's activity strip, one click-to-open row
    /// each. Text never does, reasoning included: filing a paragraph of
    /// reasoning behind a row captioned "Thinking" hid the one part of a
    /// turn that explains why the agent did what it did, and made the
    /// transcript an accordion the reader had to operate to read prose.
    pub fn is_step(&self) -> bool {
        match self {
            Self::Command { .. }
            | Self::Changes { .. }
            | Self::WebSearch { .. }
            | Self::Tool { .. } => true,
            Self::Text { .. } | Self::Image { .. } | Self::Delivery { .. } => false,
        }
    }

    pub fn status(&self) -> Option<ToolStatus> {
        match self {
            Self::Command { status, .. }
            | Self::Changes { status, .. }
            | Self::Tool { status, .. } => Some(*status),
            Self::Text { .. }
            | Self::WebSearch { .. }
            | Self::Image { .. }
            | Self::Delivery { .. } => None,
        }
    }

    pub fn status_mut(&mut self) -> Option<&mut ToolStatus> {
        match self {
            Self::Command { status, .. }
            | Self::Changes { status, .. }
            | Self::Tool { status, .. } => Some(status),
            Self::Text { .. }
            | Self::WebSearch { .. }
            | Self::Image { .. }
            | Self::Delivery { .. } => None,
        }
    }
}
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(remote = "Self")]
pub struct Item {
    /// Unix milliseconds when this item was first observed. Unlike `at`,
    /// this remains stable while text and tool output stream. Replayed items
    /// without a known start retain `None`.
    #[serde(default)]
    pub started_at: Option<u64>,
    pub id: String,
    pub role: Role,
    pub content: ItemContent,
    /// Unix milliseconds when the daemon last saw this item change, which is
    /// when it finished for an item that is no longer being written to.
    #[serde(default)]
    pub at: Option<u64>,
}

impl Serialize for Item {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        Self::serialize(self, serializer)
    }
}

/// Every record and message that holds an item is read through here, so a
/// chat whose helper or daemon is still v0.2.28 or older reads as one of now.
impl<'de> Deserialize<'de> for Item {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let mut item = Self::deserialize(deserializer)?;
        item.fold_narrated_thought();
        Ok(item)
    }
}

impl Item {
    /// Up to v0.2.28, an Antigravity thought was given as what the agent said
    /// between its steps. Its ID still tells: `acp-thought:…`, or only a number,
    /// `acp:N`, which nothing else that an agent said on the way had.
    fn fold_narrated_thought(&mut self) {
        if let ItemContent::Text {
            thinking: thinking @ false,
            phase: phase @ Phase::Commentary,
            ..
        } = &mut self.content
            && self.role == Role::Assistant
            && ["acp-thought:", "acp:"]
                .iter()
                .any(|thought| self.id.starts_with(thought))
        {
            *thinking = true;
            *phase = Phase::Final;
        }
    }

    /// Whether this stands for a message that this version can't read, which
    /// may be anyone's; see [`subject::UNREAD_ITEM`].
    pub fn is_unread(&self) -> bool {
        self.role == Role::System
            && matches!(&self.content, ItemContent::Text { text, .. } if text == subject::UNREAD_ITEM)
    }

    /// Whether this is a reader's message that reached work the reader had
    /// begun ([`Phase::Steer`]), rather than one that began an exchange.
    /// Unknown for a message from a daemon before protocol
    /// [`READER_STEERS`](crate::terminal_ipc::READER_STEERS), an image from
    /// one before [`IMAGE_STEERS`](crate::terminal_ipc::IMAGE_STEERS), or a
    /// message whose provider history does not record the turn it joined:
    /// such a message reads as having begun an exchange.
    pub fn steered(&self) -> bool {
        self.role == Role::User
            && matches!(
                self.content,
                ItemContent::Text {
                    thinking: false,
                    phase: Phase::Steer,
                    ..
                } | ItemContent::Image { steered: true, .. }
            )
    }

    /// Whether this is a shell command Claude is still writing, so that what
    /// it does may yet change. Claude's adapter says where a command runs
    /// only once it is whole. Other providers send commands whole, some
    /// without saying where they run, so this is only to be asked of
    /// Claude's. A daemon from before this never says a command is being
    /// written.
    pub fn being_written(&self) -> bool {
        matches!(
            &self.content,
            ItemContent::Command {
                action: CommandAction::Run,
                status: ToolStatus::Running,
                working_directory,
                output,
                ..
            } if working_directory.is_empty() && output.is_empty()
        )
    }

    /// Whether this is a message the reader wrote, or an image they sent
    /// with one, as against a delivery, a notice, or what the agent said or
    /// did.
    pub fn reader_message(&self) -> bool {
        self.role == Role::User
            && matches!(
                self.content,
                ItemContent::Text {
                    thinking: false,
                    ..
                } | ItemContent::Image { .. }
            )
    }

    /// Whether this is a step the harness takes for itself, and not the agent:
    /// adding a hook's context, or making room by compacting. Codex can put
    /// one ahead of the message that began its turn.
    pub fn prepares_context(&self) -> bool {
        matches!(&self.content, ItemContent::Tool { name, .. }
            if name == HOOK_CONTEXT || name == COMPACT_CONTEXT)
    }

    /// Places a reader's message as a steer ([`Phase::Steer`]) or as one that
    /// began an exchange. Anything else is left as it is.
    #[cfg(feature = "host")]
    pub fn set_steered(&mut self, steers: bool) {
        if self.role != Role::User {
            return;
        }
        match &mut self.content {
            ItemContent::Text {
                thinking: false,
                phase,
                ..
            } => *phase = if steers { Phase::Steer } else { Phase::Final },
            ItemContent::Image { steered, .. } => *steered = steers,
            _ => {}
        }
    }

    /// Whether this is a later part of an item too long for one, which is still
    /// a single thing the provider did or said.
    #[cfg(feature = "host")]
    pub fn continues_paged_item(&self) -> bool {
        TranscriptPart::parse(&self.id).is_some()
    }

    /// Settle an existing tool row using the authoritative parts of its result.
    #[cfg(feature = "host")]
    pub fn settle_tool(
        &mut self,
        status: ToolStatus,
        exit_code: Option<i32>,
        detail: Option<ToolSettlementDetail>,
        at: Option<u64>,
    ) -> bool {
        let Some(current) = self.content.status_mut() else {
            return false;
        };
        let mut changed = *current != status;
        *current = status;
        if let ItemContent::Command {
            exit_code: current, ..
        } = &mut self.content
            && exit_code.is_some()
            && *current != exit_code
        {
            *current = exit_code;
            changed = true;
        }
        changed |= match (detail, &mut self.content) {
            (
                Some(ToolSettlementDetail::Output(output)),
                ItemContent::Command {
                    output: current, ..
                }
                | ItemContent::Tool {
                    output: current, ..
                },
            ) if *current != output => {
                *current = output;
                true
            }
            (
                Some(ToolSettlementDetail::CommandSummary(summary)),
                ItemContent::Command {
                    action: CommandAction::Run,
                    output,
                    ..
                },
            ) if output.is_empty() && !summary.is_empty() => {
                *output = summary;
                true
            }
            (
                Some(ToolSettlementDetail::EditApplied { updated, diff }),
                ItemContent::Changes { changes, .. },
            ) => {
                if let [change] = changes.as_mut_slice() {
                    change.confirm(updated, diff)
                } else {
                    false
                }
            }
            (
                Some(ToolSettlementDetail::EditFailed {
                    name,
                    input,
                    output,
                }),
                content @ ItemContent::Changes { .. },
            ) => {
                let input = input.unwrap_or_else(|| {
                    let ItemContent::Changes { changes, .. } = content else {
                        unreachable!();
                    };
                    serde_json::json!({
                        "file_path": changes.first().map(|change| change.path.as_str())
                    })
                    .to_string()
                });
                *content = ItemContent::Tool {
                    name,
                    input,
                    output,
                    status,
                };
                true
            }
            _ => false,
        };
        if changed {
            self.ended(at);
        }
        changed
    }

    /// Times this whole item as it takes the place of `old`, or of nothing.
    /// One that says when it came was read from history, and keeps that;
    /// any other changed `now`.
    #[cfg(feature = "host")]
    pub fn observed(&mut self, old: Option<&Self>, now: Option<u64>) {
        if self.at.is_some() {
            return self.read_back(old);
        }
        let Some(old) = old else {
            self.started_at = now;
            self.at = now;
            return;
        };
        self.started_at = old.started_at;
        self.at = old.at;
        if matches!(self.content, ItemContent::Delivery { .. })
            && matches!(old.content, ItemContent::Delivery { .. })
        {
            // A delivery arrives once. Its row rewritten later, as a report
            // whose text the provider gives after its heading, still arrived
            // when it first did.
            return;
        }
        self.ended(now);
    }

    /// Times this item, read from history, as it takes the place of `old`:
    /// as what was seen here says, or else as its record does. The moment of
    /// reading it is neither.
    #[cfg(feature = "host")]
    pub fn read_back(&mut self, old: Option<&Self>) {
        self.started_at = old.and_then(|old| old.started_at).or(self.started_at);
        let seen = old.and_then(|old| old.at);
        self.at = if self.started_at.is_some() {
            self.at.max(seen)
        } else {
            self.at.or(seen)
        };
    }

    /// Times this item as more of it arrives `now`. One whose record says
    /// when it came began before anybody here saw it.
    #[cfg(feature = "host")]
    pub fn grew(&mut self, began: Option<u64>, now: Option<u64>) {
        if self.at.is_none() {
            self.started_at = self.started_at.or(began);
        }
        self.at = now;
    }

    /// Times this item as it takes the status it now has. A step nobody here
    /// saw begin was cut off before it was read from history, not `now`.
    #[cfg(feature = "host")]
    pub fn ended(&mut self, now: Option<u64>) {
        if self.started_at.is_some() || self.content.status() != Some(ToolStatus::Stopped) {
            self.at = now;
        }
    }

    /// Bodies whose complete canonical bytes can be copied through the owned
    /// transcript source. Provider context uses the same field as ordinary
    /// prose; other deliveries retain their existing presentation copy rules.
    pub fn logical_copy_body(&self) -> Option<&str> {
        match &self.content {
            ItemContent::Text { text, .. } => Some(text),
            ItemContent::Delivery {
                kind: DeliveryKind::Notice,
                body,
                ..
            } if self.role == Role::System => Some(body),
            _ => None,
        }
    }
}
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Choice {
    pub id: String,
    pub label: String,
    pub description: String,
}
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(remote = "Self")]
pub struct Field {
    pub id: String,
    /// A short header naming the field, such as "Report"; empty when the
    /// provider gives none. Readers show it small, above the description.
    pub label: String,
    /// What the field asks, such as "Which crash report should I start
    /// with?", or more words about what the label names.
    pub description: String,
    pub choices: Vec<Choice>,
    pub multiple: bool,
    pub secret: bool,
    pub initial: String,
    /// The answer is one of `choices` (or, when `multiple`, some of them)
    /// and nothing else, so the reader is offered no box to type one in.
    /// A field without choices takes typed text whatever this says.
    #[serde(
        default,
        skip_serializing_if = "crate::terminal_ipc::before_choices_only"
    )]
    pub choices_only: bool,
}

/// Omit the choices-only flag from a client before the protocol that added it.
impl Serialize for Field {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        Self::serialize(self, serializer)
    }
}

/// A field from a source before the choices-only flag takes typed text.
impl<'de> Deserialize<'de> for Field {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        if crate::terminal_ipc::decoding_before(crate::terminal_ipc::CHOICES_ONLY) {
            return Self::deserialize(crate::terminal_ipc::WithoutTrailing::new(deserializer, 1));
        }
        Self::deserialize(deserializer)
    }
}
/// What the provider is asking the reader to do, independent of its RPC envelope.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Deserialize)]
pub enum RequestKind {
    /// Authorize a tool action or additional permissions. Never submit on Enter.
    #[default]
    Approval,
    /// Answer an ordinary question, including a yes/no confirmation.
    Question,
    /// Provider-managed elicitation or consent. Explicit decisions remain required.
    Consent,
    /// Review the plan the agent made in plan mode before it carries it out.
    /// The description is the plan, in Markdown. Approving it lets the agent
    /// act, in the permission mode its action names (see
    /// [`plan_approval_mode`]), so it grants as an approval does; the one
    /// declining action keeps the agent planning.
    Plan,
}

/// As derived, except that a client from before plan requests is sent a plan
/// as the approval it is, which that client answers the same way.
impl Serialize for RequestKind {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let kind = match self {
            Self::Plan
                if crate::terminal_ipc::encoding_before(crate::terminal_ipc::PLAN_REQUESTS) =>
            {
                Self::Approval
            }
            kind => *kind,
        };
        let name = match kind {
            Self::Approval => "Approval",
            Self::Question => "Question",
            Self::Consent => "Consent",
            Self::Plan => "Plan",
        };
        serializer.serialize_unit_variant("RequestKind", kind as u32, name)
    }
}

/// The [`Field`] of an approval in which the person tells the agent why
/// they refuse, or what to do instead. Optional, and sent to the agent only
/// with the request's [`DENY`] action; any other action takes it empty. A
/// provider offers it where its refusal carries a message.
pub const DENIAL_NOTE: &str = "denial_note";

/// The action that refuses an approval, and sends its [`DENIAL_NOTE`].
pub const DENY: &str = "deny";

/// The prefix of a [plan request](RequestKind::Plan)'s approving actions,
/// which name the permission mode the agent carries the plan out in, as
/// `approve:acceptEdits`.
pub const PLAN_APPROVAL: &str = "approve:";

/// The permission mode a plan request's `action` approves the plan in, as
/// the provider's mode picker names it, or `None` for an action that does
/// not approve it.
pub fn plan_approval_mode(action: &str) -> Option<&str> {
    action
        .strip_prefix(PLAN_APPROVAL)
        .filter(|mode| !mode.is_empty())
}

/// The pending request that says what the agent waits on: the first of
/// those that hold it up most. A permission holds the agent up mid-action,
/// so it outranks a plan, which holds it up before it acts; either outranks
/// a question asked between actions, which says more than a wait that is
/// neither. The session's activity is this request's [`Request::wait`], and
/// its one-line summary and notification describe this request too, so a
/// list never says "needs your approval" over a question.
pub fn leading_request(requests: &[Request]) -> Option<&Request> {
    let rank = |request: &Request| match request.wait() {
        ActivityState::Approval => 3,
        ActivityState::Plan => 2,
        ActivityState::Question => 1,
        _ => 0,
    };
    requests
        .iter()
        .fold(None, |best: Option<&Request>, request| match best {
            Some(best) if rank(best) >= rank(request) => Some(best),
            _ => Some(request),
        })
}

impl Request {
    /// What the agent waits on the user for while this request is open.
    pub fn wait(&self) -> ActivityState {
        match self.kind {
            RequestKind::Approval => ActivityState::Approval,
            RequestKind::Plan => ActivityState::Plan,
            RequestKind::Question => ActivityState::Question,
            // Mostly a server's form to fill in (an MCP elicitation): input,
            // not a permission, so it is not named as either.
            RequestKind::Consent => ActivityState::Waiting,
        }
    }
}

/// What waits for a person's answer. A version that doesn't know a field a
/// later one adds, here or in any part of it, takes the request for one it
/// can't read whole, unless the field is empty, `false` or zero: let that mean
/// the same as leaving the field out.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(remote = "Self")]
pub struct Request {
    /// Old JSON snapshots remain conservative; postcard peers use a matched version.
    #[serde(default)]
    pub kind: RequestKind,
    pub id: String,
    pub title: String,
    pub description: String,
    pub fields: Vec<Field>,
    /// Explicit provider decisions; no implicit approval or permissive default.
    pub actions: Vec<Choice>,
    /// What an approval asks to do, in parts. `None` for a request that asks
    /// for no action, and from a source that doesn't say.
    #[serde(
        default,
        skip_serializing_if = "crate::terminal_ipc::before_request_subjects"
    )]
    pub subject: Option<Box<Subject>>,
}

impl Request {
    /// Whether this is the request someone read as `read`. A client from
    /// before subjects read it without one, and its description, which is
    /// compared, says the same.
    pub fn reads_as(&self, read: &Self) -> bool {
        self == read
            || read.subject.is_none()
                && *read
                    == Self {
                        subject: None,
                        ..self.clone()
                    }
    }

    /// Each field paired with the key to display or suggest for it and
    /// whether that key came from `field.label` rather than `field.id`.
    ///
    /// Prefers a shorter, unambiguous `label` when `id` needs shell quoting
    /// (such as Claude's full-sentence question keys) or contains `=` (which
    /// `--field KEY=VALUE` cannot pass by ID), so callers can write
    /// `--field Style=…` instead of quoting the whole question.
    pub fn displayed_field_keys(&self) -> impl Iterator<Item = (&Field, &str, bool)> {
        self.fields.iter().enumerate().map(move |(index, field)| {
            let (key, used_label) = self.displayed_field_key(index, field);
            (field, key, used_label)
        })
    }

    fn displayed_field_key<'a>(&self, index: usize, field: &'a Field) -> (&'a str, bool) {
        let label = field.label.trim();
        let prefer_label = field.id.contains('=')
            || (crate::process::shell_quote(&field.id) != field.id && label.len() < field.id.len());
        if prefer_label
            && !label.is_empty()
            && !label.contains('=')
            && !label.chars().any(char::is_control)
            && self.label_is_unique_field_alias(index, label)
        {
            (label, true)
        } else {
            (&field.id, false)
        }
    }

    fn label_is_unique_field_alias(&self, index: usize, label: &str) -> bool {
        let mut matches = 0usize;
        for (other_index, other) in self.fields.iter().enumerate() {
            if other_index != index && other.id.eq_ignore_ascii_case(label) {
                return false;
            }
            if other.label.trim().eq_ignore_ascii_case(label) {
                matches += 1;
            }
        }
        matches == 1
    }
}

/// Omit the subject from a client before the protocol that added it. The
/// description it is sent says the same.
impl Serialize for Request {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        Self::serialize(self, serializer)
    }
}

/// A request from a source before subjects has none.
impl<'de> Deserialize<'de> for Request {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        if crate::terminal_ipc::decoding_before(crate::terminal_ipc::REQUEST_SUBJECTS) {
            return Self::deserialize(crate::terminal_ipc::WithoutTrailing::new(deserializer, 1));
        }
        Self::deserialize(deserializer)
    }
}
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ActiveModel {
    pub id: String,
    pub label: String,
    pub reasoning: Option<String>,
    pub default_reasoning: Option<String>,
    /// Provider-advertised aliases resolved to this concrete model ID.
    #[serde(default)]
    pub aliases: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct Model {
    pub id: String,
    pub label: String,
    pub reasoning: Vec<String>,
}

impl Model {
    /// One entry of the `models` Claude Code's `initialize` control response
    /// lists, which both a conversation and an account probe receive.
    pub fn from_claude(value: &serde_json::Value) -> Option<Self> {
        let id = value["value"].as_str()?;
        Some(Self {
            id: id.into(),
            label: value["displayName"].as_str().unwrap_or(id).into(),
            reasoning: strings(value["supportedEffortLevels"].as_array(), |effort| {
                effort.as_str()
            }),
        })
    }

    /// Whether a person choosing among `listed` sees this model there already
    /// under its other ID. Oh My Pi lists Anthropic's both by alias and by
    /// dated version, `claude-opus-4-5` and `claude-opus-4-5-20251101`, which
    /// are one model with one name. The alias stands for both, unless the
    /// dated one is among those `in_use`.
    pub fn repeats<'a>(&self, listed: impl IntoIterator<Item = &'a Self>, in_use: &[&str]) -> bool {
        let used = |model: &Self| in_use.contains(&model.id.as_str());
        // Most models are neither dated nor have a date in use, which settles
        // it without a look at the list.
        let may = dated_version(&self.id).is_some() || in_use.iter().any(|id| dates(id, &self.id));
        may && !used(self)
            && listed.into_iter().any(|other| {
                (dates(&self.id, &other.id) || used(other) && dates(&other.id, &self.id))
                    && same_words(&self.label, &other.label)
            })
    }

    /// Name the model Claude's default menu choice resolves to while keeping
    /// its alias and command ID recognizable in every catalog consumer.
    pub fn resolve_claude_labels(models: &mut [Self], values: &[serde_json::Value]) {
        for model in models.iter_mut().filter(|model| model.id == "default") {
            let Some(resolved) = values.iter().find_map(|value| {
                (value["value"].as_str() == Some(model.id.as_str()))
                    .then(|| value["resolvedModel"].as_str())
                    .flatten()
            }) else {
                continue;
            };
            let label = Self::claude_model_label(values, resolved);
            model.label = format!("Default ({label})");
        }
    }

    /// A concrete Claude model's canonical name, independent of whichever
    /// menu alias selected it. Special aliases may resolve to another family.
    pub fn claude_model_label(values: &[serde_json::Value], resolved: &str) -> String {
        let family = resolved
            .strip_prefix("claude-")
            .and_then(|id| id.split('-').next());
        values
            .iter()
            .find(|value| value["value"].as_str() == Some(resolved))
            .or_else(|| {
                family.and_then(|family| {
                    values.iter().find(|value| {
                        value["value"].as_str() == Some(family)
                            && value["resolvedModel"].as_str() == Some(resolved)
                    })
                })
            })
            .and_then(|value| value["displayName"].as_str())
            .unwrap_or(resolved)
            .to_owned()
    }

    /// One entry of the Codex app server's `model/list` page.
    ///
    /// An entry that does not describe its efforts, or does not name itself
    /// for the picker, is still a model the user can select, so only the
    /// unreadable parts are dropped; an entry without an ID is not a model.
    pub fn from_codex(value: &serde_json::Value) -> Option<Self> {
        let id = value["model"].as_str()?;
        Some(Self {
            id: id.into(),
            label: value["displayName"].as_str().unwrap_or(id).into(),
            reasoning: strings(value["supportedReasoningEfforts"].as_array(), |effort| {
                effort["reasoningEffort"].as_str()
            }),
        })
    }
}

/// `id` without the date it ends with, as in `claude-opus-4-5-20251101`.
fn dated_version(id: &str) -> Option<&str> {
    let (version, date) = id.rsplit_once('-')?;
    (date.len() == 8 && date.starts_with("20") && date.bytes().all(|byte| byte.is_ascii_digit()))
        .then_some(version)
}

/// Whether `dated` is a dated version of the model with the ID `alias`. The
/// alias of a major version's first release says so: `claude-opus-4-0`.
fn dates(dated: &str, alias: &str) -> bool {
    dated_version(dated)
        .is_some_and(|version| alias == version || alias.strip_suffix("-0") == Some(version))
}

/// "Claude Opus 4.1" and "Claude 4.1 Opus" are one name.
fn same_words(a: &str, b: &str) -> bool {
    let words = |label: &str| {
        let mut words: Vec<_> = label.split_whitespace().map(str::to_lowercase).collect();
        words.sort_unstable();
        words
    };
    words(a) == words(b)
}

#[cfg(test)]
mod model_label_tests;

fn strings(
    values: Option<&Vec<serde_json::Value>>,
    read: impl Fn(&serde_json::Value) -> Option<&str>,
) -> Vec<String> {
    values
        .into_iter()
        .flatten()
        .filter_map(read)
        .map(str::to_owned)
        .collect()
}
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SlashCommand {
    pub name: String,
    pub description: String,
}

impl SlashCommand {
    /// Whether `name` names this command. Case and a leading `/` don't
    /// matter, because some providers prefix their own names with one and a
    /// person typing from memory may write either.
    pub fn named(&self, name: &str) -> bool {
        self.name
            .trim_start_matches('/')
            .eq_ignore_ascii_case(name.trim_start_matches('/'))
    }
}
/// Something the provider will do on request that is not one of its own
/// commands: a repository skill, a saved prompt, a workflow.
///
/// The invocation is carried rather than derived from the name because each
/// provider spells it differently. Codex acts on a skill named in the message
/// text as `$Name`, which is not a command dispatch at all, so a client that
/// assumed a leading slash would send something the provider ignores.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Skill {
    pub name: String,
    pub description: String,
    pub invocation: String,
}
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(remote = "Self")]
pub struct Capabilities {
    pub steer: bool,
    pub queue: bool,
    pub attachments: bool,
    pub compact: bool,
    pub model_selection: bool,
    pub reasoning_selection: bool,
    #[serde(default)]
    pub fast_mode: bool,
    pub permission_modes: Vec<String>,
    pub skill_reach: SkillReach,
    #[serde(default)]
    pub queue_remove: bool,
    #[serde(default)]
    pub queue_start: bool,
    #[serde(default)]
    pub interrupt_modes: Vec<String>,
    #[serde(default)]
    pub branch: bool,
    /// Whether [`Command::StopSubagent`] is carried by the provider.
    #[serde(default)]
    pub stop_subagent: bool,
    /// Whether the provider's interrupt also stops subagents running in the
    /// background, rather than only the turn and the work inside it.
    #[serde(default)]
    pub interrupt_stops_background: bool,
    /// Whether [`Command::SendQueuedNow`] is carried: the provider can hand
    /// what is queued to a turn blocked on long work without stopping the
    /// work.
    #[serde(
        default,
        skip_serializing_if = "crate::terminal_ipc::before_send_queued_now"
    )]
    pub send_queued_now: bool,
    /// Whether what is queued when a turn is stopped or refused waits for
    /// the reader, who can send it with [`Command::SendQueuedNow`] or start
    /// one message of it, rather than starting the next turn by itself.
    #[serde(
        default,
        skip_serializing_if = "crate::terminal_ipc::before_queue_holds"
    )]
    pub queue_holds: bool,
    /// Whether [`Command::SideQuestion`] is carried: the provider can answer
    /// a question from the conversation's context beside it, without tools
    /// and without recording it.
    #[serde(
        default,
        skip_serializing_if = "crate::terminal_ipc::before_side_questions"
    )]
    pub side_questions: bool,
    /// What a daemon before any file went to any provider reported for an
    /// ACP agent that said it can't take inline images. Kept on the wire for
    /// [`crate::terminal_ipc::IMAGE_REFUSAL`]; a current daemon always
    /// reports false, since such an image goes by its path, and the window
    /// reads nothing from it: an older daemon that still refuses says so at
    /// Send.
    #[serde(
        default,
        skip_serializing_if = "crate::terminal_ipc::before_image_refusal"
    )]
    pub refuses_images: bool,
    /// Whether cagents keeps the conversation's schedule, so the reader can
    /// stop any of it with [`Command::StopScheduled`] whatever the agent is
    /// doing. False from a source before
    /// [`crate::terminal_ipc::OWNED_SCHEDULES`].
    #[serde(
        default,
        skip_serializing_if = "crate::terminal_ipc::before_owned_schedules"
    )]
    pub stops_schedule: bool,
}

/// Omit capabilities appended after the recipient's protocol version.
impl Serialize for Capabilities {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        Self::serialize(self, serializer)
    }
}

/// Default capabilities the source's protocol cannot report.
impl<'de> Deserialize<'de> for Capabilities {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        if crate::terminal_ipc::decoding_before(crate::terminal_ipc::SEND_QUEUED_NOW) {
            return Self::deserialize(crate::terminal_ipc::WithoutTrailing::new(deserializer, 5));
        }
        if crate::terminal_ipc::decoding_before(crate::terminal_ipc::QUEUE_HOLDS) {
            return Self::deserialize(crate::terminal_ipc::WithoutTrailing::new(deserializer, 4));
        }
        if crate::terminal_ipc::decoding_before(crate::terminal_ipc::SIDE_QUESTIONS) {
            return Self::deserialize(crate::terminal_ipc::WithoutTrailing::new(deserializer, 3));
        }
        if crate::terminal_ipc::decoding_before(crate::terminal_ipc::IMAGE_REFUSAL) {
            return Self::deserialize(crate::terminal_ipc::WithoutTrailing::new(deserializer, 2));
        }
        if crate::terminal_ipc::decoding_before(crate::terminal_ipc::OWNED_SCHEDULES) {
            return Self::deserialize(crate::terminal_ipc::WithoutTrailing::new(deserializer, 1));
        }
        Self::deserialize(deserializer)
    }
}
/// Provider-confirmed speed setting, independent of model reasoning effort.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct FastMode {
    pub state: FastModeState,
    pub disabled_reason: Option<String>,
}
impl FastMode {
    pub fn enabled(&self) -> bool {
        matches!(self.state, FastModeState::On | FastModeState::Cooldown)
    }
    pub fn changeable(&self) -> bool {
        self.enabled() || self.disabled_reason.as_deref().is_none_or(Self::opt_in)
    }
    /// Why the provider keeps fast mode off, said for the person, or `None`
    /// when nothing does or the person has only to turn it on.
    pub fn unavailable_reason(&self) -> Option<String> {
        let reason = self
            .disabled_reason
            .as_deref()
            .filter(|reason| !Self::opt_in(reason))?;
        Some(match reason {
            "model" | "unsupported_model" => {
                "Fast mode is unavailable for the selected model.".into()
            }
            "organization" | "org_disabled" => "Fast mode is disabled by the organization.".into(),
            "subscription" | "subscription_required" => {
                "Fast mode is unavailable on this account's plan.".into()
            }
            // A provider that explains itself is quoted.
            reason if reason.contains(' ') => reason.to_owned(),
            _ => "The provider has disabled fast mode for this chat.".into(),
        })
    }
    /// A reason that only means the person hasn't asked for fast mode yet.
    fn opt_in(reason: &str) -> bool {
        matches!(reason, "preference" | "sdk_opt_in_required")
    }
}
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FastModeState {
    #[default]
    Off,
    On,
    Cooldown,
}

/// Which of the skills a message names the provider loads with it.
///
/// Every provider reads a skill named in a message, but not every one reads
/// all of them: a skill it does not load reaches the agent as plain words,
/// which the agent may or may not act on.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub enum SkillReach {
    /// Every skill named anywhere in the message, as Codex reads `$name`.
    #[default]
    Anywhere,
    /// Only a skill the message opens with, as Claude Code expands a leading
    /// `/name`; one named later is left for the agent to take up.
    Leading,
    /// Only the first skill named, wherever it is, as oh-my-pi reads
    /// `/skill:name`: set apart by whitespace, and in a message that does not
    /// open with another command or a shell escape.
    First,
}
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(remote = "Self")]
pub struct Usage {
    pub input_tokens: u64,
    pub output_tokens: u64,
    pub context_tokens: u64,
    /// The model's whole context window.
    pub context_limit: u64,
    pub cost_microusd: Option<u64>,
    /// API-equivalent estimate when the provider does not report a cost.
    #[serde(default)]
    pub cost_estimate: Option<pricing::CostEstimate>,
    /// Where the provider compacts the conversation on its own: the
    /// auto-compaction window as the provider resolved it from its settings,
    /// environment and model. `None` where auto-compaction is off or the
    /// provider did not say, which leaves the whole window as the budget.
    /// Absent from an older record or source, which said nothing about it.
    #[serde(default)]
    pub compact_limit: Option<u64>,
}

/// The fields of [`Usage`] before [`crate::terminal_ipc::USAGE_COMPACT_LIMIT`].
#[derive(Serialize, Deserialize)]
#[serde(rename = "Usage")]
struct UsageBefore<C> {
    input_tokens: u64,
    output_tokens: u64,
    context_tokens: u64,
    context_limit: u64,
    cost_microusd: Option<u64>,
    #[serde(default)]
    cost_estimate: C,
}

/// As derived, except that a client from before the compaction point is sent
/// the fields it decodes.
impl Serialize for Usage {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        if !crate::terminal_ipc::encoding_before(crate::terminal_ipc::USAGE_COMPACT_LIMIT) {
            return Self::serialize(self, serializer);
        }
        UsageBefore {
            input_tokens: self.input_tokens,
            output_tokens: self.output_tokens,
            context_tokens: self.context_tokens,
            context_limit: self.context_limit,
            cost_microusd: self.cost_microusd,
            cost_estimate: &self.cost_estimate,
        }
        .serialize(serializer)
    }
}

/// As derived, except that one from a source before the compaction point has
/// none to read, which leaves the whole window as the budget.
impl<'de> Deserialize<'de> for Usage {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        if !crate::terminal_ipc::decoding_before(crate::terminal_ipc::USAGE_COMPACT_LIMIT) {
            return Self::deserialize(deserializer);
        }
        let UsageBefore {
            input_tokens,
            output_tokens,
            context_tokens,
            context_limit,
            cost_microusd,
            cost_estimate,
        } = UsageBefore::<Option<pricing::CostEstimate>>::deserialize(deserializer)?;
        Ok(Self {
            input_tokens,
            output_tokens,
            context_tokens,
            context_limit,
            cost_microusd,
            cost_estimate,
            compact_limit: None,
        })
    }
}

impl Usage {
    /// The budget a reader plans the conversation against: the
    /// auto-compaction window where the provider compacts before the model's
    /// window is full, otherwise the whole window. Zero where neither is known.
    pub fn context_budget(&self) -> u64 {
        match (self.compact_limit, self.context_limit) {
            (Some(compact), 0) => compact,
            (Some(compact), window) => compact.min(window),
            (None, window) => window,
        }
    }

    /// Whether [`Self::context_budget`] ends at auto-compaction before the
    /// model's window does.
    pub fn compacts_early(&self) -> bool {
        self.compact_limit
            .is_some_and(|compact| self.context_limit == 0 || compact < self.context_limit)
    }
}

/// One step of a plan a provider published, with the state it is in.
///
/// A plan is carried as its steps rather than as the document the provider
/// wrote, because the surface pins it above the transcript and what a reader
/// needs from a pinned plan is which step is being worked on now. Codex used
/// to reach the transcript as a text item holding the raw JSON of its plan
/// payload, which is the same information in the one shape nobody can read.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PlanStep {
    pub text: String,
    pub status: PlanState,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub enum PlanState {
    #[default]
    Pending,
    Active,
    Done,
}
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub enum Event {
    /// Correlated account/read proof; runtime fences the captured auth failure.
    LoginRecovered {
        failure: String,
    },
    /// A failed verification is fenced to the same captured auth failure too.
    LoginVerificationFailed {
        failure: String,
        detail: String,
    },
    /// Providers correlate this to their latest completed turn before emitting
    /// it. The actor adds its monotonic turn generation at publication.
    PromptSuggestion {
        session_id: String,
        source: String,
        text: String,
    },
    PromptSuggestionCleared,

    /// A provider-confirmed conversation reset. The next Session event supplies
    /// its authoritative identity; never infer an ID from a reset hint.
    Reset {
        reason: String,
    },
    Session {
        id: String,
        /// Absent means no new name. A different session or Reset clears an old name.
        title: Option<String>,
    },
    Capabilities(Capabilities),
    PermissionMode(Option<String>),
    /// The permission mode that follows the one in force; see
    /// [`Snapshot::next_permission_mode`].
    NextPermissionMode(Option<String>),
    /// The provider doesn't take the permission mode it was asked for last; see
    /// [`Snapshot::refused_permission_mode`].
    PermissionModeRefused(String),
    /// What the next process has to finish; see [`Snapshot::left_to_do`].
    LeftToDo(String),
    PermissionSettings(PermissionSettings),
    PermissionDenied(PermissionDenial),
    PermissionDenialDismissed {
        tool_use_id: String,
    },
    Models {
        models: Vec<Model>,
        selected: Option<String>,
        reasoning: Option<String>,
        /// For ACP, the models whose levels this update directly reports.
        #[serde(default)]
        acp_reasoning_observed: Option<Vec<String>>,
    },
    ActiveModel(Option<ActiveModel>),
    FastMode(FastMode),
    Commands(Vec<SlashCommand>),
    Skills(Vec<Skill>),
    /// Upsert a completed/history item without duplicating a streamed item.
    Item(Item),
    /// An append to a tracked command/tool output, never an authoritative rewrite.
    OutputDelta {
        id: String,
        offset: usize,
        delta: String,
    },
    /// A sparse update: empty text and `None` leave what is known in place.
    Subagent {
        id: String,
        kind: String,
        description: String,
        status: Option<ToolStatus>,
        background: Option<bool>,
        model: Option<String>,
        waiting: Option<bool>,
        detail: Option<String>,
    },
    SubagentItem {
        id: String,
        item: Item,
    },
    /// Items of a subagent read from its history, as [`Self::History`] is of
    /// the conversation's own. When they came is what they say, if anything.
    SubagentHistory {
        id: String,
        items: Vec<Item>,
    },
    SubagentOutputDelta {
        id: String,
        item_id: String,
        offset: usize,
        delta: String,
    },
    SubagentTextDelta {
        id: String,
        item_id: String,
        role: Role,
        thinking: bool,
        delta: String,
    },
    SubagentItemsRemoved {
        id: String,
        ids: Vec<String>,
    },
    ItemsRemoved {
        ids: Vec<String>,
    },
    History {
        items: Vec<Item>,
        has_earlier: bool,
        /// How many items the provider holds before this page and has not
        /// handed over: exact when it knows its length, an estimate when it
        /// can only tell roughly, and `None` when it cannot tell at all.
        /// Meaningless once `has_earlier` is false, when there are none.
        #[serde(default)]
        unfetched: Option<u64>,
    },
    TextDelta {
        id: String,
        role: Role,
        thinking: bool,
        delta: String,
    },
    Request(Request),
    RequestResolved {
        id: String,
    },
    Status {
        busy: bool,
        detail: String,
    },
    Usage(Usage),
    /// The text last offered was sent.
    ComposerCleared,
    Composer {
        text: String,
        /// What of it the person wrote; see [`Snapshot::returned_draft`].
        returned: Option<String>,
    },
    /// Offered to the user; never opened automatically.
    OpenUrl {
        url: String,
        instructions: String,
    },
    Error {
        message: String,
        fatal: bool,
    },
    Exited {
        code: Option<i32>,
    },
    /// Authoritative provider attention independent of request presentation.
    Waiting(bool),
    /// How many background tasks the provider now reports live; see
    /// [`Snapshot::background_tasks`].
    BackgroundTasks(usize),
    /// The tasks the agent left running, apart from its subagents, replacing
    /// the last; see [`Snapshot::left_running`].
    LeftRunning(crate::agent::background::Tasks),
    /// The commands the provider now reports running in the background; see
    /// [`Snapshot::background_commands`].
    BackgroundCommands(Vec<String>),
    /// The plan the provider is now working to, replacing any earlier one.
    ///
    /// A plan is republished whole on every revision, so the newest event is
    /// the plan: there is no incremental step state to merge.
    Plan {
        steps: Vec<PlanStep>,
    },
    /// What the provider's CLI reported about the account this conversation
    /// runs on. It is about the account, not the conversation: the runtime
    /// forwards it to every surface and keeps it out of the transcript.
    AccountUsage(crate::account::LiveReport),
    /// The actor can page saved history but cannot execute provider commands.
    ReadOnlyHistory {
        reason: ReadOnlyReason,
    },
    /// Whether the provider now takes commands. A provider refuses them
    /// while it connects or loads a conversation, and says so only by
    /// refusing, which a sender cannot tell from a refusal of the command.
    Ready(bool),
    /// A new main turn for presentation, independently of aggregate subagent
    /// activity. An adapter may emit this while sending the prompt.
    TurnStarted,
    /// A live provider confirmed the new main turn, after any optimistic start.
    /// Consumed by the actor without exposing it in the protocol or transcript.
    #[serde(skip)]
    TurnStartConfirmed,
    /// The provider's current turn settled; its final attention outcome may
    /// still await a correlated control acknowledgement.
    TurnSettled,
    /// Authoritative live turn completion, independent of ordinary history,
    /// tool results, compaction and presentation status.
    TurnFinished {
        key: Option<String>,
        outcome: crate::notifications::Kind,
    },
    /// Correlated to the harness prompt when it was accepted by this adapter,
    /// not when a potentially delayed provider result reaches the daemon.
    Execution {
        run: crate::model::RunId,
        event: crate::agent_execution::ProviderEvent,
    },
    QueueChanged(Vec<QueuedMessage>),
    QueueRemoval(QueueRemoval),
    /// How a request to send what is queued now stands, or `None` once it is
    /// over: the messages it named left the queue or the turn ended.
    SendNow(Option<SendNow>),
    /// Published until the provider has answered the asynchronous history
    /// request, independently of the command acknowledgement.
    HistoryLoading(bool),
    /// A reread of the newest provider page, which may contain entirely new
    /// items after missed live notifications. Disjoint older pages prepend;
    /// disjoint latest pages append.
    LatestHistory {
        items: Vec<Item>,
        has_earlier: bool,
        /// See [`Event::History`].
        #[serde(default)]
        unfetched: Option<u64>,
    },
    /// Establish the cached/live boundary before an asynchronous newest-page
    /// request. Its response may arrive after newer live items.
    LatestHistoryStarted,
    /// A retryable history RPC failure, independent of turn failures.
    HistoryError(String),
    /// A successful cached/provider page can recover its own active error.
    HistoryRecovered,
    InterruptMode(String),
    BranchPoints(Vec<BranchPoint>),
    /// What is known of a fork before it opens; see [`Snapshot::fork_made`].
    ForkMade(ForkMade),
    Forked(String),
    /// How the provider addresses a subagent, which it says only once the
    /// agent has started.
    AgentAddress(AgentAddress),
    /// Live evidence about the main conversation's prompt cache. The
    /// runtime keeps it beside the transcript, never in it.
    PromptCache(prompt_cache::Evidence),
    /// A prompt-derived title from the exact conversation's opening.
    #[cfg(feature = "host")]
    OpeningTitle(OpeningTitle),
    /// The provider has established that no older messages can supply a name.
    #[cfg(feature = "host")]
    OpeningHistoryComplete,
    /// An explicit removal of the provider name for this exact conversation.
    #[cfg(feature = "host")]
    ProviderTitleCleared {
        id: String,
    },
    /// The model changed and its context window and compaction limit are unknown.
    #[cfg(feature = "host")]
    #[serde(skip)]
    ContextBudgetInvalidated,
    /// Transfer an Antigravity child's provisional tool steps to its invocation.
    #[cfg(feature = "host")]
    #[serde(skip)]
    SubagentMerged {
        from: String,
        into: String,
    },
    /// The adapter stopped following this child to make room for another.
    #[cfg(feature = "host")]
    #[serde(skip)]
    SubagentRetired {
        id: String,
    },
    /// Settle a scoped tool whose optional adapter body is unavailable.
    /// The actor applies this to its transcript before publishing a snapshot.
    #[cfg(feature = "host")]
    #[serde(skip)]
    ToolSettlement {
        parent: Option<String>,
        id: String,
        status: ToolStatus,
        exit_code: Option<i32>,
        detail: Option<ToolSettlementDetail>,
    },
    /// The answer to a [`Command::SideQuestion`]. The runtime hands it to the
    /// surfaces and keeps it out of the snapshot and the store, so it is
    /// never serialized.
    #[serde(skip)]
    SideAnswer(SideAnswer),
    /// What the provider will now run by itself, replacing what it would
    /// before; see [`Snapshot::schedule`].
    Schedule(Schedule),
    /// The provider identified a turn that was already running when attached.
    /// The actor follows its outcome without announcing a new start.
    #[cfg(feature = "host")]
    #[serde(skip)]
    TurnAdopted,
    /// The provider accepted a reader's Stop for the parent turn awaiting its outcome.
    #[cfg(feature = "host")]
    #[serde(skip)]
    ReaderStopAccepted,
    /// The provider's confirmed history matches a saved unknown outcome.
    #[cfg(feature = "host")]
    #[serde(skip)]
    UnknownTurnRestored(UnknownTurnOutcome),
    /// A change to the scope of an earlier grant, even if the next mode is unchanged.
    #[cfg(feature = "host")]
    #[serde(skip)]
    GrantedAccess(Option<permission_mode::GrantedAccess>),
    /// Append bytes to a running tool's input in the daemon's transcript store.
    #[cfg(feature = "host")]
    #[serde(skip)]
    ToolInputDelta {
        id: String,
        offset: usize,
        delta: String,
    },
}

#[cfg(feature = "host")]
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ToolSettlementDetail {
    Output(String),
    CommandSummary(String),
    EditApplied {
        updated: bool,
        diff: Option<String>,
    },
    EditFailed {
        name: String,
        input: Option<String>,
        output: String,
    },
}

/// The invocation, its arguments, and any expanded body in a Claude command record.
pub fn claude_command_parts(content: &str) -> Option<(&str, &str, &str)> {
    let mut rest = content.trim_start();
    let name_first = if rest.starts_with("<command-name>") {
        true
    } else if rest.starts_with("<command-message>") {
        false
    } else {
        return None;
    };
    let mut element = |open: &str, close: &str| {
        let (value, after) = rest.trim_start().strip_prefix(open)?.split_once(close)?;
        rest = after;
        Some(value)
    };
    let (name, message) = if name_first {
        (
            element("<command-name>", "</command-name>")?,
            element("<command-message>", "</command-message>")?,
        )
    } else {
        let message = element("<command-message>", "</command-message>")?;
        (element("<command-name>", "</command-name>")?, message)
    };
    let message = message.strip_prefix('/').unwrap_or(message);
    if message.is_empty() || name.strip_prefix('/')? != message {
        return None;
    }
    // The last end, since the arguments may quote one.
    let (arguments, rest) = rest
        .trim_start()
        .strip_prefix("<command-args>")?
        .rsplit_once("</command-args>")?;
    Some((name, arguments, rest))
}

/// A provider-independent title inferred from what the person asked.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum OpeningTitle {
    /// It opened with something no words describe, such as a document.
    Conversation,
    Image,
    /// The short form of a request; see `workspace_model::request_title`.
    Prompt(#[serde(deserialize_with = "short_form")] String),
}

fn short_form<'de, D: serde::Deserializer<'de>>(deserializer: D) -> Result<String, D::Error> {
    let mut title = String::deserialize(deserializer)?;
    crate::workspace_model::tidy_short_form(&mut title);
    Ok(title)
}

impl OpeningTitle {
    pub fn text(&self) -> &str {
        match self {
            Self::Conversation => crate::workspace_model::UNNAMED_CONVERSATION,
            Self::Image => "Image conversation",
            Self::Prompt(title) => title,
        }
    }

    /// Whether a later message that names a task may still replace it: it
    /// opened with a greeting, a picture or anything else that names none.
    pub fn provisional(&self) -> bool {
        match self {
            Self::Conversation | Self::Image => true,
            Self::Prompt(title) => !crate::workspace_model::names_task(title),
        }
    }

    pub fn from_text(text: &str) -> Option<Self> {
        Self::from_text_with_images(text, false)
    }

    pub fn from_text_with_images(text: &str, has_image: bool) -> Option<Self> {
        let text = asked_again(text).unwrap_or(text).trim();
        // What cagents or another agent sent names nothing the person asked,
        // nor does what stands in for a goal whose words were lost.
        if text.is_empty()
            || mailbox_prompt(text)
            || worded_by_cagents(text)
            || prompt_end(text).is_some()
            || text == crate::agent::codex::LONG_GOAL
        {
            return None;
        }
        let title = crate::workspace_model::request_title_with_images(text, has_image)
            .map(Self::Prompt)
            .unwrap_or_else(|| {
                if crate::workspace_model::image_placeholder_prompt(text) {
                    Self::Image
                } else {
                    Self::Conversation
                }
            });
        Some(title)
    }

    pub fn observe(current: &mut Option<Self>, item: &Item) {
        if item.role != Role::User || current.as_ref().is_some_and(|title| !title.provisional()) {
            return;
        }
        let candidate = match &item.content {
            ItemContent::Text {
                text,
                thinking: false,
                ..
            } => Self::from_text(text),
            ItemContent::Image { .. } => Some(Self::Image),
            _ => None,
        };
        if let Some(candidate) = candidate
            && (matches!(current, None | Some(Self::Conversation)) || !candidate.provisional())
        {
            *current = Some(candidate);
        }
    }
}

fn mailbox_prompt(text: &str) -> bool {
    crate::agent_execution::mailbox::looks_like_delivery(text)
}

#[cfg(test)]
mod retained_native_pair_tests;

#[cfg(test)]
mod tests;
