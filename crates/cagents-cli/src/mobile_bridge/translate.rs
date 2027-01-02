//! From the daemon's types to the mobile API's.
//!
//! Everything here is a pure function of what the daemon reported, so the
//! translation can be tested without one. The daemon's types change with its
//! protocol; the mobile API's must not, which is why every `match` below
//! names each daemon variant: a new one fails to compile here until someone
//! decides how a phone sees it.

use std::{
    borrow::Cow,
    collections::HashMap,
    path::{Path, PathBuf},
    sync::Arc,
};

use cagents_mobile_api as api;

use super::pictures::Known;
use cagents::{
    agent::{
        ActivityState, Provider,
        background::Background,
        standing::{Failure, Standing},
    },
    agent_execution::{State, directory},
    chat::{
        self,
        claude_login::ClaudeLogin,
        command_reading::{self, Reading},
        edit_preview,
        step_title::{self, Tally},
        subject::spelled_out,
        tool_title::Title,
        turn_outcome::{self, TurnOutcome},
    },
    notifications,
    terminal::ipc::named::{LimitWaitState, LimitWaitView},
    workspace_model::{self, WorkspaceModel},
};

/// Tool output is clipped to its last this many bytes: the end of a build or
/// test run says how it went.
const OUTPUT_TAIL_BYTES: usize = 4 * 1024;
/// Tool input, such as a JSON argument object, is clipped to its start.
const INPUT_HEAD_BYTES: usize = 2 * 1024;
/// A delivered report is often the point of a conversation, so it keeps more.
const DELIVERY_HEAD_BYTES: usize = 32 * 1024;

/// Names a linked worktree, given its project's repository and the
/// checkout's path, by its branch or else its directory. Reading the branch
/// touches Git's files, so the overview passes one that reads each checkout
/// once per snapshot, and tests pass their own.
pub type NameWorktree<'a> = dyn FnMut(&Path, &Path) -> String + 'a;

/// How a phone names a checkout: absent for the project's main checkout.
fn worktree(repository: &Path, checkout: &Path, name: &mut NameWorktree<'_>) -> Option<String> {
    (!workspace_model::main_checkout_location(repository, checkout))
        .then(|| name(repository, checkout))
}

/// A linked worktree's branch, or its directory's name when no branch is
/// checked out there, as the desktop sidebar labels it.
pub fn worktree_name(repository: &Path, checkout: &Path) -> String {
    workspace_model::checkout_branch(repository, checkout).unwrap_or_else(|| {
        checkout.file_name().map_or_else(
            || path_text(checkout),
            |name| name.to_string_lossy().into_owned(),
        )
    })
}

/// The open projects and their channels in the order the desktop sidebar
/// lists them: the shared project order, then each project's saved
/// navigation order, with channels it doesn't hold yet first, newest first.
pub fn projects(model: &WorkspaceModel, name: &mut NameWorktree<'_>) -> Vec<api::Project> {
    model
        .projects_in_order()
        .into_iter()
        .filter(|project| !model.closed_projects.contains(&project.repository))
        .map(|project| {
            let channels = model
                .sidebar_channels(&project.repository)
                .into_iter()
                .map(|channel| api::Channel {
                    id: channel.id.to_string(),
                    title: channel.title.clone(),
                    worktree: channel
                        .checkout
                        .as_deref()
                        .and_then(|checkout| worktree(&project.repository, checkout, name)),
                })
                .collect();
            api::Project {
                id: path_text(&project.repository),
                name: project.name.clone(),
                channels,
            }
        })
        .collect()
}

/// `asks` is what the daemon says it asked to save or schedule that waits for
/// the person, and `limit_wait` says whether a usage-limited chat goes on by
/// itself once there is usage again.
pub fn session(
    member: &directory::Member,
    asks: Option<&str>,
    limit_wait: Option<&LimitWaitView>,
    name: &mut NameWorktree<'_>,
) -> api::Session {
    let entry = &member.session;
    let saved_request = asks
        .filter(|_| waits_for_saved_request(member))
        .map(decided_on_the_computer);
    let asks_to_save = saved_request.is_some();
    let standing = standing(member);
    let goes_on = limit_wait.is_some_and(|wait| wait.state == LimitWaitState::Waiting);
    let limit = match (&member.limit, limit_wait.filter(|_| goes_on)) {
        (Some(limit), wait) => Some(api::SessionLimit {
            resets_at: limit
                .resets_at
                .and_then(|seconds| u64::try_from(seconds).ok())
                .map(|seconds| seconds.saturating_mul(1_000))
                .or_else(|| wait.and_then(|wait| wait.until_ms)),
            reset: limit.reset.clone(),
            goes_on,
        }),
        (None, Some(wait)) if standing == Some(api::Standing::Limited) => Some(api::SessionLimit {
            resets_at: wait.until_ms,
            reset: None,
            goes_on: true,
        }),
        (None, _) => None,
    };
    api::Session {
        id: entry.id.to_string(),
        lineage: entry.lineage.to_string(),
        surface: match entry.surface {
            directory::Surface::Chat => api::Surface::Chat,
            directory::Surface::Terminal => api::Surface::Terminal,
        },
        provider: entry.provider.map(|provider| provider_id(provider).into()),
        provider_label: entry.provider.map(|provider| provider.label().into()),
        title: entry.title.clone(),
        project: entry.project_name.clone(),
        project_id: entry.project.as_deref().map(path_text),
        channel: entry.channel.map(|channel| channel.to_string()),
        worktree: entry
            .project
            .as_deref()
            .zip(entry.worktree.as_deref())
            .and_then(|(repository, checkout)| worktree(repository, checkout, name)),
        directory: entry.directory.as_ref().map(|path| path_text(path)),
        activity: if asks_to_save {
            api::Activity::Waiting
        } else {
            activity(entry.state)
        },
        waiting_for: if asks_to_save {
            Some(api::WaitingFor::Approval)
        } else {
            waiting_for(entry.state)
        },
        background: background(entry.state, member.background.as_ref()),
        standing,
        request: member
            .request
            .as_ref()
            .filter(|_| entry.state.waits_on_user() && !member.exited)
            .map(request_summary),
        saved_request,
        exited: member.exited,
        failure: member.failure.clone().filter(|_| !failure_over(member)),
        limit,
        active_at: member.active_at,
        agent: entry.delegation.as_ref().map(|delegation| api::Agent {
            id: delegation.agent.to_string(),
            owner: match &delegation.owner {
                directory::Owner::User => api::AgentOwner::User,
                directory::Owner::Session(_) => api::AgentOwner::Session,
                directory::Owner::Automation(_) => api::AgentOwner::Automation,
            },
            owner_lineage: match &delegation.owner {
                directory::Owner::Session(lineage) => Some(lineage.to_string()),
                directory::Owner::User | directory::Owner::Automation(_) => None,
            },
            run: delegation.run_state.map(run_state),
        }),
        watchable: entry.surface == directory::Surface::Chat && !member.exited,
        terminal_watchable: terminal_provider(member).is_some(),
    }
}

/// Whether what it asked to save or schedule is what it waits for. What its
/// provider asks comes first.
fn waits_for_saved_request(member: &directory::Member) -> bool {
    !member.exited
        && !member.session.state.waits_on_user()
        && member.standing == Some(Standing::Approval)
}

/// Leads with where to decide it, which a phone that cuts the line then still
/// says.
fn decided_on_the_computer(asks: &str) -> String {
    notifications::presentation::plain_preview(&format!("Decide on your computer: {asks}"))
}

/// Whether what went wrong is behind it: the person settled it, or a lifted
/// limit left it there. A lost connection is no failure of the agent's. The
/// daemon keeps no record of an automation's failures, so they stay said.
fn failure_over(member: &directory::Member) -> bool {
    let automation = member
        .session
        .delegation
        .as_ref()
        .is_some_and(|agent| matches!(agent.owner, directory::Owner::Automation(_)));
    match member.standing {
        Some(Standing::NotConnected) => true,
        Some(Standing::Idle | Standing::Background) => !automation,
        _ => false,
    }
}

pub(super) fn terminal_provider(member: &directory::Member) -> Option<Provider> {
    let entry = &member.session;
    if entry.surface == directory::Surface::Terminal && !member.exited {
        entry.provider
    } else {
        None
    }
}

/// A provider's ID in the mobile API, fixed here rather than borrowed from
/// an internal name that could change.
pub(super) fn provider_id(provider: Provider) -> &'static str {
    match provider {
        Provider::Omp => "omp",
        Provider::Claude => "claude",
        Provider::Codex => "codex",
        Provider::Antigravity => "antigravity",
        Provider::Muse => "muse",
        Provider::OpenCode => "opencode",
        Provider::Vibe => "vibe",
    }
}

pub(super) fn path_text(path: &std::path::Path) -> String {
    path.to_string_lossy().into_owned()
}

/// What an agent does, in the few states a phone knows. One whose own work
/// waits for what it left running still works; one that finished, and only
/// left something running or a turn scheduled, is idle. [`background`] says
/// what goes on.
pub fn activity(state: ActivityState) -> api::Activity {
    match state {
        ActivityState::Unknown => api::Activity::Unknown,
        ActivityState::Idle | ActivityState::LeftRunning | ActivityState::Scheduled => {
            api::Activity::Idle
        }
        ActivityState::Working | ActivityState::Background => api::Activity::Working,
        // The mobile API names no kind of wait; the request itself says.
        ActivityState::Waiting
        | ActivityState::Approval
        | ActivityState::Question
        | ActivityState::Plan => api::Activity::Waiting,
    }
}

/// What a session is doing where [`activity`] alone would mislead. What waits
/// for the person comes first, and an exit is said by itself.
fn standing(member: &directory::Member) -> Option<api::Standing> {
    // An exit is said by itself, however it came about.
    if member.exited || member.waits_on_user() {
        return None;
    }
    match member.shown()? {
        directory::Shown::Exited => None,
        directory::Shown::Limited => Some(api::Standing::Limited),
        directory::Shown::Failed(failure) => Some(match failure {
            Failure::Failed => api::Standing::Failed,
            Failure::Crashed => api::Standing::Crashed,
            Failure::CutOff => api::Standing::CutOff,
        }),
        directory::Shown::Starting => Some(api::Standing::Starting),
        directory::Shown::Stopping => Some(api::Standing::Stopping),
        directory::Shown::Reported(ActivityState::Unknown) => {
            (member.standing == Some(Standing::NotConnected)).then_some(api::Standing::NotConnected)
        }
        directory::Shown::Reported(state) => in_background(state),
    }
}

fn in_background(state: ActivityState) -> Option<api::Standing> {
    match state {
        ActivityState::Background => Some(api::Standing::Background),
        ActivityState::LeftRunning => Some(api::Standing::LeftRunning),
        ActivityState::Scheduled => Some(api::Standing::Scheduled),
        ActivityState::Unknown
        | ActivityState::Idle
        | ActivityState::Working
        | ActivityState::Waiting
        | ActivityState::Approval
        | ActivityState::Question
        | ActivityState::Plan => None,
    }
}

/// What a watched conversation itself shows of [`standing`].
fn conversation_standing(snapshot: &chat::Snapshot, state: ActivityState) -> Option<api::Standing> {
    let coming_up = !snapshot.ready
        && !snapshot.busy
        && !snapshot.exited
        && snapshot.error.is_none()
        && snapshot.read_only_reason.is_none();
    if state.waits_on_user() {
        None
    } else if snapshot.stopping() {
        Some(api::Standing::Stopping)
    } else if coming_up {
        Some(api::Standing::Starting)
    } else {
        in_background(state)
    }
}

/// What goes on for an agent that does nothing itself, as the desktop says it:
/// what it left running, or when it runs again.
fn background(state: ActivityState, left: Option<&Background>) -> Option<String> {
    left.filter(|_| state.runs_in_background() || state == ActivityState::Scheduled)
        .map(|left| left.sentence(state, chat::now_ms().unwrap_or_default()))
}

fn waiting_for(state: ActivityState) -> Option<api::WaitingFor> {
    match state {
        ActivityState::Approval => Some(api::WaitingFor::Approval),
        ActivityState::Question => Some(api::WaitingFor::Question),
        ActivityState::Plan => Some(api::WaitingFor::Plan),
        ActivityState::Unknown
        | ActivityState::Idle
        | ActivityState::Working
        | ActivityState::Background
        | ActivityState::LeftRunning
        | ActivityState::Scheduled
        | ActivityState::Waiting => None,
    }
}

fn run_state(state: State) -> api::RunState {
    match state {
        State::Accepted => api::RunState::Accepted,
        State::Running => api::RunState::Running,
        State::Waiting => api::RunState::Waiting,
        State::Succeeded => api::RunState::Succeeded,
        State::Failed => api::RunState::Failed,
        State::Cancelled => api::RunState::Cancelled,
        State::Interrupted => api::RunState::Interrupted,
    }
}

/// Whether the next message resumes the conversation: the daemon let its idle
/// provider go, or its provider ended once it had an ID to resume it by.
pub fn resumable(snapshot: &chat::Snapshot) -> bool {
    snapshot.exited
        && (snapshot.provider_parked || snapshot.session_id.is_some())
        && snapshot.read_only_reason.is_none()
}

/// A stop can withdraw a steer before the running turn has ended. The
/// provider tells us whether the messages then wait for the reader.
fn queue_timing(snapshot: &chat::Snapshot, delivery: chat::QueueDelivery) -> api::QueueTiming {
    use api::QueueTiming;
    use chat::QueueDelivery;
    match delivery {
        QueueDelivery::WithAgent => QueueTiming::NextStep,
        _ if snapshot.capabilities.queue_holds && (snapshot.stopping() || !snapshot.busy) => {
            QueueTiming::Held
        }
        _ if snapshot.stopping() => QueueTiming::NextTurn,
        QueueDelivery::NextStep if snapshot.compacting => QueueTiming::AfterCompaction,
        QueueDelivery::NextStep => QueueTiming::NextStep,
        QueueDelivery::NextTurn => QueueTiming::NextTurn,
    }
}

pub fn conversation_state(snapshot: &chat::Snapshot) -> api::ConversationState {
    let resumable = resumable(snapshot);
    // Nothing goes on in it, whatever its provider last reported.
    let state = if resumable {
        ActivityState::Idle
    } else {
        snapshot.activity()
    };
    let left = snapshot.background();
    api::ConversationState {
        // The list the phone holds says what the session is called. What its
        // provider alone calls it could only be a second name.
        title: None,
        activity: activity(state),
        background: background(state, left.as_ref()),
        standing: conversation_standing(snapshot, state),
        busy: snapshot.busy,
        ready: snapshot.ready || resumable,
        can_attach_image: snapshot.capabilities.attachments,
        exited: snapshot.exited && !resumable,
        error: snapshot.error.clone(),
        read_only: snapshot.read_only_reason.clone(),
        has_earlier: snapshot.has_earlier,
        has_later: snapshot.has_later,
        loading_earlier: snapshot.history_loading,
        model: snapshot.selected_model.clone(),
        requests: snapshot.requests.iter().map(request).collect(),
        queued: snapshot
            .queued_messages
            .iter()
            .map(|message| api::QueuedMessage {
                id: message.id.clone(),
                text: message.text.clone(),
                files: message
                    .attachments
                    .iter()
                    .filter(|attachment| attachment.reference.is_none())
                    .map(chat::Attachment::label)
                    .collect(),
                with_agent: message.delivery == chat::QueueDelivery::WithAgent,
                timing: Some(queue_timing(snapshot, message.delivery)),
            })
            .collect(),
        plan: plan(snapshot),
        subagents: snapshot
            .subagents
            .iter()
            // The phone aggregates live subagents. Unloaded catalog rows
            // carry a desktop history observation rather than live work.
            .filter(|agent| !agent.listed_only())
            .map(|agent| api::Subagent {
                id: agent.id.clone(),
                kind: agent.kind.clone(),
                description: agent.description.clone(),
                status: tool_status(agent.status),
                waiting: agent.waiting,
            })
            .collect(),
        controls: Some(controls(snapshot)),
        send_now: snapshot.send_now.map(send_now),
        reasoning: snapshot.reasoning.clone(),
        permission_mode: snapshot.permission_mode_ahead().map(str::to_owned),
        fast_mode: snapshot
            .capabilities
            .fast_mode
            .then(|| fast_mode(snapshot.fast_mode.as_ref())),
        finished: finished(snapshot, TurnOutcome::of(snapshot)),
        last_active: last_active(snapshot),
    }
}

/// The plan while the desktop pins it, and nothing once that puts it away.
fn plan(snapshot: &chat::Snapshot) -> Vec<api::PlanStep> {
    // One whose turn isn't known counts as the running turn's.
    if snapshot.pinned_plan(snapshot.turn_generation).is_none() {
        return Vec::new();
    }
    snapshot
        .plan
        .iter()
        .map(|step| api::PlanStep {
            text: step.text.clone(),
            status: match step.status {
                chat::PlanState::Pending => api::PlanStatus::Pending,
                chat::PlanState::Active => api::PlanStatus::Active,
                chat::PlanState::Done => api::PlanStatus::Done,
            },
        })
        .collect()
}

/// A conversation's failure as the phone says it. A phone can't sign in to an
/// account, so a rejected Claude or Codex login names where to, in place of
/// the provider's own instructions.
fn failure_text<'a>(
    provider: Provider,
    message: &'a str,
    restart: Option<&chat::Command>,
) -> Cow<'a, str> {
    if provider == Provider::Codex && chat::requires_sign_in(provider, message) {
        return Cow::Borrowed(
            "Codex sign-in is no longer valid. Sign in to the account on your computer to continue.",
        );
    }
    if provider == Provider::Claude
        && let Some(login) = ClaudeLogin::parse(message)
    {
        return Cow::Owned(claude_login_text(login));
    }
    if let Some(blocked) = blocked_text(provider, message) {
        return Cow::Owned(blocked);
    }
    let structured = restart.is_some()
        || message.starts_with(chat::failure::PROVIDER_EXITED)
        || message.starts_with(chat::failure::PROVIDER_OUT_OF_MEMORY);
    if structured && let Some(failure) = chat::failure::Failure::parse(provider, message) {
        if failure.kind == chat::failure::FailureKind::Authentication {
            return Cow::Owned(join_sentence(
                &failure.summary,
                "Sign in to the account on your computer to continue.",
            ));
        }
        // A bare exit without a stated stderr reason gets a short restart
        // explanation with the next action; exits that carry a specific cause
        // or stderr reason keep that reason so actionable detail is not lost.
        if failure.kind == chat::failure::FailureKind::Exited
            && failure.action.is_empty()
            && !failure.summary.contains(": ")
            && let Some(command) = restart
        {
            return Cow::Borrowed(bare_restart_failure(command));
        }
        return Cow::Owned(join_sentence(&failure.summary, failure.action));
    }
    if let Some(command) = restart
        && is_bare_exit_summary(provider, message)
    {
        return Cow::Borrowed(bare_restart_failure(command));
    }
    if provider == Provider::Codex {
        return Cow::Borrowed(codex_words(message));
    }
    Cow::Borrowed(chat::failure::reported_text(message))
}

fn bare_restart_failure(command: &chat::Command) -> &'static str {
    match command {
        chat::Command::Prompt { .. } | chat::Command::Slash { .. } => {
            "The agent couldn't start. Your message wasn't sent. Send it again to retry."
        }
        _ => "The agent couldn't start. Try again or open this chat on your computer.",
    }
}

fn is_bare_exit_summary(provider: Provider, message: &str) -> bool {
    let trimmed = message.trim();
    if trimmed == "The reopened conversation stopped as soon as it started" {
        return true;
    }
    let Some(rest) = trimmed.strip_prefix(provider.label()) else {
        return false;
    };
    !rest.contains(": ")
        && (rest.starts_with(" quit unexpectedly with code ")
            || matches!(
                rest,
                " was force-stopped" | " was stopped" | " crashed" | " stopped unexpectedly"
            ))
}

fn join_sentence(summary: &str, action: &str) -> String {
    let summary = summary.trim();
    let action = action.trim();
    if action.is_empty() {
        return summary.to_owned();
    }
    if summary.ends_with(['.', '!', '?', '\u{2026}']) {
        format!("{summary} {action}")
    } else {
        format!("{summary}. {action}")
    }
}

fn claude_login_text(login: ClaudeLogin) -> String {
    let action = match login {
        ClaudeLogin::Expired | ClaudeLogin::SignedOut | ClaudeLogin::Refused => {
            "Sign in to the account on your computer to continue."
        }
        ClaudeLogin::External => login.action(),
        ClaudeLogin::Unrenewed => "Try again, or open this chat on your computer.",
    };
    join_sentence(login.summary(), action)
}

fn indicates_failed_standing(provider: Provider, message: &str) -> bool {
    if let Some(failure) = chat::failure::Failure::parse(provider, message) {
        return !matches!(
            failure.kind,
            chat::failure::FailureKind::AccountLimit
                | chat::failure::FailureKind::Interrupted
                | chat::failure::FailureKind::CommandOutOfMemory
        );
    }
    message.starts_with(chat::failure::PROVIDER_EXITED)
        || message.starts_with(chat::failure::PROVIDER_OUT_OF_MEMORY)
        || message.starts_with("Cannot start ")
        || is_bare_exit_summary(provider, message)
}

/// What the phone says of a request the provider's service turned down, as the
/// desktop does: its words alone read as a lost connection. A reason it gives
/// follows.
fn blocked_text(provider: Provider, message: &str) -> Option<String> {
    chat::failure::Failure::parse(provider, message)
        .filter(|failure| failure.kind == chat::failure::FailureKind::Blocked)
        .map(|failure| match failure.reason {
            Some(reason) => format!("{}. {reason}", failure.summary),
            None => format!("{}.", failure.summary),
        })
}

/// What the phone says of an error a provider reported whose own words don't
/// say what happened, as the desktop does. The phone has no details to open,
/// so words nobody here knows follow. Claude Code writes its errors for its
/// reader.
fn named_failure(provider: Provider, words: &str) -> Option<String> {
    blocked_text(provider, words).or_else(|| {
        (provider != Provider::Claude && chat::failure::Failure::parse(provider, words).is_none())
            .then(|| {
                let said = format!("{} stopped with an error", provider.label());
                match chat::failure::reported_text(words).trim() {
                    "" => said,
                    words => format!("{said}: {words}"),
                }
            })
    })
}

/// A Codex failure in its own words, without the code its adapter may put
/// above them.
fn codex_words(message: &str) -> &str {
    chat::failure::codex_error_parts(message).map_or(message, |(_, words)| words)
}

/// The login `item` is Claude's own report of having refused.
fn refused_login(provider: Provider, item: &chat::Item) -> Option<ClaudeLogin> {
    (provider == Provider::Claude)
        .then(|| chat::failure::provider_error_text(provider, item))
        .flatten()
        .and_then(ClaudeLogin::parse)
}

/// The login the standing `error` refuses, when `item` reports that same
/// failure. The error carries a code the item's words lack, so it can know
/// which login that was where they don't.
fn login_of_error(
    provider: Provider,
    item: &chat::Item,
    error: Option<&str>,
) -> Option<ClaudeLogin> {
    if provider != Provider::Claude {
        return None;
    }
    let error = error?;
    let words = chat::failure::provider_error_text(provider, item)?;
    (words.trim() == chat::failure::reported_text(error).trim())
        .then(|| ClaudeLogin::parse(error))
        .flatten()
}

/// Has the notice `item` say that `login` was refused; whether it said
/// otherwise.
fn say_refused(item: &mut api::Item, login: ClaudeLogin) -> bool {
    let api::ItemBody::Delivery { body, .. } = &mut item.body else {
        return false;
    };
    let said = format!("{}.", login.summary());
    let changed = *body != said;
    *body = said;
    changed
}

/// A reopened chat can have a time to show without a finish we saw.
/// The bridge also presents a quietly parked agent or read-only saved
/// history as at rest even when its process has exited.
fn last_active(snapshot: &chat::Snapshot) -> Option<u64> {
    if snapshot.finished_at.is_some()
        || snapshot.compacting
        || snapshot.history_loading
        || snapshot.has_later
        || !snapshot.queued_messages.is_empty()
        || snapshot.send_now.is_some()
        || turn_outcome::reports_error(snapshot)
    {
        return None;
    }
    let parked = snapshot.exited && snapshot.provider_parked && snapshot.read_only_reason.is_none();
    let at_rest = if parked || snapshot.read_only_reason.is_some() {
        !snapshot.busy
            && !snapshot.waiting
            && snapshot.requests.is_empty()
            && !snapshot.is_working()
    } else {
        snapshot.ready && snapshot.has_finished()
    };
    at_rest
        .then(|| turn_outcome::last_active(&snapshot.items))
        .flatten()
}

/// How a settled conversation's last turn ended, `outcome` as kept since
/// it did, said as the desktop's closing stamp says it. Nothing while the
/// conversation is still at work or the turn's end is unknown.
fn finished(snapshot: &chat::Snapshot, outcome: TurnOutcome) -> Option<api::TurnEnd> {
    let at = snapshot.finished_at?;
    turn_outcome::settled(snapshot).then(|| api::TurnEnd {
        outcome: match outcome.with_error(turn_outcome::reports_error(snapshot)) {
            TurnOutcome::Finished => api::TurnOutcome::Finished,
            TurnOutcome::FinishedWithError => api::TurnOutcome::FinishedWithError,
            TurnOutcome::Stopped => api::TurnOutcome::Stopped,
            TurnOutcome::Failed => api::TurnOutcome::Failed,
            TurnOutcome::Unknown => api::TurnOutcome::Unknown,
        },
        at,
    })
}

fn controls(snapshot: &chat::Snapshot) -> api::Controls {
    let capabilities = &snapshot.capabilities;
    api::Controls {
        steer: capabilities.steer,
        queue: capabilities.queue,
        remove_queued: capabilities.queue_remove,
        send_queued_now: snapshot.send_now_askable(),
        compact: capabilities.compact,
    }
}

fn send_now(state: chat::SendNow) -> api::SendNow {
    match state {
        chat::SendNow::Requested => api::SendNow::Requested,
        chat::SendNow::Delivering => api::SendNow::Delivering,
        chat::SendNow::Stopped => api::SendNow::Stopped,
        chat::SendNow::Declined => api::SendNow::Declined,
    }
}

/// A provider with a fast mode that hasn't reported it yet has it off. A
/// reason is given only where the person can't turn it on: one that means
/// they have only to ask for it is no reason.
fn fast_mode(mode: Option<&chat::FastMode>) -> api::FastMode {
    let off = chat::FastMode::default();
    let mode = mode.unwrap_or(&off);
    api::FastMode {
        state: match mode.state {
            chat::FastModeState::Off => api::FastModeState::Off,
            chat::FastModeState::On => api::FastModeState::On,
            chat::FastModeState::Cooldown => api::FastModeState::Cooldown,
        },
        disabled_reason: (!mode.changeable())
            .then(|| mode.unavailable_reason())
            .flatten(),
    }
}

/// The permission mode to describe otherwise while something runs in another
/// than the one the state names, and how, where the person would notice. That is
/// the mode the running turn keeps, or the one chosen where none stands for what
/// runs.
fn mode_until_turn_ends(
    snapshot: &chat::Snapshot,
    provider: Provider,
) -> Option<(&str, Cow<'static, str>)> {
    let next = snapshot.next_permission_mode.as_deref()?;
    let now = snapshot.permission_mode.as_deref();
    let runs = snapshot.busy || snapshot.waiting_on_subagent_access();
    if !runs || now == Some(next) {
        return None;
    }
    let keeps =
        chat::permission_mode::turn_keeps(provider, now, next, snapshot.granted_access.as_ref())?;
    Some(match now {
        Some(now) if snapshot.granted_access.is_some() => (now, keeps.into()),
        Some(now) => (now, chat::permission_mode::UNTIL_TURN_ENDS.into()),
        None => (next, keeps.into()),
    })
}

/// What the conversation offers to switch to and run. A list the provider
/// doesn't let the person choose from is left empty.
pub fn catalog(snapshot: &chat::Snapshot, provider: Provider) -> api::Catalog {
    let capabilities = &snapshot.capabilities;
    let ends = mode_until_turn_ends(snapshot, provider);
    let in_use: Vec<_> = snapshot
        .selected_model
        .as_deref()
        .into_iter()
        .chain(snapshot.active_model.as_ref().map(|active| &*active.id))
        .collect();
    api::Catalog {
        models: if capabilities.model_selection {
            snapshot
                .models
                .iter()
                .filter(|model| !model.repeats(&snapshot.models, &in_use))
                .map(|model| api::ModelChoice {
                    id: model.id.clone(),
                    label: model.label.clone(),
                    // Each model's own levels: whether the current model
                    // has any says nothing of another's.
                    reasoning: model.reasoning.clone(),
                    default_reasoning: None,
                })
                .collect()
        } else {
            Vec::new()
        },
        permission_modes: capabilities
            .permission_modes
            .iter()
            .map(|mode| api::PermissionMode {
                id: mode.clone(),
                label: chat::permission_mode::label(provider, mode).into(),
                description: match &ends {
                    Some((told, how)) if told == mode => how.to_string(),
                    _ => chat::permission_mode::description(provider, mode).into(),
                },
            })
            .collect(),
        commands: commands(&snapshot.commands),
        skills: skills(&snapshot.skills),
    }
}

/// The provider's commands, in its order.
pub fn commands(commands: &[chat::SlashCommand]) -> Vec<api::SlashCommand> {
    commands
        .iter()
        .map(|command| api::SlashCommand {
            name: command.name.trim_start_matches('/').into(),
            description: command.description.clone(),
        })
        .collect()
}

pub fn skills(skills: &[chat::Skill]) -> Vec<api::Skill> {
    skills
        .iter()
        .map(|skill| api::Skill {
            name: skill.name.clone(),
            description: skill.description.clone(),
            invocation: skill.invocation.clone(),
        })
        .collect()
}

fn request_kind(kind: chat::RequestKind) -> api::RequestKind {
    match kind {
        // The mobile app answers a plan by its actions, as an approval.
        chat::RequestKind::Approval | chat::RequestKind::Plan => api::RequestKind::Approval,
        chat::RequestKind::Question => api::RequestKind::Question,
        chat::RequestKind::Consent => api::RequestKind::Consent,
    }
}

/// What an approval asks, taken apart. The patch stays in the description,
/// the one place a phone reads it from.
fn request_parts(request: &chat::Request) -> Option<api::RequestParts> {
    let subject = request.subject.as_deref()?;
    let plain = |text: &String| spelled_out(text).into_owned();
    let unshown = if subject.is_whole() || !subject.unshown.is_empty() {
        plain(&subject.unshown)
    } else {
        "Part of this change can\u{2019}t be shown here. See it on the computer before you allow it."
            .into()
    };
    Some(api::RequestParts {
        heading: plain(&subject.heading),
        reason: plain(&subject.reason),
        literal: plain(&subject.literal),
        files: subject
            .changes
            .iter()
            .map(|change| plain(&change.path))
            .collect(),
        notes: subject.notes.iter().map(plain).collect(),
        details: subject
            .details
            .iter()
            .map(|detail| api::RequestDetail {
                label: plain(&detail.label),
                value: plain(&detail.value),
            })
            .collect(),
        unshown,
        allows: subject.allows.clone(),
        main: request.main_answer().map(|action| action.id.clone()),
        refuses: subject.refuses.clone(),
    })
}

fn request(request: &chat::Request) -> api::PendingRequest {
    api::PendingRequest {
        id: request.id.clone(),
        kind: request_kind(request.kind),
        // What is being allowed holds nothing the person can't see.
        title: spelled_out(&request.title).into_owned(),
        description: spelled_out(&request.description).into_owned(),
        // A note to the agent rides on the action it goes with, not as a field
        // to fill in beside the answer.
        fields: request
            .fields
            .iter()
            .filter(|field| field.id != chat::DENIAL_NOTE)
            .map(|field| api::RequestField {
                id: field.id.clone(),
                label: field.label.clone(),
                description: field.description.clone(),
                choices: field.choices.iter().map(choice).collect(),
                multiple: field.multiple,
                secret: field.secret,
                initial: field.initial.clone(),
                choices_only: field.choices_only,
            })
            .collect(),
        actions: answers(request),
        parts: request_parts(request),
    }
}

fn request_summary(request: &chat::RequestSummary) -> api::RequestSummary {
    api::RequestSummary {
        kind: request_kind(request.kind),
        summary: request.summary.clone(),
        id: request.id.clone(),
        token: request.token.clone(),
        quick: request
            .quick
            .iter()
            .map(|quick| api::QuickAnswer {
                label: quick.label.clone(),
                action: quick.action.clone(),
                answers: quick
                    .answers
                    .iter()
                    .map(|answer| api::FieldAnswer {
                        field: answer.field.clone(),
                        values: answer.values.clone(),
                    })
                    .collect(),
                declines: quick.declines,
            })
            .collect(),
    }
}

fn choice(choice: &chat::Choice) -> api::Choice {
    api::Choice {
        id: choice.id.clone(),
        label: choice.label.clone(),
        description: choice.description.clone(),
        note: false,
    }
}

/// A request's answers as the phone app reads them.
fn answers(request: &chat::Request) -> Vec<api::Choice> {
    let mut answers: Vec<_> = request
        .actions
        .iter()
        .map(|action| {
            let (label, description) = action_words(action);
            api::Choice {
                note: action.id == chat::DENY && request.takes_denial_note(),
                label: spelled_out(&label).into_owned(),
                description: spelled_out(&description).into_owned(),
                ..choice(action)
            }
        })
        .collect();
    // Two rules may both be named by their descriptions alone.
    for index in 1..answers.len() {
        let label = &answers[index].label;
        if label == ALLOW_AND_REMEMBER && answers[..index].iter().any(|one| one.label == *label) {
            let numbered = (2..)
                .map(|number| format!("{label} ({number})"))
                .find(|label| answers.iter().all(|one| one.label != *label));
            answers[index].label = numbered.unwrap_or_default();
        }
    }
    answers
}

/// How the label starts, on the phone, of an answer that allows for good.
const ALLOW_AND_REMEMBER: &str = "Allow and remember";

/// The words by which the phone app tells that an answer refuses, wherever
/// its label has them.
const REFUSALS: [&str; 5] = ["DENY", "DECLINE", "REJECT", "CANCEL", "ABORT"];

/// The words by which it tells that an answer lasts, of one with none of
/// [`REFUSALS`].
const LASTING: [&str; 4] = ["SESSION", "ALWAYS", "EVERY", "REMEMBER"];

/// An answer's label and description as the phone app reads them. It tells
/// what an answer grants by the label's words, those it was released with,
/// and shows no terms under a plan's main answer, so what approving allows
/// goes in the label. A rule that holds a word for refusing is named by the
/// description alone, which the phone shows with every answer that allows
/// more than its request.
fn action_words(action: &chat::Choice) -> (String, Cow<'_, str>) {
    let description = Cow::Borrowed(action.description.as_str());
    if action.label == "Approve"
        && let Some(mode) = chat::plan_approval_mode(&action.id)
    {
        let label = match mode {
            "bypassPermissions" => "Approve and bypass permissions",
            "auto" => "Approve and use auto mode",
            "acceptEdits" => "Approve and accept edits automatically",
            _ => "Approve and ask before edits",
        };
        return (label.into(), description);
    }
    if let Some(rule) = action.label.strip_prefix(chat::DENY_AND_REMEMBER) {
        return (format!("Deny and remember{rule}"), description);
    }
    if let Some(rule) = action.label.strip_prefix(chat::ALLOW_AND_REMEMBER) {
        let upper = rule.to_uppercase();
        if !REFUSALS.iter().any(|word| upper.contains(word)) {
            return (format!("{ALLOW_AND_REMEMBER}{rule}"), description);
        }
        let description = if names(&action.description, rule) {
            description
        } else {
            format!("{}. {}", action.label, action.description)
                .trim_end()
                .to_owned()
                .into()
        };
        return (ALLOW_AND_REMEMBER.into(), description);
    }
    // Codex numbers answers it would otherwise word alike.
    let (label, number) = match action.label.rsplit_once(" (") {
        Some((label, _)) if label.ends_with(chat::FOR_THIS_CHAT) => {
            (label, &action.label[label.len()..])
        }
        _ => (action.label.as_str(), ""),
    };
    if label.ends_with(chat::FOR_THIS_CHAT) {
        return (format!("{label} session{number}"), description);
    }
    // An answer without such a word reads as one for this request alone.
    let upper = action.label.to_uppercase();
    let says = |words: &[&str]| words.iter().any(|word| upper.contains(word));
    let label = if says(&REFUSALS) || says(&LASTING) {
        action.label.clone()
    } else if action
        .description
        .starts_with(chat::ACP_LASTING_DESCRIPTION)
    {
        format!("{} (remembered)", action.label)
    } else if chat::decides_with_terms(action)
        || action.description == chat::subject::UNKNOWN_ANSWER
    {
        format!("{} (may be remembered)", action.label)
    } else {
        action.label.clone()
    };
    (label, description)
}

/// Whether `description` names the rule a label ends with, which may be
/// quoted, be numbered, and have a part left out where it is long.
fn names(description: &str, rule: &str) -> bool {
    let rule = match rule.rsplit_once(" (") {
        Some((rule, number))
            if number
                .strip_suffix(')')
                .is_some_and(|number| number.parse::<usize>().is_ok()) =>
        {
            rule
        }
        _ => rule,
    };
    let rule = rule
        .trim()
        .trim_start_matches('\u{201c}')
        .trim_end_matches('\u{201d}');
    rule.split('\u{2026}')
        .all(|part| description.contains(part))
}

fn tool_status(status: chat::ToolStatus) -> api::ToolStatus {
    match status {
        chat::ToolStatus::Running => api::ToolStatus::Running,
        chat::ToolStatus::Succeeded => api::ToolStatus::Succeeded,
        chat::ToolStatus::Failed => api::ToolStatus::Failed,
        chat::ToolStatus::Denied => api::ToolStatus::Denied,
        chat::ToolStatus::Stopped => api::ToolStatus::Stopped,
        chat::ToolStatus::Waiting => api::ToolStatus::Waiting,
        chat::ToolStatus::Ended => api::ToolStatus::Ended,
    }
}

/// Where a conversation's steps are named from: the directory it runs in,
/// which its rows name paths relative to, and this computer's home.
#[derive(Debug, Clone)]
pub struct Place {
    pub directory: PathBuf,
    pub home: Option<PathBuf>,
}

impl Place {
    /// A conversation running in `directory` on this computer.
    pub fn local(directory: PathBuf) -> Self {
        Self {
            directory,
            home: step_title::local_home().map(Path::to_path_buf),
        }
    }
}

pub fn item(item: &chat::Item, place: &Place) -> api::Item {
    let body = match &item.content {
        chat::ItemContent::Text {
            text,
            thinking,
            phase,
        } => api::ItemBody::Text {
            text: text.clone(),
            thinking: *thinking,
            commentary: match phase {
                chat::Phase::Final | chat::Phase::Steer => false,
                chat::Phase::Commentary => true,
            },
        },
        chat::ItemContent::Command {
            label,
            command,
            working_directory: _,
            action,
            status,
            exit_code,
            duration_ms,
            output,
        } => {
            let (output, clipped) = tail(output, OUTPUT_TAIL_BYTES);
            api::ItemBody::Command {
                label: label.clone(),
                command: command.clone(),
                action: match action {
                    chat::CommandAction::Run => api::CommandAction::Run,
                    chat::CommandAction::Read => api::CommandAction::Read,
                    chat::CommandAction::Search => api::CommandAction::Search,
                    chat::CommandAction::List => api::CommandAction::List,
                },
                status: tool_status(*status),
                exit_code: *exit_code,
                duration_ms: *duration_ms,
                output: output.into(),
                clipped,
            }
        }
        chat::ItemContent::Changes { changes, status } => api::ItemBody::Changes {
            files: changes
                .iter()
                .map(|change| file_change(change, &place.directory))
                .collect(),
            status: tool_status(*status),
        },
        chat::ItemContent::WebSearch { query, results } => api::ItemBody::WebSearch {
            query: query.clone(),
            results: results
                .iter()
                .map(|result| api::SearchResult {
                    title: result.title.clone(),
                    url: result.url.clone(),
                })
                .collect(),
        },
        chat::ItemContent::Tool {
            name,
            input,
            output,
            status,
        } => {
            let (input, input_clipped) = head(input, INPUT_HEAD_BYTES);
            let (output, output_clipped) = tail(output, OUTPUT_TAIL_BYTES);
            api::ItemBody::Tool {
                name: name.clone(),
                input: input.into(),
                output: output.into(),
                clipped: input_clipped || output_clipped,
                output_clipped,
                status: tool_status(*status),
            }
        }
        chat::ItemContent::Image {
            description,
            reference,
            ..
        } => api::ItemBody::Image {
            description: description.clone(),
            available: reference.is_some(),
        },
        chat::ItemContent::Delivery {
            kind,
            from,
            sender,
            summary,
            body,
        } => {
            let (body, clipped) = head(body, DELIVERY_HEAD_BYTES);
            api::ItemBody::Delivery {
                delivery: match kind {
                    chat::DeliveryKind::Report => api::DeliveryKind::Report,
                    chat::DeliveryKind::Message => api::DeliveryKind::Message,
                    chat::DeliveryKind::Notice => api::DeliveryKind::Notice,
                },
                from: from.clone(),
                sender: sender.clone(),
                summary: summary.clone(),
                body: body.into(),
                clipped,
            }
        }
    };
    api::Item {
        id: item.id.clone(),
        role: match item.role {
            chat::Role::User => api::Role::User,
            chat::Role::Assistant => api::Role::Assistant,
            chat::Role::System => api::Role::System,
        },
        body,
        started_at: item.started_at,
        at: item.at,
        step: step(&item.content, place),
        pictures: Vec::new(),
    }
}

/// Tells the phone of the pictures an item shows, and whether the one an image
/// item is can be read. An image of which nothing is told stays as it was: one
/// the computer stored can be read by a phone that is shown no files.
fn show_pictures(item: &mut api::Item, pictures: Vec<api::Picture>) {
    if let api::ItemBody::Image { available, .. } = &mut item.body
        && !pictures.is_empty()
    {
        *available = pictures.iter().any(|picture| picture.unavailable.is_none());
    }
    item.pictures = pictures;
}

/// What a step's row on the desktop says it did, and what it counts as in
/// its group's summary. A tool call is titled from its whole input, not
/// the start the phone is sent.
fn step(content: &chat::ItemContent, place: &Place) -> Option<api::StepTitle> {
    let title = match content {
        chat::ItemContent::Tool {
            name,
            input,
            status,
            ..
        } => Some(Title::of(name, input, *status)),
        _ => None,
    };
    let reading: Option<Reading> = match content {
        chat::ItemContent::Command {
            action: chat::CommandAction::Run,
            command,
            ..
        } => Some(command_reading::read(command)),
        _ => None,
    };
    let (tally, count) = step_title::tally(content, reading.as_ref())?;
    let row = step_title::step_row(
        content,
        title.as_ref(),
        reading.as_ref(),
        &place.directory,
        place.home.as_deref(),
    );
    Some(api::StepTitle {
        verb: row.verb.into(),
        // Bounded as the desktop bounds a summary: a command or query's
        // first line, at most `SUMMARY_LIMIT` characters.
        label: step_title::headline(row.label),
        path: row.path,
        tally: match tally {
            Tally::Edit => api::StepTally::Edit,
            Tally::Preparing => api::StepTally::Preparing,
            Tally::Run => api::StepTally::Run,
            Tally::Read => api::StepTally::Read,
            Tally::Search => api::StepTally::Search,
            Tally::List => api::StepTally::List,
            Tally::Web => api::StepTally::Web,
            Tally::Tool => api::StepTally::Tool,
            Tally::Skill => api::StepTally::Skill,
            Tally::Context => api::StepTally::Context,
            Tally::Image => api::StepTally::Image,
        },
        // A finished edit that named no files still counts as one.
        count: count.max(1) as u64,
    })
}

/// `change` as the phone is sent it, its paths named as the desktop keys
/// them: relative to `directory`, the conversation's folder, where they lie
/// within it, so one file named both ways is counted once.
fn file_change(change: &chat::FileChange, directory: &Path) -> api::FileChange {
    let read = edit_preview::Preview::read(&change.diff);
    // Counted as the desktop counts them where the hunks add up, and
    // otherwise line by line.
    let (added_lines, removed_lines) = read.counts.unwrap_or_else(|| {
        let (mut added, mut removed) = (0, 0);
        for line in change.diff.lines() {
            if line.starts_with("+++") || line.starts_with("---") {
                continue;
            }
            if line.starts_with('+') {
                added += 1;
            } else if line.starts_with('-') {
                removed += 1;
            }
        }
        (added, removed)
    });
    let (change_kind, from) = match &change.kind {
        chat::ChangeKind::Added => (api::ChangeKind::Added, None),
        chat::ChangeKind::Deleted => (api::ChangeKind::Deleted, None),
        chat::ChangeKind::Updated => (api::ChangeKind::Updated, None),
        chat::ChangeKind::Renamed { from } => (
            api::ChangeKind::Renamed,
            Some(step_title::edited_file(from, directory).into_owned()),
        ),
    };
    api::FileChange {
        path: step_title::edited_file(&change.path, directory).into_owned(),
        change: change_kind,
        from,
        added_lines,
        removed_lines,
        preview: preview(read.lines),
    }
}

/// `lines`, the first a patch changes, as the desktop's edit card shows them.
fn preview(mut lines: Vec<edit_preview::Line>) -> Vec<String> {
    edit_preview::dedent(&mut lines);
    let mut shown = Vec::with_capacity(lines.len() * 2);
    for line in &lines {
        // A hunk after the first lies elsewhere in the file.
        if line.opens && !shown.is_empty() {
            shown.push(String::new());
        }
        let marker = if line.added { '+' } else { '-' };
        shown.push(format!("{marker}{}", line.text));
    }
    shown
}

/// The last `limit` bytes of `text`, cut at a character boundary.
fn tail(text: &str, limit: usize) -> (&str, bool) {
    if text.len() <= limit {
        return (text, false);
    }
    let mut start = text.len() - limit;
    while !text.is_char_boundary(start) {
        start += 1;
    }
    (&text[start..], true)
}

/// The first `limit` bytes of `text`, cut at a character boundary.
fn head(text: &str, limit: usize) -> (&str, bool) {
    if text.len() <= limit {
        return (text, false);
    }
    let mut end = limit;
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    (&text[..end], true)
}

/// Unacknowledged notices, newest first.
pub fn notices(snapshot: &notifications::Snapshot) -> Vec<api::Notice> {
    snapshot
        .notices
        .iter()
        .filter(|notice| !notice.acknowledged)
        .map(notice)
        .collect()
}

fn notice(notice: &notifications::Notice) -> api::Notice {
    use notifications::Kind;
    let event = &notice.event;
    let content = event.content.as_ref();
    let nonempty = |text: &str| (!text.is_empty()).then(|| text.to_owned());
    api::Notice {
        id: notice.id.to_string(),
        asks: notice.asks(),
        kind: match event.evidence.kind {
            Kind::Succeeded => api::NoticeKind::Succeeded,
            Kind::Failed => api::NoticeKind::Failed,
            Kind::Cancelled => api::NoticeKind::Cancelled,
            Kind::Waiting => api::NoticeKind::Waiting,
            Kind::ReviewRequested => api::NoticeKind::ReviewRequested,
            Kind::Interrupted => api::NoticeKind::Interrupted,
            Kind::MessageReceived => api::NoticeKind::MessageReceived,
            Kind::AutomationPaused => api::NoticeKind::AutomationPaused,
            Kind::AutomationBlocked => api::NoticeKind::AutomationBlocked,
            Kind::NotResumed => api::NoticeKind::NotResumed,
            Kind::MergedWorktree => api::NoticeKind::MergedWorktree,
        },
        title: event.evidence.label().into(),
        session: match &event.target {
            notifications::Target::Session(id) => Some(id.to_string()),
            notifications::Target::PullRequest(_)
            | notifications::Target::AgentRun(_)
            | notifications::Target::SessionInbox(_)
            | notifications::Target::Automation { .. }
            | notifications::Target::MergedWorktree(_) => {
                event.source_session.map(|id| id.to_string())
            }
        },
        conversation: content.and_then(|content| nonempty(&content.conversation)),
        preview: content
            .and_then(|content| nonempty(&content.preview))
            .map(|preview| {
                if event.evidence.is_saved_request() {
                    decided_on_the_computer(&preview)
                } else {
                    preview
                }
            }),
        request: content
            .and_then(|content| content.request)
            .map(|request| match request {
                // The mobile API sends a plan as the approval it is, as it
                // does the request.
                notifications::RequestType::Approval | notifications::RequestType::Plan => {
                    api::RequestKind::Approval
                }
                notifications::RequestType::Question => api::RequestKind::Question,
                notifications::RequestType::Consent => api::RequestKind::Consent,
            }),
        provider: event.provider.map(|provider| provider_id(provider).into()),
    }
}

/// The row that stands for the messages after those shown. An app that offers
/// a way back to them itself shows that in its place.
const NEWER_MESSAGES: &str = "cagents:newer-messages";

fn newer_messages(snapshot: &chat::Snapshot) -> chat::Item {
    let over = (snapshot.exited && !resumable(snapshot)) || snapshot.read_only_reason.is_some();
    let text = if over {
        "Newer messages aren't shown here."
    } else {
        "Newer messages aren't shown here. Send a message to go back to them."
    };
    system_message(NEWER_MESSAGES, text.into())
}

fn system_message(id: &str, text: String) -> chat::Item {
    chat::Item {
        started_at: None,
        id: id.into(),
        role: chat::Role::System,
        content: chat::ItemContent::Text {
            text,
            thinking: false,
            phase: Default::default(),
        },
        at: None,
    }
}

/// One notice where the phone resumed the chat, before its next message.
#[derive(Debug)]
struct ResumeNote {
    anchor: ResumeAnchor,
    row: Arc<chat::Item>,
}

#[derive(Debug)]
enum ResumeAnchor {
    Latest,
    First,
    After(String),
}

impl ResumeNote {
    /// If the phone was reading older messages, place the notice when
    /// sending takes it back to the latest messages.
    fn position(&mut self, snapshot: &chat::Snapshot) -> Option<usize> {
        if matches!(self.anchor, ResumeAnchor::Latest) {
            if snapshot.has_later {
                return None;
            }
            self.anchor = match snapshot.items.last() {
                Some(item) => ResumeAnchor::After(item.id.clone()),
                None => ResumeAnchor::First,
            };
        }
        match &self.anchor {
            ResumeAnchor::After(id) => snapshot
                .items
                .iter()
                .position(|item| &item.id == id)
                .map(|at| at + 1),
            ResumeAnchor::First if !snapshot.has_earlier => Some(0),
            _ => None,
        }
    }
}

/// What a phone holds of one conversation, so that each publication becomes
/// the smallest update that brings it up to date.
#[derive(Debug)]
pub struct Mirror {
    /// Names the conversation's permission modes.
    pub(super) provider: Provider,
    /// A failed start leaves its reason beside the unsent draft, with whether
    /// the header should show Failed (usage-limit exits keep limit status).
    resume_failure: Option<(String, bool)>,
    resume_note: Option<ResumeNote>,
    /// Where its steps name their paths from.
    place: Place,
    /// The files its pictures are.
    pictures: Known,
    /// When the last turn ended and how, as kept since it did: the
    /// provider's later account of that turn may move an ordinary finish,
    /// and nothing else does.
    ended: Option<(u64, TurnOutcome)>,
    state: Option<api::ConversationState>,
    /// What the phone's catalog was made from, compared on each update
    /// rather than the catalog, which would be rebuilt for every streamed
    /// word.
    catalog: Option<CatalogSource>,
    order: Vec<String>,
    /// Each item as the phone holds it, with the daemon's item it was
    /// translated from: a publication shares the items it did not change,
    /// so those are not translated again.
    items: HashMap<String, (Arc<chat::Item>, api::Item)>,
}

impl Mirror {
    /// `files` is whether the phone may see the files its pictures are.
    pub fn new(provider: Provider, place: Place, files: bool) -> Self {
        Self {
            provider,
            place,
            pictures: Known::new(files),
            resume_failure: None,
            resume_note: None,
            ended: None,
            state: None,
            catalog: None,
            order: Vec::new(),
            items: HashMap::new(),
        }
    }

    pub(super) fn restart_refused(&mut self, command: &chat::Command, error: &mut api::Error) {
        let failed = !matches!(
            chat::failure::Failure::parse(self.provider, &error.message),
            Some(failure) if failure.kind == chat::failure::FailureKind::AccountLimit
        );
        error.message = failure_text(self.provider, &error.message, Some(command)).into_owned();
        self.resume_failure = Some((error.message.clone(), failed));
    }

    pub(super) fn resumed(&mut self, note: Option<String>) {
        self.resume_note = note.map(|text| ResumeNote {
            anchor: ResumeAnchor::Latest,
            row: Arc::new(system_message("cagents:resume-note", text)),
        });
    }

    /// The update that takes the phone from what it holds to `snapshot`.
    /// `reset` sends everything, as the first update of a watch must.
    /// `None` when nothing the phone shows changed.
    pub fn update(
        &mut self,
        session: &str,
        snapshot: &chat::Snapshot,
        reset: bool,
    ) -> Option<api::ConversationUpdate> {
        let mut state = conversation_state(snapshot);
        let error = snapshot.error.as_deref();
        // A change notification can reattach to the same stopped or parked
        // agent. Only a running snapshot tells us the restart took effect.
        let resumable = resumable(snapshot);
        if !resumable {
            self.resume_failure = None;
        }
        if let Some((message, failed)) = &self.resume_failure {
            state.error = Some(message.clone());
            state.last_active = None;
            if *failed {
                state.standing = Some(api::Standing::Failed);
            }
        } else if let Some(message) = error {
            // The daemon's word on the permission mode stands below whatever
            // failed, and is kept there.
            let reported = chat::failure::without_mode_notice(message).unwrap_or(message);
            let mode_notice = &message[reported.len()..];
            // The provider's own error, where the conversation has it as one:
            // cagents' reports of anything else name what they are about.
            let words = chat::failure::reported_text(reported).trim();
            let provider_said = snapshot.items.iter().rev().any(|item| {
                chat::failure::provider_error_text(self.provider, item)
                    .is_some_and(|said| chat::failure::reported_text(said).trim() == words)
            });
            let said = provider_said
                .then(|| named_failure(self.provider, reported))
                .flatten()
                .map_or_else(|| failure_text(self.provider, reported, None), Cow::Owned);
            state.error = Some(format!("{said}{mode_notice}"));
            if resumable
                && !snapshot.provider_parked
                && indicates_failed_standing(self.provider, reported)
            {
                state.standing = Some(api::Standing::Failed);
            }
        }
        let held_end = self.ended;
        self.ended = snapshot.finished_at.map(|at| match self.ended {
            Some((held, outcome)) if held == at => (at, outcome.since(snapshot)),
            _ => (at, TurnOutcome::of(snapshot)),
        });
        state.finished = self
            .ended
            .and_then(|(_, outcome)| finished(snapshot, outcome));
        // Pictures are files, which change without their item: each is looked
        // at again as the phone starts following and as a turn ends.
        let look_again = reset || self.ended != held_end;
        let catalog_changed = reset
            || !self
                .catalog
                .as_ref()
                .is_some_and(|held| held.made(snapshot, self.provider));
        let newer = snapshot
            .has_later
            .then(|| Arc::new(newer_messages(snapshot)));
        // Keep the notice at the handoff, without writing it to the shared
        // transcript or repeating it on every subsequent publication.
        let (at, note) = self
            .resume_note
            .as_mut()
            .and_then(|note| Some((note.position(snapshot)?, Some(&note.row))))
            .unwrap_or((0, None));
        let (before, after) = snapshot.items.split_at(at);
        let shown = || before.iter().chain(note).chain(after).chain(&newer);
        let order: Vec<String> = shown().map(|item| item.id.clone()).collect();
        let mut items = Vec::new();
        let mut appends = Vec::new();
        let mut next = HashMap::with_capacity(snapshot.items.len());
        for source in shown() {
            let held = self.items.remove(&source.id);
            if let Some((held_source, held)) = &held
                && Arc::ptr_eq(held_source, source)
            {
                let mut current = held.clone();
                let mut changed = false;
                if look_again && !held.pictures.is_empty() {
                    let pictures = self.pictures.of(source, &self.place.directory);
                    changed = pictures != held.pictures;
                    show_pictures(&mut current, pictures);
                }
                // The error can arrive after the item that reports it.
                if let Some(login) = login_of_error(self.provider, source, error) {
                    changed |= say_refused(&mut current, login);
                }
                if reset || changed {
                    items.push(current.clone());
                }
                next.insert(source.id.clone(), (source.clone(), current));
                continue;
            }
            let mut current = item(source, &self.place);
            let known: &[api::Picture] = match &held {
                Some((_, held)) if !look_again => &held.pictures[..],
                _ => &[],
            };
            let pictures = self.pictures.with(source, &self.place.directory, known);
            show_pictures(&mut current, pictures);
            if let Some(login) = login_of_error(self.provider, source, error)
                .or_else(|| refused_login(self.provider, source))
            {
                say_refused(&mut current, login);
            }
            if self.provider == Provider::Codex
                && chat::failure::provider_error_text(Provider::Codex, source).is_some()
                && let api::ItemBody::Delivery { body, .. } = &mut current.body
            {
                let words = codex_words(body);
                if words.len() < body.len() {
                    *body = words.to_owned();
                }
            }
            if let Some(named) = chat::failure::provider_error_text(self.provider, source)
                .and_then(|words| named_failure(self.provider, words))
                && let api::ItemBody::Delivery { body, .. } = &mut current.body
            {
                *body = named;
            }
            match held {
                Some((_, held)) if !reset => {
                    if held != current {
                        match appended(&held, &current) {
                            Some(append) => appends.push(append),
                            None => items.push(current.clone()),
                        }
                    }
                }
                _ => items.push(current.clone()),
            }
            next.insert(source.id.clone(), (source.clone(), current));
        }
        let order_changed = reset || order != self.order;
        self.items = next;
        if !order_changed
            && !catalog_changed
            && items.is_empty()
            && appends.is_empty()
            && self.state.as_ref() == Some(&state)
        {
            return None;
        }
        if catalog_changed {
            self.catalog = Some(CatalogSource::of(snapshot, self.provider));
        }
        if order_changed {
            self.order = order.clone();
        }
        self.state = Some(state.clone());
        Some(api::ConversationUpdate {
            session: session.into(),
            reset,
            read_checkpoint: None,
            state,
            order: order_changed.then_some(order),
            items,
            appends,
            catalog: catalog_changed.then(|| catalog(snapshot, self.provider)),
        })
    }
}

/// The parts of a snapshot [`catalog`] reads.
#[derive(Debug)]
struct CatalogSource {
    model_selection: bool,
    models: Vec<chat::Model>,
    permission_modes: Vec<String>,
    mode_until_turn_ends: Option<(String, Cow<'static, str>)>,
    commands: Vec<chat::SlashCommand>,
    skills: Vec<chat::Skill>,
}

impl CatalogSource {
    fn of(snapshot: &chat::Snapshot, provider: Provider) -> Self {
        Self {
            model_selection: snapshot.capabilities.model_selection,
            models: snapshot.models.clone(),
            permission_modes: snapshot.capabilities.permission_modes.clone(),
            mode_until_turn_ends: mode_until_turn_ends(snapshot, provider)
                .map(|(mode, how)| (mode.to_owned(), how)),
            commands: snapshot.commands.clone(),
            skills: snapshot.skills.clone(),
        }
    }

    /// Whether `snapshot` makes the catalog this was taken for.
    fn made(&self, snapshot: &chat::Snapshot, provider: Provider) -> bool {
        self.model_selection == snapshot.capabilities.model_selection
            && self.models == snapshot.models
            && self.permission_modes == snapshot.capabilities.permission_modes
            && self
                .mode_until_turn_ends
                .as_ref()
                .map(|(mode, how)| (mode.as_str(), how.clone()))
                == mode_until_turn_ends(snapshot, provider)
            && self.commands == snapshot.commands
            && self.skills == snapshot.skills
    }
}

/// `current` as text appended to `held`, when that is all that changed
/// besides its time.
fn appended(held: &api::Item, current: &api::Item) -> Option<api::TextAppend> {
    let (
        api::ItemBody::Text {
            text: held_text,
            thinking: held_thinking,
            commentary: held_commentary,
        },
        api::ItemBody::Text {
            text,
            thinking,
            commentary,
        },
    ) = (&held.body, &current.body)
    else {
        return None;
    };
    let suffix = text.strip_prefix(held_text.as_str())?;
    (held.role == current.role
        && held.started_at == current.started_at
        && held.pictures == current.pictures
        && held_thinking == thinking
        && held_commentary == commentary)
        .then(|| api::TextAppend {
            id: current.id.clone(),
            offset: held_text.encode_utf16().count() as u64,
            text: suffix.into(),
            at: current.at,
        })
}

#[cfg(test)]
#[path = "translate_tests.rs"]
mod tests;
