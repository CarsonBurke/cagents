//! Starting a Codex conversation again after the server cagents ran for it
//! ended by itself, by a crash, a kill or a clean exit.
//!
//! Its record stays, finished, and attaching to it only shows it again. The
//! record is the authority to start one successor in its place: publication
//! turns it into the conversation's running record, which a repeated request
//! attaches to.

use super::{
    DirectResume, Handle, HostState, ParkedSettings, ProtocolError, ResumeExecution, Session,
    SharedHost, chat, direct_resume_source_matches, retryable_unavailable,
};
use crate::agent::Provider;
use std::{
    thread,
    time::{Duration, Instant},
};

/// How long a reopened conversation has to take back its settings and say what
/// waits in its queue. With `OPENING_SAVED` it stays within the time a window
/// waits for its answer.
const SETTLE: Duration = Duration::from_secs(10);

pub(super) fn candidate(state: &HostState, source: &Session) -> Option<DirectResume> {
    let record = state.chats.get(&source.id)?;
    let handle = record.handle();
    let current = record.current_session();
    if source.launch.provider != Provider::Codex
        || !source.owns_codex_listener()
        || source.launch.session_id.is_none()
        || source.proof.as_ref() != Some(state.proof())
        || !direct_resume_source_matches(&current, source)
        || source.terminal.is_some()
        || record.paired_terminal.is_some()
        || record.returning_terminal()
        // One the daemon closed, as an account switch does, may go on elsewhere.
        || !handle.ended_by_itself()
        || handle.provider_parked()
        || handle.is_read_only_history()
        || handle.is_close_only()
        || handle.actor_identity().is_some()
        // Its server's end is not confirmed yet, so it may still be writing.
        || current.native_continuity.retains_provider()
        || exit_pending(&handle)
        || handle.launch_account_scope().is_err()
    {
        return None;
    }
    // One that ended before it opened the thread has confirmed none.
    if let Some(confirmed) = handle.confirmed_session_id()
        && source.launch.session_id.as_deref() != Some(&confirmed)
    {
        return None;
    }
    Some(DirectResume {
        source: source.clone(),
        execution: ResumeExecution::Stopped(record.execution_instance()),
        permission_mode: None,
        login_refusal: false,
        parked_settings: None,
        stopped_codex: true,
        pane: None,
    })
}

#[cfg(target_os = "linux")]
fn exit_pending(handle: &Handle) -> bool {
    handle.native_exit_pending()
}

#[cfg(not(target_os = "linux"))]
fn exit_pending(_: &Handle) -> bool {
    false
}

/// Gives `successor` the settings `original` ended with, and waits for its
/// queue. Codex keeps the messages that wait in it, and a window told of none
/// would put them back in the composer, to be sent a second time.
pub(super) fn restore(
    host: &SharedHost,
    original: &Handle,
    successor: &Handle,
) -> Result<(), ProtocolError> {
    if original.confirmed_session_id().is_none() {
        // It ended before it opened the thread, so it had none of its own.
        return Ok(());
    }
    let kept = original.snapshot(None).ok_or_else(|| {
        retryable_unavailable("The stopped Codex conversation could not be read. Try again.")
    })?;
    let deadline = Instant::now() + SETTLE;
    let mut asked = Vec::new();
    loop {
        if crate::daemon::termination_requested()
            || host
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .shutting_down()
        {
            return Err(retryable_unavailable(
                "Reopening the conversation was cancelled",
            ));
        }
        let shown = successor
            .snapshot(None)
            .filter(|shown| !shown.exited && !successor.is_completed())
            .ok_or_else(|| {
                retryable_unavailable(successor.failure().unwrap_or_else(|| {
                    "Codex stopped again before the conversation reopened".into()
                }))
            })?;
        let waiting = match owed(&kept, &shown) {
            Some((setting, command)) => {
                if let Some(command) = command.filter(|command| !asked.contains(command)) {
                    successor
                        .try_command(command.clone())
                        .map_err(retryable_unavailable)?;
                    asked.push(command);
                }
                setting
            }
            None if !kept.queued_messages.is_empty() && !successor.queue_listed() => {
                "waiting messages"
            }
            None => break,
        };
        if Instant::now() >= deadline {
            return Err(retryable_unavailable(format!(
                "Codex did not confirm the conversation's {waiting}. Try again."
            )));
        }
        thread::sleep(Duration::from_millis(20));
    }
    require_same_permissions(original, successor, kept.permission_mode.as_deref())
}

/// The first setting `shown` lacks of `kept`, and the command that gives it
/// once Codex can take that. Permissions come first, before anything else can
/// run under others. A model may not support fast mode, so that is turned off
/// before the model changes and on after.
fn owed(
    kept: &chat::Snapshot,
    shown: &chat::Snapshot,
) -> Option<(&'static str, Option<chat::Command>)> {
    if kept.permission_mode != shown.permission_mode {
        return Some((
            "permissions",
            kept.permission_mode
                .clone()
                .map(|mode| chat::Command::SetPermissionMode { mode }),
        ));
    }
    let fast = |snapshot: &chat::Snapshot| {
        snapshot
            .fast_mode
            .as_ref()
            .is_some_and(chat::FastMode::enabled)
    };
    let set_fast = |enabled| {
        (
            "fast mode",
            shown
                .capabilities
                .fast_mode
                .then_some(chat::Command::SetFastMode { enabled }),
        )
    };
    if fast(shown) && !fast(kept) {
        return Some(set_fast(false));
    }
    let settings = ParkedSettings {
        model: kept.selected_model.clone(),
        reasoning: kept.reasoning.clone(),
    };
    if !settings.matches(shown) {
        return Some((
            "model",
            settings
                .model
                .filter(|_| !shown.models.is_empty())
                .map(|model| chat::Command::SetModel {
                    model,
                    reasoning: settings.reasoning,
                }),
        ));
    }
    (fast(kept) && !fast(shown)).then(|| set_fast(true))
}

/// A mode's name leaves out what its sandbox adds, such as writable folders.
/// Where neither process changed the mode it opened the thread in, those have
/// to agree as well.
fn require_same_permissions(
    original: &Handle,
    successor: &Handle,
    mode: Option<&str>,
) -> Result<(), ProtocolError> {
    let same = match (original.codex_idle_policy(), successor.codex_idle_policy()) {
        (Some(before), Some(after)) => {
            let changed = before.mode().as_deref() != mode || after.mode().as_deref() != mode;
            (mode.is_some() && changed) || before.same_permissions(&after)
        }
        (None, None) => true,
        _ => false,
    };
    if same {
        Ok(())
    } else {
        Err(retryable_unavailable(
            "Codex opened the conversation with other permissions than it had. Nothing was sent.",
        ))
    }
}

#[cfg(all(test, target_os = "linux"))]
mod tests;
