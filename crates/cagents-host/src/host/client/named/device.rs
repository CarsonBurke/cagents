//! This device's files, updates, phones and linked computers.

use super::*;
use crate::device_service;
use crate::host::control_gate::{ControlGate, Shared};

pub(super) fn relay_statuses(
    host: &SharedHost,
    client_id: ClientId,
    frame: &NamedEnvelope,
    proof: &HostSessionProof,
) -> Result<(NamedEnvelope, Vec<ServerMessage>), ProtocolError> {
    payload::<crate::device_trust::RelayStatuses>(frame)?;
    let gate = control_gate(host);
    let _shared = gate.shared();
    admit_shared_request(
        host,
        client_id,
        &ClientRequest::DeviceTrust {
            request: crate::device_trust::Request::Links,
        },
    )?;
    let statuses = crate::host::agent_execution::mailbox::relay_statuses(host);
    reply::<crate::device_trust::RelayStatuses>(frame, proof, statuses, Vec::new())
}

pub(super) fn update_interruption(
    host: &SharedHost,
    client_id: ClientId,
    frame: &NamedEnvelope,
    proof: &HostSessionProof,
) -> Result<(NamedEnvelope, Vec<ServerMessage>), ProtocolError> {
    let request = payload::<UpdateInterruptionImpact>(frame)?;
    let gate = control_gate(host);
    let _shared = gate.shared();
    admit_shared_request(
        host,
        client_id,
        &ClientRequest::UpgradeImpact {
            policy: crate::update::impact::Policy::Interrupt,
        },
    )?;
    ensure_upgrade_cleanup(host, true)?;
    let impact = crate::host::state::update::inspect_interruption(
        host,
        request.chat,
        request.inventory_generation,
    )?;
    reply::<UpdateInterruptionImpact>(frame, proof, impact, Vec::new())
}

pub(super) fn relay(
    host: &SharedHost,
    client_id: ClientId,
    frame: &NamedEnvelope,
    proof: &HostSessionProof,
) -> Result<(NamedEnvelope, Vec<ServerMessage>), ProtocolError> {
    let request = payload::<crate::device_trust::Relay>(frame)?;
    // The relay proves its own standing; it is no person's request.
    // What changes mail is admitted as any request is, while a watch,
    // which only waits for it, holds back no shutdown or update.
    let gate = control_gate(host);
    let watches = matches!(request, crate::device_trust::Relay::Watch { .. });
    let _shared = (!watches).then(|| gate.shared());
    if watches {
        crate::host::parting::owes_nothing();
    } else {
        super::super::ensure_control_open(host)?;
    }
    crate::host::recovery_admission::admit_relay(host, &request)?;
    let relayed = crate::host::agent_execution::mailbox::relay::serve(host, client_id, request)?;
    reply::<crate::device_trust::Relay>(frame, proof, relayed, Vec::new())
}

/// Answers the prompts here with a linked computer's automations; see
/// [`crate::automations::prompts::remote`].
pub(super) fn prompts(
    host: &SharedHost,
    client_id: ClientId,
    frame: &NamedEnvelope,
    proof: &HostSessionProof,
) -> Result<(NamedEnvelope, Vec<ServerMessage>), ProtocolError> {
    use crate::{
        automations::prompts::remote::Request,
        host::{
            agent_execution::terminals::{Guardrail, admit_person_only},
            automations::prompts::remote,
        },
    };
    let DevicePrompts(request) = payload::<DevicePrompts>(frame)?;
    let reply_with =
        |answer| reply::<DevicePrompts>(frame, proof, DevicePromptsReply(answer), Vec::new());
    if let Request::SetAllowed { peer, deciders } = request {
        // The person's alone, whatever an agent's approvals are.
        admit_person_only(host, client_id, Guardrail::LinkedAnswerers)?;
        let gate = control_gate(host);
        let _shared = gate.shared();
        super::super::ensure_control_open(host)?;
        return reply_with(remote::set_allowed(host, client_id, peer, deciders)?);
    }
    // The rest proves its own standing, as a relay does. Watching and looking
    // only read, and an answer takes its own admission as it is sent.
    if matches!(request, Request::Watch { .. } | Request::Look { .. }) {
        crate::host::parting::owes_nothing();
    }
    super::super::ensure_control_open(host)?;
    crate::host::recovery_admission::admit_device_prompts(host, &request)?;
    reply_with(remote::serve(host, client_id, request)?)
}

/// Reads which linked computers answer the prompts here, or stops one; see
/// [`crate::automations::prompts::remote::Answering`].
pub(super) fn answerers(
    host: &SharedHost,
    client_id: ClientId,
    frame: &NamedEnvelope,
    proof: &HostSessionProof,
) -> Result<(NamedEnvelope, Vec<ServerMessage>), ProtocolError> {
    use crate::{
        automations::prompts::remote::Answering,
        host::{
            agent_execution::terminals::{Guardrail, admit_person_only, admit_person_or_full},
            automations::prompts::remote,
        },
    };
    let DeviceAnswerers(request) = payload::<DeviceAnswerers>(frame)?;
    match request {
        Answering::Read => admit_person_or_full(host, client_id)?,
        Answering::Stop { .. } => admit_person_only(host, client_id, Guardrail::LinkedAnswerers)?,
    }
    let gate = control_gate(host);
    let shared = gate.shared();
    super::super::ensure_control_open(host)?;
    let stopping = match request {
        Answering::Read => None,
        Answering::Stop { peer } => Some(remote::stop(host, client_id, peer)?),
    };
    let answerers = DeviceAnswerersReply(crate::host::device_trust::answerers()?);
    // The stop is recorded. What it still waits for can take seconds, and an
    // update queued meanwhile would hold up every window.
    drop(shared);
    if let Some(wait) = stopping {
        wait();
    }
    reply::<DeviceAnswerers>(frame, proof, answerers, Vec::new())
}

/// Reads or chooses the linked devices whose prompts an automation here
/// answers; see [`crate::automations::prompts::devices`].
pub(super) fn prompt_devices(
    host: &SharedHost,
    client_id: ClientId,
    frame: &NamedEnvelope,
    proof: &HostSessionProof,
) -> Result<(NamedEnvelope, Vec<ServerMessage>), ProtocolError> {
    use crate::{
        automations::prompts::devices::{Devices, Linked, ONLY_EVERY_PROJECT, Reply, Request},
        host::{
            agent_execution::terminals::{Guardrail, admit_person_only, admit_person_or_full},
            automations::prompts::{device_connections, devices_changed},
            device_trust::chosen,
            model::automation_prompts::Bot,
        },
    };
    let PromptDevices(request) = payload::<PromptDevices>(frame)?;
    // The person's alone, whatever an agent's approvals are.
    let person = || admit_person_only(host, client_id, Guardrail::LinkedAnswerers);
    let confirmed = match &request {
        Request::Read { .. } => {
            admit_person_or_full(host, client_id)?;
            false
        }
        Request::Choose { .. } => person().map(|()| true)?,
        // An agent with Full approvals may link a device, though not give a bot
        // its prompts.
        Request::Linked { .. } => match person() {
            Err(error) if error.code == ProtocolErrorCode::PermissionDenied => {
                admit_person_or_full(host, client_id)?;
                false
            }
            admitted => admitted.map(|()| true)?,
        },
    };
    let gate = control_gate(host);
    let _shared = gate.shared();
    super::super::ensure_control_open(host)?;
    let failed = |error| ProtocolError::new(ProtocolErrorCode::Internal, error, false);
    let registry = crate::host::agent_execution::registry(host).map_err(failed)?;
    let registry = || registry.lock().unwrap_or_else(|p| p.into_inner());
    let invalid = |why: &str| ProtocolError::new(ProtocolErrorCode::InvalidRequest, why, false);
    let must_answer = |automation| {
        let registry = registry();
        let deciders = registry.prompt_deciders().map_err(failed)?;
        if deciders.iter().any(|to| to.automation == automation) {
            return Ok(());
        }
        registry
            .automation(automation)
            .map_err(|why| invalid(&why))?;
        Err(invalid(ONLY_EVERY_PROJECT))
    };
    let connected = |mut devices: Devices| {
        let mut connections = device_connections(host);
        for device in &mut devices.devices {
            device.connection = connections.remove(&device.device);
        }
        Reply::Devices(devices)
    };
    let answer = match request {
        Request::Read { automation } => {
            // One that answers a single project has devices to choose from as
            // well, and may have been stopped on some.
            registry()
                .automation(automation)
                .map_err(|why| invalid(&why))?;
            connected(chosen::prompt_devices(automation)?)
        }
        Request::Choose {
            automation,
            every,
            devices,
            again,
        } => {
            must_answer(automation)?;
            let chosen = chosen::choose_prompt_devices(automation, every, &devices, &again)?;
            devices_changed(host);
            connected(chosen)
        }
        Request::Linked { device } => {
            let (deciders, mut on) = {
                let registry = registry();
                let deciders = registry.prompt_deciders();
                let on = registry.prompt_answerers();
                (deciders.map_err(failed)?, on.map_err(failed)?)
            };
            let every = chosen::answering_every_device(deciders)?;
            let mut covered = if confirmed {
                let covered = chosen::cover_device(&device, &every)?;
                devices_changed(host);
                covered
            } else {
                every
            };
            // As the one that decides is picked: the one here longest.
            on.sort_by_key(|on| (on.created_ms, on.id));
            let place = |bot: &Bot| on.iter().position(|on| on.id == bot.automation);
            covered.sort_by_key(|bot| place(bot).unwrap_or(usize::MAX));
            Reply::Linked(Linked {
                paused: covered.first().is_some_and(|bot| place(bot).is_none()),
                automations: covered.into_iter().map(|bot| bot.name).collect(),
                confirmed,
            })
        }
    };
    reply::<PromptDevices>(frame, proof, PromptDevicesReply(answer), Vec::new())
}

pub(super) fn sessions(
    host: &SharedHost,
    client_id: ClientId,
    frame: &NamedEnvelope,
    proof: &HostSessionProof,
) -> Result<(NamedEnvelope, Vec<ServerMessage>), ProtocolError> {
    use crate::device_trust::Sessions;
    let answer = sessions_answer(host, client_id, payload::<Sessions>(frame)?, false)?;
    reply::<Sessions>(frame, proof, answer, Vec::new())
}

/// [`sessions`] with what waking each costs.
pub(super) fn sessions_v2(
    host: &SharedHost,
    client_id: ClientId,
    frame: &NamedEnvelope,
    proof: &HostSessionProof,
) -> Result<(NamedEnvelope, Vec<ServerMessage>), ProtocolError> {
    use crate::device_trust::{SessionsReplyV2, SessionsV2};
    let SessionsV2(request) = payload(frame)?;
    let answer = sessions_answer(host, client_id, request, true)?;
    let answer = SessionsReplyV2::of(answer, crate::host::agent_execution::now());
    reply::<SessionsV2>(frame, proof, answer, Vec::new())
}

/// `rests` says the reply has room for what waking each session costs.
fn sessions_answer(
    host: &SharedHost,
    client_id: ClientId,
    request: crate::device_trust::Sessions,
    rests: bool,
) -> Result<crate::device_trust::SessionsReply, ProtocolError> {
    use crate::device_trust::{Sessions, SessionsReply};
    // Each kind is admitted by itself.
    Ok(match request {
        Sessions::Watch(watch) => SessionsReply::News(relay_watch(host, client_id, watch, rests)?),
        Sessions::Elsewhere { authority } => {
            SessionsReply::Elsewhere(elsewhere(host, client_id, authority)?)
        }
    })
}

/// Waits, as [`relay`]'s watch does, for mail and changes to the sessions
/// here.
fn relay_watch(
    host: &SharedHost,
    client_id: ClientId,
    request: crate::device_trust::RelayWatch,
    rests: bool,
) -> Result<crate::device_trust::RelayNews, ProtocolError> {
    use crate::device_trust::Relay;
    // Only waits and reads, so it is admitted as the watch it extends.
    let watch = Relay::Watch {
        refused: Vec::new(),
    };
    crate::host::recovery_admission::admit_relay(host, &watch)?;
    crate::host::parting::owes_nothing();
    crate::host::agent_execution::mailbox::relay::serve_watch(host, client_id, request, rests)
}

/// The sessions on the devices agents here may use, for this computer's own
/// sessions and person. A linked computer's session is refused. An agent it
/// started here is a session of this computer, and may ask.
fn elsewhere(
    host: &SharedHost,
    client_id: ClientId,
    authority: crate::agent_execution::Authority,
) -> Result<Vec<crate::device_trust::DeviceSessions>, ProtocolError> {
    use crate::agent_execution::{Operation, directory::Scope};
    // Its connection says so even where it presents no capability.
    if crate::host::device_trust::is_peer_capability(&authority) || host.peers().linked(client_id) {
        return Err(ProtocolError::new(
            ProtocolErrorCode::PermissionDenied,
            "Only this computer's own sessions can list its devices' sessions",
            false,
        ));
    }
    let gate = control_gate(host);
    let _shared = gate.shared();
    // Admitted as a listing of the sessions here is.
    admit_shared_request(
        host,
        client_id,
        &ClientRequest::Agent {
            authority: authority.clone(),
            operation: Operation::SessionsWithPlacement(Scope::All),
        },
    )?;
    crate::host::agent_execution::mailbox::elsewhere(host, &authority)
        .map_err(|error| super::super::agent_acceptance_refusal(error.into()))
}

/// Admits an operation on the device file `path` in `root` for as long as the
/// answer is held. Reads and fenced saves of a file both use the baseline
/// Device file admission; the versioned operation itself runs only under it.
fn admit_file<'a>(
    host: &SharedHost,
    client_id: ClientId,
    gate: &'a ControlGate,
    root: &std::path::Path,
    path: &std::path::Path,
) -> Result<Shared<'a>, ProtocolError> {
    let baseline = ClientRequest::DeviceOperation {
        operation: device_service::Operation::Read {
            root: root.to_owned(),
            path: path.to_owned(),
        },
    };
    ensure_request_open(host, &baseline)?;
    ensure_startup_recovery_request(host, &baseline)?;
    let shared = gate.shared();
    ensure_request_open(host, &baseline)?;
    ensure_startup_recovery_request(host, &baseline)?;
    crate::host::agent_execution::terminals::admit(host, client_id, &baseline)?;
    crate::host::account_lifecycle::admit(host, &baseline)?;
    crate::host::worktree_removal::admit(host, &baseline)?;
    Ok(shared)
}

/// Looks at, or saves over, a device file by its digest, admitted as the
/// editor's saves are, again as the save is published.
pub(super) fn replace_file(
    host: &SharedHost,
    client_id: ClientId,
    frame: &NamedEnvelope,
    proof: &HostSessionProof,
) -> Result<(NamedEnvelope, Vec<ServerMessage>), ProtocolError> {
    use device_service::file_replace::Request;
    let request = payload::<Request>(frame)?;
    let (Request::Look { root, path } | Request::Replace { root, path, .. }) = &request;
    let (root, path) = (root.clone(), path.clone());
    let gate = control_gate(host);
    // A large file takes a while to read and copy, which must not hold back
    // shutdown or an upgrade: only publishing it is done under admission.
    drop(admit_file(host, client_id, &gate, &root, &path)?);
    let mut refused = None;
    let replaced = device_service::file_replace::execute(request, || {
        admit_file(host, client_id, &gate, &root, &path).map_err(|error| {
            let message = error.message.clone();
            refused = Some(error);
            message
        })
    });
    let replaced = replaced.map_err(|error| {
        refused
            .unwrap_or_else(|| ProtocolError::new(ProtocolErrorCode::InvalidRequest, error, false))
    })?;
    reply::<Request>(frame, proof, replaced, Vec::new())
}

pub(super) fn edit_file(
    host: &SharedHost,
    client_id: ClientId,
    frame: &NamedEnvelope,
    proof: &HostSessionProof,
) -> Result<(NamedEnvelope, Vec<ServerMessage>), ProtocolError> {
    use device_service::editor::Request;
    let request = frame.decode_payload::<Request>().map_err(|_| {
        ProtocolError::new(
            ProtocolErrorCode::InvalidRequest,
            "invalid Device editor request",
            false,
        )
    })?;
    let (root, path) = match &request {
        Request::Read { root, path } | Request::Write { root, path, .. } => (root, path),
    };
    let gate = control_gate(host);
    let _shared = admit_file(host, client_id, &gate, root, path)?;
    let saved = device_service::editor::execute(request)
        .map_err(|error| ProtocolError::new(ProtocolErrorCode::InvalidRequest, error, false))?;
    reply::<Request>(frame, proof, saved, Vec::new())
}

pub(super) fn receive_terminal_file(
    host: &SharedHost,
    client_id: ClientId,
    frame: &NamedEnvelope,
    proof: &HostSessionProof,
) -> Result<(NamedEnvelope, Vec<ServerMessage>), ProtocolError> {
    use device_service::file_upload::TerminalFilePart;
    let part = payload::<TerminalFilePart>(frame)?;
    // Uploads use the same User and lifecycle admission as the
    // original file-staging request. Admission only needs its kind.
    let baseline = ClientRequest::DeviceOperation {
        operation: device_service::Operation::StageFilePart(
            device_service::file_upload::FilePart {
                upload: part.upload,
                name: String::new(),
                provider: crate::agent::Provider::Codex,
                total: 0,
                sha256: String::new(),
                offset: 0,
                bytes: Vec::new(),
            },
        ),
    };
    let gate = control_gate(host);
    let _shared = gate.shared();
    ensure_request_open(host, &baseline)?;
    ensure_startup_recovery_request(host, &baseline)?;
    crate::host::agent_execution::terminals::admit(host, client_id, &baseline)?;
    crate::host::account_lifecycle::admit(host, &baseline)?;
    crate::host::worktree_removal::admit(host, &baseline)?;
    let staged = device_service::file_upload::receive_terminal(client_id, part)
        .map_err(|message| ProtocolError::new(ProtocolErrorCode::InvalidRequest, message, false))?;
    reply::<TerminalFilePart>(frame, proof, staged, Vec::new())
}

pub(super) fn draft_commands(
    host: &SharedHost,
    client_id: ClientId,
    frame: &NamedEnvelope,
    proof: &HostSessionProof,
) -> Result<(NamedEnvelope, Vec<ServerMessage>), ProtocolError> {
    use crate::chat::draft_commands::{Request, Store};
    let Request(place) = payload::<Request>(frame)?;
    // Besides the lists, it says no more of this computer than where its
    // folders are.
    admit_shared_request(
        host,
        client_id,
        &ClientRequest::DeviceOperation {
            operation: device_service::Operation::Home,
        },
    )?;
    crate::host::account_lifecycle::ensure_place(host, &place.folder, &place.account)?;
    let offered = Store::installation()
        .map(|store| store.offered(&place))
        .unwrap_or_default();
    reply::<Request>(frame, proof, offered, Vec::new())
}

pub(super) fn read_stored_image(
    host: &SharedHost,
    client_id: ClientId,
    frame: &NamedEnvelope,
    proof: &HostSessionProof,
) -> Result<(NamedEnvelope, Vec<ServerMessage>), ProtocolError> {
    use device_service::stored_image::Request;
    let request = frame.decode_payload::<Request>().map_err(|_| {
        ProtocolError::new(
            ProtocolErrorCode::InvalidRequest,
            "invalid stored image request",
            false,
        )
    })?;
    // Admitted as the baseline read it words differently.
    let baseline = ClientRequest::DeviceOperation {
        operation: device_service::Operation::ReadImageAsset {
            reference: request.reference.clone(),
        },
    };
    ensure_request_open(host, &baseline)?;
    ensure_startup_recovery_request(host, &baseline)?;
    let gate = control_gate(host);
    let _shared = gate.shared();
    ensure_request_open(host, &baseline)?;
    ensure_startup_recovery_request(host, &baseline)?;
    crate::host::agent_execution::terminals::admit(host, client_id, &baseline)?;
    crate::host::account_lifecycle::admit(host, &baseline)?;
    crate::host::worktree_removal::admit(host, &baseline)?;
    let read = device_service::stored_image::execute(&request);
    reply::<Request>(frame, proof, read, Vec::new())
}

pub(super) fn phone_access(
    host: &SharedHost,
    client_id: ClientId,
    frame: &NamedEnvelope,
    proof: &HostSessionProof,
) -> Result<(NamedEnvelope, Vec<ServerMessage>), ProtocolError> {
    let request = payload::<crate::mobile::access::Request>(frame)?;
    let answer = crate::host::phone_access::process(host, client_id, request)?;
    reply::<crate::mobile::access::Request>(frame, proof, answer, Vec::new())
}

pub(super) fn phone_watching(
    host: &SharedHost,
    client_id: ClientId,
    frame: &NamedEnvelope,
    proof: &HostSessionProof,
) -> Result<(NamedEnvelope, Vec<ServerMessage>), ProtocolError> {
    let report = payload::<PhoneWatching>(frame)?;
    report_phone_watching(host, client_id, report)?;
    reply::<PhoneWatching>(frame, proof, PhoneWatchingReply, Vec::new())
}
