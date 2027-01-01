//! Projects and the arrangement of the workspace.

use super::*;
use crate::{
    host::agent_execution::terminals::{Guardrail, admit_person_only},
    workspace_model::metadata,
};

pub(super) fn arrange(
    host: &SharedHost,
    client_id: ClientId,
    frame: &NamedEnvelope,
    proof: &HostSessionProof,
) -> Result<(NamedEnvelope, Vec<ServerMessage>), ProtocolError> {
    let arrangement = payload::<crate::workspace_model::arrange::Arrangement>(frame)?;
    let gate = control_gate(host);
    let _shared = gate.shared();
    // Admitted as placing a pane is, which any session may ask: the
    // handler decides what the caller may arrange.
    admit_shared_request(
        host,
        client_id,
        &ClientRequest::Rename {
            target: crate::workspace_model::RenameTarget::Pane(None),
            name: String::new(),
        },
    )?;
    let arranged = crate::host::workspace::arrange(host, client_id, arrangement)?;
    crate::daemon::wake();
    reply::<crate::workspace_model::arrange::Arrangement>(frame, proof, arranged, Vec::new())
}

pub(super) fn sequence(
    host: &SharedHost,
    client_id: ClientId,
    stream: &UnixStream,
    frame: &NamedEnvelope,
    proof: &HostSessionProof,
) -> Result<(NamedEnvelope, Vec<ServerMessage>), ProtocolError> {
    frame.decode_payload::<WorkspaceSequence>().map_err(|_| {
        ProtocolError::new(
            ProtocolErrorCode::InvalidRequest,
            "invalid workspace sequence request payload",
            false,
        )
    })?;
    // Use the same startup, shutdown and authority checks as the
    // baseline request on older clients.
    let request = ClientRequest::ReadWorkspaceMetadata {
        query: metadata::Query::Sequence,
    };
    let (response, _, _) = process_wire_request(host, client_id, request, Some(stream), None)
        .map_err(WireFailure::reply)?;
    match response {
        crate::terminal_ipc::PreparedResponse::Decoded(ServerResponse::WorkspaceMetadata(
            metadata::Reply::Sequence { identity, sequence },
        )) => reply::<WorkspaceSequence>(
            frame,
            proof,
            WorkspaceSequenceReply { identity, sequence },
            Vec::new(),
        ),
        _ => Err(ProtocolError::new(
            ProtocolErrorCode::Internal,
            "workspace sequence request returned an unexpected reply",
            false,
        )),
    }
}

pub(super) fn reopen_project(
    host: &SharedHost,
    client_id: ClientId,
    stream: &UnixStream,
    frame: &NamedEnvelope,
    proof: &HostSessionProof,
) -> Result<(NamedEnvelope, Vec<ServerMessage>), ProtocolError> {
    let request = frame
        .decode_payload::<ReopenObservedProject>()
        .map_err(|_| {
            ProtocolError::new(
                ProtocolErrorCode::InvalidRequest,
                "invalid observed project reopen payload",
                false,
            )
        })?;
    let receipt = reopen_observed_project(host, client_id, stream, request)?;
    let opened = ReopenObservedProjectReply::from_receipt(receipt).ok_or_else(|| {
        ProtocolError::new(
            ProtocolErrorCode::Internal,
            "project reopen did not return its project row",
            false,
        )
    })?;
    reply::<ReopenObservedProject>(frame, proof, opened, Vec::new())
}

pub(super) fn rename_project(
    host: &SharedHost,
    client_id: ClientId,
    frame: &NamedEnvelope,
    proof: &HostSessionProof,
) -> Result<(NamedEnvelope, Vec<ServerMessage>), ProtocolError> {
    let request = payload::<RenameProject>(frame)?;
    // Before the baseline, which admits an agent with Full approvals.
    admit_person_only(host, client_id, Guardrail::ProjectNames)?;
    let gate = control_gate(host);
    let _shared = gate.shared();
    // Admitted as opening the project under that name is.
    admit_shared_request(
        host,
        client_id,
        &ClientRequest::ApplyWorkspaceEdit {
            edit: crate::workspace_model::ModelEdit::OpenProject {
                repository: request.repository.clone(),
                name: request.name.clone(),
                kind: Default::default(),
            },
        },
    )?;
    let renamed = crate::host::workspace::rename_project(host, client_id, request)?;
    crate::daemon::wake();
    reply::<RenameProject>(frame, proof, renamed, Vec::new())
}

pub(super) fn checkout_channel(
    host: &SharedHost,
    client_id: ClientId,
    frame: &NamedEnvelope,
    proof: &HostSessionProof,
) -> Result<(NamedEnvelope, Vec<ServerMessage>), ProtocolError> {
    let request = payload::<CheckoutChannel>(frame)?;
    let edit = crate::workspace_model::ModelEdit::CreateChannel {
        id: request.id,
        repository: request.repository,
        title: request.title,
        title_source: crate::model::ChannelTitleSource::Manual,
        checkout: request.checkout,
    };
    let gate = control_gate(host);
    let _shared = gate.shared();
    // Admitted as making the channel is, which it may come to.
    let ordinary = ClientRequest::ApplyWorkspaceEdit { edit };
    admit_shared_request(host, client_id, &ordinary)?;
    let ClientRequest::ApplyWorkspaceEdit { edit } = ordinary else {
        unreachable!("the request was built above");
    };
    let chosen = crate::host::workspace::checkout_channel(host, client_id, edit)?;
    crate::daemon::wake();
    reply::<CheckoutChannel>(frame, proof, chosen, Vec::new())
}
