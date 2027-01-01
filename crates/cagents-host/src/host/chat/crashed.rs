//! Reopening a chat whose provider stopped by itself while this daemon ran.
//!
//! The stopped chat keeps the proof that its provider is gone, the permission
//! mode it last confirmed and its model. A chat missing any of them stays as
//! it is, to be closed and opened again from its history.

use super::{
    DirectResume, HostState, ModelSettings, Provider, ResumeBasis, ResumeExecution, Session,
    SharedHost, chat, direct_resume_source_matches,
};

/// Whether `source`'s provider stopped by itself and is proved gone, with no
/// terminal, pause or sign-in of its own to go on with.
fn stopped(state: &HostState, source: &Session) -> bool {
    let Some(record) = state.chats.get(&source.id) else {
        return false;
    };
    let handle = record.handle();
    let current = record.current_session();
    let provider = source.launch.provider;
    if source.proof.as_ref() != Some(state.proof())
        || !direct_resume_source_matches(&current, source)
        || source.launch.session_id.is_none()
        || handle.confirmed_session_id() != source.launch.session_id
        // Its terminal could still write the conversation.
        || source.terminal.is_some()
        || record.paired_terminal.is_some()
        || record.returning_terminal()
        || !handle.is_completed()
        || handle.provider_parked()
        || handle.is_read_only_history()
        || handle.is_close_only()
        || handle.actor_identity().is_some()
        // Completion alone also covers a server that was only let go of.
        || current.native_continuity.retains_provider()
        // A failed sign-in reopens on its own terms.
        || handle
            .failure()
            .is_none_or(|failure| chat::requires_sign_in(provider, &failure))
    {
        return false;
    }
    #[cfg(target_os = "linux")]
    if handle.native_exit_pending() {
        return false;
    }
    true
}

pub(super) fn candidate(state: &HostState, source: &Session) -> Option<DirectResume> {
    if !stopped(state, source) {
        return None;
    }
    let record = state.chats.get(&source.id)?;
    let handle = record.handle();
    // An account folder that wasn't there when it started can't be told apart
    // from another one now.
    if handle.launch_account_scope().is_err() {
        return None;
    }
    // It would start in the mode it last confirmed, which can allow more than
    // one the person chose since, or one an account move still owes it.
    if !handle.stopped_mode_settled()
        || source
            .launch
            .session_id
            .as_deref()
            .and_then(|conversation| state.services.owed_modes().get(conversation))
            .is_some_and(|owed| handle.permission_mode() != Some(owed))
    {
        return None;
    }
    let permission_mode = match source.launch.provider {
        // Restarted into another mode, it can stop before it confirms that
        // mode, and only the last confirmed one is the person's to go on with.
        Provider::Antigravity => {
            let policy = handle.stopped_antigravity_policy()?;
            let confirmed = handle.permission_mode()?;
            Some((policy.mode() == confirmed).then_some(confirmed)?)
        }
        Provider::Muse | Provider::OpenCode | Provider::Vibe => Some(handle.permission_mode()?),
        // Only Linux proves that a lost server ended.
        Provider::Codex if cfg!(target_os = "linux") && source.owns_codex_listener() => {
            handle.stopped_codex_policy()?;
            // Its next server would run what is still queued, so it is taken
            // out first. Only Codex has all of a message shown in part.
            if handle.stopped_queue().iter().any(|queued| !queued.editable) {
                return None;
            }
            None
        }
        _ => return None,
    };
    let (model, reasoning) = handle.local_model_settings()?;
    let instance = record.execution_instance();
    let repeated = state
        .direct_chat_resumes
        .get(&source.id)
        .is_some_and(|resume| match &resume.basis {
            ResumeBasis::Crashed { repeated, .. } => {
                // A failed restart leaves this same stopped chat behind.
                (*repeated && resume.execution == ResumeExecution::Stopped(instance))
                    || (resume.execution == ResumeExecution::Reopened(instance)
                        && !handle.ended_a_turn())
            }
            _ => false,
        });
    Some(DirectResume {
        source: source.clone(),
        execution: ResumeExecution::Stopped(instance),
        permission_mode,
        basis: ResumeBasis::Crashed {
            settings: ModelSettings { model, reasoning },
            repeated,
        },
        pane: None,
    })
}

/// Why `source`'s chat can't start again where it stopped, though nothing runs
/// it any more: it lacks one of what [`candidate`] asks for, and never gets it.
/// An ordinary start would say that the chat still owns work.
pub(super) fn refusal(state: &HostState, source: &Session) -> Option<String> {
    let provider = source.launch.provider;
    let ours = match provider {
        provider if provider.is_acp() => true,
        // One on a shared server can still join it again.
        Provider::Codex => source.owns_codex_listener(),
        _ => false,
    };
    if !ours || !stopped(state, source) || candidate(state, source).is_some() {
        return None;
    }
    let label = provider.label();
    let mut refusal = format!(
        "{label} stopped, and this chat can't start it again. Close the chat, then reopen it with Resume chat in the new tab (+) menu"
    );
    // Codex saves its queue, and runs it as soon as the conversation resumes.
    if provider == Provider::Codex
        && state
            .chats
            .get(&source.id)
            .is_some_and(|record| !record.handle().stopped_queue().is_empty())
    {
        refusal.push_str("; Codex then runs the messages still queued in it");
    }
    Some(refusal)
}

/// Whether `source`'s chat can be reopened where it stopped.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(in crate::host) enum CrashResume {
    Ready,
    /// It was already started again after it stopped, and hasn't finished a
    /// turn since. A message doesn't start it once more; pressing Resume chat
    /// or running `cagents resume` does, whoever runs it.
    Repeated,
    /// This many messages were still queued with it, and would go back to the
    /// chat's draft. A message doesn't cause that; pressing Resume chat or
    /// running `cagents resume` does, whoever runs it.
    Queued(usize),
    /// It can't, for good. Says what to do instead.
    Refused(String),
}

pub(in crate::host) fn crash_resume(host: &SharedHost, source: &Session) -> Option<CrashResume> {
    let state = host.lock().unwrap_or_else(|p| p.into_inner());
    let Some(resume) = candidate(&state, source) else {
        return refusal(&state, source).map(CrashResume::Refused);
    };
    if source.launch.provider == Provider::Codex
        && let Some(record) = state.chats.get(&source.id)
    {
        let queued = record.handle().stopped_queue().len();
        if queued > 0 {
            return Some(CrashResume::Queued(queued));
        }
    }
    match resume.basis {
        ResumeBasis::Crashed { repeated: true, .. } => Some(CrashResume::Repeated),
        _ => Some(CrashResume::Ready),
    }
}

/// Whether pressing Resume chat starts `chat` again where it stopped, or
/// `None` while its provider isn't proved gone, which can still change.
pub(in crate::host) fn resumes_after_stop(
    host: &SharedHost,
    chat: crate::model::TerminalId,
) -> Option<bool> {
    let source = {
        let state = host.lock().unwrap_or_else(|p| p.into_inner());
        let Some(record) = state.chats.get(&chat) else {
            return Some(false);
        };
        // It runs, perhaps again.
        if !record.handle().worker_stopped() && !record.handle().is_completed() {
            return Some(false);
        }
        record.current_session()
    };
    match crash_resume(host, &source)? {
        CrashResume::Ready | CrashResume::Repeated | CrashResume::Queued(_) => Some(true),
        CrashResume::Refused(_) => Some(false),
    }
}

/// The replacement's provider is about to start. Should it not get as far as
/// taking the chat over, nothing starts another by itself.
pub(super) fn starting(state: &mut HostState, source: &Session) {
    if let Some(resume) = state.direct_chat_resumes.get_mut(&source.id)
        && let ResumeBasis::Crashed { repeated, .. } = &mut resume.basis
    {
        *repeated = true;
    }
}
