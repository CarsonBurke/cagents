//! Exact recovery admission for a stopped direct ACP writer whose login failed.

use super::{DirectResume, HostState, ResumeExecution, Session, TerminalId, chat};
use crate::host::{agent_execution, model::Registry};

pub(super) fn candidate(state: &HostState, source: &Session) -> Option<DirectResume> {
    let record = state.chats.get(&source.id)?;
    let handle = &record.handle();
    if !source.launch.provider.speaks_acp()
        || source.proof.as_ref() != Some(state.proof())
        || record.current_session() != *source
        || source.terminal.is_some()
        || record.paired_terminal.is_some()
        || record.returning_terminal()
        || !handle.is_completed()
        || handle.is_read_only_history()
        || handle.is_close_only()
        || handle.actor_identity().is_some()
        || !handle
            .failure()
            .is_some_and(|failure| chat::requires_sign_in(source.launch.provider, &failure))
        || handle.launch_account_scope().is_err()
    {
        return None;
    }
    // A saved name can come from the failed session/load request even when
    // login failed before the provider confirmed it. A different confirmed
    // name is never authority to restart the requested session.
    if let Some(confirmed) = handle.confirmed_session_id()
        && source.launch.session_id.as_deref() != Some(&confirmed)
    {
        return None;
    }
    // The stopped adapter seals its prepared mode, or the last mode it
    // acknowledged after readiness when its final state agrees.
    let permission_mode = if source.launch.provider == crate::agent::Provider::Antigravity {
        handle
            .stopped_antigravity_policy()
            .map(|policy| policy.mode().to_owned())
    } else {
        handle.permission_mode()
    };
    Some(DirectResume {
        source: source.clone(),
        execution: ResumeExecution::Stopped(record.execution_instance()),
        permission_mode,
        login_refusal: true,
        parked_settings: None,
        pane: None,
    })
}

/// Whether [`reopened_unnamed`] can still find the name of this chat.
pub(super) fn may_be_named(state: &HostState, id: TerminalId) -> bool {
    reopened_without_name(state, id)
        && state.chats.get(&id).is_some_and(|record| {
            let handle = record.handle();
            !handle.is_completed() && handle.failure().is_none()
        })
}

pub(super) fn reopened_unnamed(state: &HostState, id: TerminalId) -> Option<Session> {
    let record = state.chats.get(&id)?;
    if !reopened_without_name(state, id)
        || !record.provider_running()
        || !record.handle().is_ready()
        || record.handle().failure().is_some()
    {
        return None;
    }
    let session = record.current_session();
    (session.launch.session_id.is_some()
        && session.launch.session_id == record.handle().confirmed_session_id())
    .then_some(session)
}

/// Whether this chat was opened again for one whose login failed before its
/// conversation had a name, and keeps to the same tool rules.
fn reopened_without_name(state: &HostState, id: TerminalId) -> bool {
    let Some(record) = state.chats.get(&id) else {
        return false;
    };
    let session = record.current_session();
    let instance = record.execution_instance();
    let keeps_tool_rules = || {
        session.launch.provider != crate::agent::Provider::Antigravity
            || record
                .handle()
                .antigravity_startup_policy()
                .is_some_and(|policy| policy.preserves_tool_rules())
    };
    let in_place = state.direct_chat_resumes.get(&id).is_some_and(|resume| {
        resume.login_refusal
            && resume.source.launch.session_id.is_none()
            && resume.execution == ResumeExecution::Reopened(instance)
    }) && keeps_tool_rules();
    in_place || state.unnamed_chat_resumes.get(&id) == Some(&instance)
}

/// Save the identity learned by the exact restart before making it attachable.
/// An agent binding updates its pane in the same transaction; an independent
/// pane can still save the new identity without an agent.
pub(super) fn persist_identity(
    store: &mut Registry,
    source: &Session,
    attached: &Session,
) -> Result<bool, String> {
    if !chat::is_confirmed_identity_update(source, attached) {
        return Err("The provider did not confirm the reopened conversation’s identity".into());
    }
    if agent_execution::persist_confirmed_identity(
        store,
        source,
        attached.launch.session_id.clone(),
        attached.native_continuity.clone(),
        agent_execution::IdentityPublication::Reopened,
    )? {
        return Ok(true);
    }
    store.adopt_resumed_chat_pane(source, attached)
}
