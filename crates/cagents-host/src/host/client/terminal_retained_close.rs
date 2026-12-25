//! A second, explicit Close request after a side-effect-free terminal proof.
use super::{ProtocolError, ProtocolErrorCode, SharedHost, WireFailure, source_cleanup_conflict};
use crate::{
    close_proof::{RetainedCloseRequest, agent_uses_terminal, lost_conversation_of_pane},
    workspace_model::metadata,
};

pub(super) fn close(
    host: &SharedHost,
    request: &RetainedCloseRequest,
    abandoned: impl Fn() -> bool,
) -> Result<(), WireFailure> {
    let RetainedCloseRequest {
        source,
        authority,
        basis,
        conversation,
    } = request;
    if conversation.id != source.id
        || !authority.matches_source(source)
        || !authority.permits_resolved(basis)
    {
        return Err(source_cleanup_conflict().into());
    }

    let socket = host
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .recovery_socket
        .clone()
        .ok_or_else(source_cleanup_conflict)?;
    // Never wait for Retry while holding shared control admission. Retry may
    // already be inside the lease waiting to send its own admitted request.
    let _lease = crate::daemon::RecoveryLease::acquire(&socket, std::time::Duration::ZERO)
        .map_err(|_| source_cleanup_conflict())?;
    let _reservation = {
        let writer = crate::host::workspace::writer(host)?;
        let mut registry = writer.lock().unwrap_or_else(|p| p.into_inner());
        let sql = registry.source_admission().map_err(unavailable)?;
        if let Some(capture) = authority.capture() {
            sql.validate(capture)
                .map_err(|_| source_cleanup_conflict())?;
        }
        let agent = sql.agent_for_session(source.id).map_err(unavailable)?;
        if agent
            .as_ref()
            .and_then(|agent| lost_conversation_of_pane(agent, source.id, &[]))
            != Some(conversation.as_ref())
        {
            return Err(source_cleanup_conflict().into());
        }

        let mut state = host.lock().unwrap_or_else(|p| p.into_inner());
        if abandoned() {
            return Err(WireFailure::Abandoned);
        }
        state.reserve_retained_terminal_close(host, source, basis, source_cleanup_conflict)?
    };

    if abandoned() {
        return Err(WireFailure::Abandoned);
    }
    crate::host::chat::close_retained_from_pane(host, conversation).map_err(unavailable)?;
    let metadata::Reply::Agents { agents, .. } =
        crate::host::workspace::metadata(host, None, metadata::Query::Agents)?
    else {
        unreachable!("the agent query returns agent metadata");
    };
    if agents
        .iter()
        .any(|agent| !agent.closed && agent_uses_terminal(agent, source.id))
    {
        return Err(source_cleanup_conflict().into());
    }
    crate::host::agent_execution::continuation::closed_for_good(host, conversation.id);
    Ok(())
}

fn unavailable(message: String) -> ProtocolError {
    ProtocolError::new(ProtocolErrorCode::TerminalUnavailable, message, true)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        agent::Provider,
        agent_execution::{Destination, HostedSession, Origin, Spec, Submit, Surface, Target},
        host::{
            model::Registry,
            state::{HostLock, HostState},
        },
        model::{
            BootId, HostIncarnation, HostSessionId, HostSessionProof, LaunchRecipe,
            TerminalContinuity, TerminalExit, TerminalId, TerminalSession,
        },
        workspace_model::{ModelEdit, removal::TerminalCleanupAuthority},
    };
    use std::sync::Arc;

    #[test]
    fn a_stale_or_abandoned_retained_close_keeps_the_agent() {
        let directory = tempfile::tempdir().unwrap();
        let root = directory.path().to_owned();
        let proof = HostSessionProof {
            host_session_id: HostSessionId::new("terminal-retained-close-fixture"),
            boot_id: BootId::new("boot"),
            host_incarnation: HostIncarnation::new("incarnation"),
        };
        let mut state = HostState::new(proof.clone());
        state.recovery_socket = Some(root.join("daemon.sock"));
        assert!(state.install_model(Registry::at(&root.join("model.sqlite3")).unwrap()));
        let host = Arc::new(HostLock::new(state));
        let registry = crate::host::agent_execution::registry(&host).unwrap();
        let launch = LaunchRecipe {
            program: "/bin/true".into(),
            arguments: Vec::new(),
            working_directory: root.clone(),
            environment: Default::default(),
            unset_environment: Default::default(),
        };
        let source = TerminalSession {
            id: TerminalId::new(),
            launch: launch.clone(),
            owned_codex_listener: None,
            predecessor: None,
            recovery_origin: None,
            resume_hint: None,
            transcript_path: None,
            continuity: TerminalContinuity::Exited {
                last_exit: TerminalExit {
                    code: Some(0),
                    signal: None,
                    occurred_at_unix_ms: 1,
                },
            },
        };
        let conversation = crate::chat::Session {
            id: source.id,
            launch: crate::chat::Launch {
                provider: Provider::Claude,
                session_id: Some(uuid::Uuid::new_v4().to_string()),
                recipe: launch,
                draft_model: None,
            },
            proof: Some(HostSessionProof {
                boot_id: BootId::new("previous-boot"),
                ..proof
            }),
            terminal: None,
            owned_codex_listener: None,
            native_continuity: crate::chat::NativeContinuity::RetainedClaudeActor { protocol: 2 },
        };
        let agent = {
            let mut store = registry.lock().unwrap();
            store
                .apply(&ModelEdit::OpenProject {
                    repository: root.clone(),
                    name: "Fixture".into(),
                    kind: crate::model::ProjectKind::Folder,
                })
                .unwrap();
            let accepted = store
                .submit_agent(
                    &Origin::User,
                    &Submit {
                        name: None,
                        destination: Destination::New(Spec {
                            provider: Provider::Claude,
                            account: None,
                            target: Target {
                                repository: root.clone(),
                                directory: root,
                                placement: None,
                            },
                            surface: Surface::Chat,
                            model: None,
                            permission_mode: None,
                            reasoning_effort: None,
                        }),
                        prompt: "Fixture".into(),
                        idempotency_key: "terminal-retained-close".into(),
                    },
                    1,
                )
                .unwrap();
            store
                .bind_agent(
                    accepted.agent.id,
                    None,
                    HostedSession::Chat(conversation.clone()),
                )
                .unwrap();
            accepted.agent.id
        };
        let mut request = RetainedCloseRequest {
            basis: host
                .lock()
                .unwrap()
                .terminal_removal_basis(&source)
                .unwrap(),
            source,
            authority: TerminalCleanupAuthority::Local,
            conversation: Box::new(conversation),
        };
        let successor = TerminalSession {
            id: TerminalId::new(),
            recovery_origin: Some(request.source.id),
            ..request.source.clone()
        };
        {
            let mut state = host.lock().unwrap();
            state.reserve_spawn_of(&successor).unwrap();
            state.cancel_spawn(successor.id);
        }
        assert!(matches!(
            close(&host, &request, || false),
            Err(WireFailure::Refused(error)) if error.code == ProtocolErrorCode::TerminalCloseSourceConflict
        ));
        assert!(!registry.lock().unwrap().agent(agent).unwrap().closed);

        request.basis = host
            .lock()
            .unwrap()
            .terminal_removal_basis(&request.source)
            .unwrap();
        let connection_checked = std::cell::Cell::new(false);
        assert!(matches!(
            close(&host, &request, || connection_checked.replace(true)),
            Err(WireFailure::Abandoned)
        ));
        assert!(!registry.lock().unwrap().agent(agent).unwrap().closed);
        let mut state = host.lock().unwrap();
        state.reserve_spawn_of(&successor).unwrap();
        state.cancel_spawn(successor.id);
    }
}
