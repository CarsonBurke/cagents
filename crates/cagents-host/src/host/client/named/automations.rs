//! Automations and the panes their runs open.
//!
//! These replies are JSON text, so an older client reads a field added since
//! as one it can ignore. A new value of a field isn't: [`as_known_to`] leaves
//! those out for it.

use super::*;
use crate::{
    automations::{Response, When},
    terminal_ipc::{STEWARD_QUEUE, capabilities::Capability, encoding_for},
};

/// Which of the triggers a client knows, by its protocol and what it says it
/// can do.
#[derive(Clone, Copy)]
struct Knows {
    protocol: u16,
    bots: bool,
    new_candidates: bool,
}

impl Knows {
    fn of(protocol: u16, negotiated: Capabilities) -> Self {
        Self {
            protocol,
            bots: negotiated.contains(Capability::BotAutomations),
            new_candidates: negotiated.contains(Capability::NewCandidates),
        }
    }

    fn trigger(self, when: &When) -> bool {
        match when {
            When::External { .. } | When::ShellCommand { .. } => self.bots,
            When::StewardQueue { .. } => self.protocol >= STEWARD_QUEUE,
            When::NewCandidates { .. } => self.new_candidates,
            _ => true,
        }
    }
}

/// What a client that `knows` some triggers can read of `response`: a
/// list without what it doesn't know starts an automation, and nothing about
/// such an automation alone.
fn as_known_to(knows: Knows, mut response: Response) -> Result<Response, ProtocolError> {
    let unknown_definition = |definition: &crate::automations::Definition| {
        definition.all_triggers().any(|when| !knows.trigger(when))
            || (!knows.bots && !definition.bot.extra_triggers.is_empty())
    };
    let alone = match &mut response {
        Response::Listed(automations) => {
            for automation in automations {
                automation.event.take_if(|when| !knows.trigger(when));
                automation.other_triggers.retain(|when| knows.trigger(when));
            }
            false
        }
        Response::Automation(automation) => unknown_definition(&automation.definition),
        Response::Proposal(proposal) => {
            unknown_definition(&proposal.definition) || unknown_definition(&proposal.requested)
        }
        Response::Detail(detail) => unknown_definition(&detail.definition),
        _ => false,
    };
    if alone {
        return Err(needs_newer_peer());
    }
    Ok(response)
}

/// Replies as the client's protocol names what started a run.
fn automation_reply<R: Operation>(
    frame: &NamedEnvelope,
    proof: &HostSessionProof,
    payload: R::Reply,
    extras: Vec<ServerMessage>,
) -> Result<(NamedEnvelope, Vec<ServerMessage>), ProtocolError> {
    encoding_for(frame.version, || reply::<R>(frame, proof, payload, extras))
}

pub(super) fn for_chat(
    host: &SharedHost,
    client_id: ClientId,
    frame: &NamedEnvelope,
    proof: &HostSessionProof,
) -> Result<(NamedEnvelope, Vec<ServerMessage>), ProtocolError> {
    let request = payload::<ChatAutomations>(frame)?;
    let gate = control_gate(host);
    let _shared = gate.shared();
    // Admitted as the baseline automation listing is.
    admit_shared_request(
        host,
        client_id,
        &ClientRequest::Automation {
            authority: request.authority.clone(),
            operation: crate::automations::Request::List {
                after: None,
                limit: 1,
            },
        },
    )?;
    let related = crate::host::chat_activity::automations(host, &request.authority, request.chat)?;
    reply::<ChatAutomations>(frame, proof, related, Vec::new())
}

pub(super) fn discard_found(
    host: &SharedHost,
    client_id: ClientId,
    frame: &NamedEnvelope,
    proof: &HostSessionProof,
) -> Result<(NamedEnvelope, Vec<ServerMessage>), ProtocolError> {
    let AutomationDiscardFound {
        mut authority,
        id,
        found,
    } = payload(frame)?;
    if authority.presenter().is_none()
        && let Some(presenter) = host.client_standing().presenter(client_id)
    {
        authority.presented_by(presenter);
    }
    let gate = control_gate(host);
    let _shared = gate.shared();
    // Admitted as pausing the bot is.
    admit_shared_request(
        host,
        client_id,
        &ClientRequest::Automation {
            authority: authority.clone(),
            operation: crate::automations::Request::SetEnabled {
                id,
                revision: 0,
                enabled: false,
                confirmed: false,
                shown_command: None,
            },
        },
    )?;
    crate::host::automations::service::discard_found(host, &authority, id, &found)
        .map_err(crate::host::automations::service::Error::into_protocol)?;
    reply::<AutomationDiscardFound>(frame, proof, (), Vec::new())
}

pub(super) fn with_visibility(
    host: &SharedHost,
    client_id: ClientId,
    stream: &UnixStream,
    frame: &NamedEnvelope,
    proof: &HostSessionProof,
) -> Result<(NamedEnvelope, Vec<ServerMessage>), ProtocolError> {
    let AutomationWithVisibility {
        authority,
        mut operation,
        visibility,
    } = frame.decode_payload().map_err(|_| {
        ProtocolError::new(
            ProtocolErrorCode::InvalidRequest,
            "invalid automation visibility request payload",
            false,
        )
    })?;
    if !AutomationWithVisibility::applies_to(&operation) {
        return Err(ProtocolError::new(
            ProtocolErrorCode::InvalidRequest,
            "this automation operation does not carry visibility",
            false,
        ));
    }
    if let Some(definition) = operation.definition_mut() {
        definition.visibility = visibility;
    }
    refuse_unknown_automation(host, &operation, |definition| {
        definition
            .all_triggers()
            .all(|when| when.schedule().is_some())
            && definition.bot.extra_triggers.is_empty()
            && !definition.is_project_agnostic()
    })?;
    crate::host::automations::service::keep_what_older_peers_lack(host, &mut operation);
    let (response, extras) = automation_response(host, client_id, stream, authority, operation)?;
    let response = changes_known_to(Capabilities::default(), response)?;
    if carries_event_definition(&response) {
        return Err(needs_newer_peer());
    }
    automation_reply::<AutomationWithVisibility>(
        frame,
        proof,
        AutomationWithVisibilityReply(response),
        extras,
    )
}

/// What an older peer is told that shows a bot, but would lose some of what
/// starts it by writing it.
const NEEDS_NEWER_TO_CHANGE: &str =
    "This version of cagents can't change a bot with these triggers; update cagents";

/// Refuses an edit of a bot with triggers that its peer takes not to go
/// together: it would write the others off, or leave out which is which.
fn refuse_edit_without_triggers(
    host: &SharedHost,
    operation: &crate::automations::Request,
    negotiated: Capabilities,
) -> Result<(), ProtocolError> {
    if !matches!(operation, crate::automations::Request::Edit { .. })
        || negotiated.contains(Capability::BotTriggers)
    {
        return Ok(());
    }
    let combines = is_unknown_automation(host, operation, |definition| {
        !definition.combines_triggers()
    })?;
    if combines {
        return Err(ProtocolError::new(
            ProtocolErrorCode::InvalidRequest,
            NEEDS_NEWER_TO_CHANGE,
            false,
        ));
    }
    Ok(())
}

fn needs_newer_for_change() -> ProtocolError {
    ProtocolError::new(
        ProtocolErrorCode::InvalidRequest,
        crate::automations::NEEDS_NEWER_FOR_CHANGE,
        false,
    )
}

/// Refuses an approval of a change of a saved bot by a peer that takes every
/// request to be for a new one.
pub(in crate::host::client) fn refuse_unknown_change(
    host: &SharedHost,
    operation: &crate::automations::Request,
    negotiated: Capabilities,
) -> Result<(), ProtocolError> {
    let crate::automations::Request::ResolveProposal {
        id, approved: true, ..
    } = operation
    else {
        return Ok(());
    };
    if negotiated.contains(Capability::BotChanges) {
        return Ok(());
    }
    let registry = crate::host::agent_execution::registry(host)
        .map_err(|error| ProtocolError::new(ProtocolErrorCode::Internal, error, true))?;
    let proposal = registry
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .automation_proposal(*id, None);
    // A missing one is the request's own refusal to give.
    match proposal {
        Ok(Some(proposal)) if proposal.changes.is_some() => Err(needs_newer_for_change()),
        _ => Ok(()),
    }
}

/// `response` as a peer reads it that may not know that an agent can ask to
/// change a saved bot: a list without those requests, and none alone.
pub(in crate::host::client) fn changes_known_to(
    negotiated: Capabilities,
    mut response: Response,
) -> Result<Response, ProtocolError> {
    if negotiated.contains(Capability::BotChanges) {
        return Ok(response);
    }
    match &mut response {
        Response::Proposals(proposals) => proposals.retain(|proposal| proposal.changes.is_none()),
        Response::Proposal(proposal) if proposal.changes.is_some() => {
            return Err(needs_newer_for_change());
        }
        _ => {}
    }
    Ok(response)
}

pub(super) fn json(
    host: &SharedHost,
    client_id: ClientId,
    stream: &UnixStream,
    frame: &NamedEnvelope,
    proof: &HostSessionProof,
    negotiated: Capabilities,
) -> Result<(NamedEnvelope, Vec<ServerMessage>), ProtocolError> {
    let AutomationJson {
        authority,
        mut operation,
    } = frame.decode_payload().map_err(|_| {
        ProtocolError::new(
            ProtocolErrorCode::InvalidRequest,
            "invalid automation request payload",
            false,
        )
    })?;
    refuse_unknown_change(host, &operation, negotiated)?;
    let knows = Knows::of(frame.version, negotiated);
    let supports_bots = knows.bots;
    let is_mutation = matches!(
        operation,
        crate::automations::Request::Edit { .. } | crate::automations::Request::SetEnabled { .. }
    );
    refuse_unknown_automation(host, &operation, |definition| {
        definition.all_triggers().all(|when| knows.trigger(when))
            && (supports_bots
                || (definition.bot.extra_triggers.is_empty()
                    && (!is_mutation || !definition.is_project_agnostic())))
    })?;
    refuse_edit_without_triggers(host, &operation, negotiated)?;
    if !supports_bots {
        crate::host::automations::service::keep_bot_options_for_older_peers(host, &mut operation);
    }
    let (response, extras) = automation_response(host, client_id, stream, authority, operation)?;
    let response = as_known_to(knows, response)?;
    let response = changes_known_to(negotiated, response)?;
    automation_reply::<AutomationJson>(
        frame,
        proof,
        AutomationWithVisibilityReply(response),
        extras,
    )
}

pub(super) fn run_detail(
    host: &SharedHost,
    client_id: ClientId,
    stream: &UnixStream,
    frame: &NamedEnvelope,
    proof: &HostSessionProof,
    negotiated: Capabilities,
) -> Result<(NamedEnvelope, Vec<ServerMessage>), ProtocolError> {
    let AutomationRunDetail { authority, lookup } = payload(frame)?;
    let operation = match lookup {
        AutomationRunLookup::Firing(id) => crate::automations::Request::ShowFiring { id },
        AutomationRunLookup::Run(run) => crate::automations::Request::ShowRun { run },
    };
    let (response, extras) = automation_response(host, client_id, stream, authority, operation)?;
    let knows = Knows::of(frame.version, negotiated);
    let Response::Detail(detail) = as_known_to(knows, response)? else {
        return Err(ProtocolError::new(
            ProtocolErrorCode::Internal,
            "automation run detail request returned an unexpected reply",
            false,
        ));
    };
    automation_reply::<AutomationRunDetail>(frame, proof, AutomationRunDetailReply(detail), extras)
}

pub(super) fn open_pane(
    host: &SharedHost,
    client_id: ClientId,
    frame: &NamedEnvelope,
    proof: &HostSessionProof,
) -> Result<(NamedEnvelope, Vec<ServerMessage>), ProtocolError> {
    let AutomationOpenPane {
        authority,
        agent,
        source,
    } = payload(frame)?;
    if authority.token().is_some() {
        return Err(ProtocolError::new(
            ProtocolErrorCode::PermissionDenied,
            "An agent cannot open an automation pane on the user's behalf",
            false,
        ));
    }
    let gate = control_gate(host);
    let _shared = gate.shared();
    admit_shared_request(
        host,
        client_id,
        &ClientRequest::EditWorkspaceModel {
            edit: crate::workspace_model::ModelEdit::AgentsChanged,
        },
    )?;
    let registry = crate::host::agent_execution::registry(host)
        .map_err(crate::host::automations::service::Error::from)
        .map_err(crate::host::automations::service::Error::into_protocol)?;
    // Fresh-run settlement holds this gate while deciding whether
    // to keep the pane and proving provider teardown.
    let agent_gate = crate::host::agent_execution::agent_gate(host, agent);
    let _agent = agent_gate.lock().unwrap_or_else(|p| p.into_inner());
    let pane = registry
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .open_automation_pane(agent, &source)
        .map_err(crate::host::automations::service::Error::from)
        .map_err(crate::host::automations::service::Error::into_protocol)?;
    crate::host::agent_execution::announce(host, &registry);
    reply::<AutomationOpenPane>(
        frame,
        proof,
        crate::terminal_ipc::named::OpenedPane(pane),
        Vec::new(),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::automations::{PromptScope, Summary, Visibility};

    fn knows(protocol: u16, bots: bool) -> Knows {
        Knows {
            protocol,
            bots,
            new_candidates: false,
        }
    }

    #[test]
    fn only_a_client_that_says_so_is_told_of_a_trigger_for_new_candidates() {
        let when = When::NewCandidates {
            scope: PromptScope::Everywhere,
            schedule: None,
        };
        assert!(!knows(u16::MAX, true).trigger(&when));
        let newer = Knows {
            new_candidates: true,
            ..knows(STEWARD_QUEUE, true)
        };
        assert!(newer.trigger(&when));
    }

    #[test]
    fn a_list_leaves_out_an_event_its_reader_does_not_know() {
        let summary = |event| Summary {
            id: uuid::Uuid::nil(),
            revision: 1,
            name: "Steward".into(),
            provider: crate::agent::Provider::Claude,
            directory: "/work".into(),
            enabled: true,
            next: None,
            active_firing: None,
            last_state: None,
            waiting: None,
            blocked: None,
            paused_because: None,
            failed_because: None,
            trigger_notes: Vec::new(),
            visibility: Visibility::Headless,
            event: Some(event),
            builtin: None,
            command: None,
            pinned: false,
            project_agnostic: false,
            trigger_label: None,
            trigger_count: 0,
            other_triggers: Vec::new(),
            own_channel: false,
            runs_by_hand: None,
            channel: None,
            reuse_agent: None,
        };
        let queue = When::StewardQueue {
            scope: PromptScope::Everywhere,
            at_once: 1,
        };
        let merged = When::PullRequestMerged {
            scope: PromptScope::Everywhere,
        };
        let external = When::External {
            label: Some("wacli-ai".into()),
        };
        let shell = When::ShellCommand {
            command: String::new(),
            interval_seconds: 60,
            timeout_seconds: 30,
        };
        let listed = Response::Listed(vec![
            summary(queue.clone()),
            summary(merged.clone()),
            summary(external.clone()),
            summary(shell.clone()),
        ]);
        let mut several = summary(external.clone());
        several.other_triggers = vec![
            merged.clone(),
            When::NewCandidates {
                scope: PromptScope::Everywhere,
                schedule: None,
            },
        ];
        let known = as_known_to(knows(STEWARD_QUEUE, true), Response::Listed(vec![several]));
        let Ok(Response::Listed(known)) = known else {
            panic!("a list is always answered");
        };
        assert_eq!(known[0].other_triggers, [merged.clone()]);
        let events = |protocol, bots| {
            let Ok(Response::Listed(listed)) = as_known_to(knows(protocol, bots), listed.clone())
            else {
                panic!("a list is always answered");
            };
            listed
                .into_iter()
                .map(|automation| automation.event)
                .collect::<Vec<_>>()
        };
        assert_eq!(
            events(STEWARD_QUEUE - 1, false),
            [None, Some(merged.clone()), None, None]
        );
        assert_eq!(
            events(STEWARD_QUEUE, false),
            [Some(queue.clone()), Some(merged.clone()), None, None]
        );
        assert_eq!(
            events(STEWARD_QUEUE, true),
            [Some(queue), Some(merged), Some(external), Some(shell)]
        );
    }

    #[test]
    fn pre_bot_automations_peer_refuses_extra_triggers_and_can_clear_reuse_and_command() {
        use crate::{
            agent::Provider,
            agent_execution::{Spec, Surface, Target},
            automations::{
                BotOptions, CommandChoice, Definition, DirectoryIdentity, Request, Schedule,
                SchedulePattern, SessionMode,
            },
            host::state::{HostLock, HostState},
            model::{BootId, HostIncarnation, HostSessionId, HostSessionProof, ProjectKind},
            workspace_model::ModelEdit,
        };

        let root = tempfile::tempdir().unwrap();
        let project = root.path().canonicalize().unwrap().join("project");
        std::fs::create_dir(&project).unwrap();
        let mut registry =
            crate::host::model::Registry::at(&root.path().join("model.sqlite3")).unwrap();
        registry
            .apply(&ModelEdit::OpenProject {
                repository: project.clone(),
                name: "Fixture".into(),
                kind: ProjectKind::Folder,
            })
            .unwrap();
        let command = registry
            .create_command(
                uuid::Uuid::new_v4(),
                crate::commands::Definition {
                    name: "Check".into(),
                    description: String::new(),
                    accepts: crate::commands::Accepts::Nothing,
                    input_label: None,
                    prompt: "Run check".into(),
                    variants: vec![crate::commands::Variant {
                        provider: Provider::Claude,
                        model: None,
                        reasoning_effort: None,
                        permission_mode: Some("plan".into()),
                    }],
                    accounts: Default::default(),
                    session: Default::default(),
                },
            )
            .unwrap();
        let base_def = Definition {
            name: "Scheduled Bot".into(),
            prompt: "Run check".into(),
            agent: Spec {
                provider: Provider::Claude,
                account: None,
                target: Target {
                    repository: project.clone(),
                    directory: project.clone(),
                    placement: None,
                },
                surface: Surface::Chat,
                model: None,
                permission_mode: None,
                reasoning_effort: None,
            },
            when: When::Schedule(Schedule {
                pattern: SchedulePattern::Daily { hour: 9, minute: 0 },
                timezone: "UTC".into(),
            }),
            builtin: None,
            bot: BotOptions::default(),
            visibility: Some(Visibility::Headless),
            session_mode: SessionMode::Reuse,
            reuse_minutes: Some(30),
            account_chosen: false,
            command: Some(CommandChoice {
                id: command.id,
                name: command.definition.name.clone(),
                revision: Some(command.revision),
                input: None,
                question: None,
            }),
            precheck: None,
        };
        let identity = DirectoryIdentity {
            device: 1,
            inode: 1,
        };

        // 1. Bot with extra_triggers (ShellCommand / External) must be refused
        // for a pre-BotAutomations AutomationJson peer in as_known_to and
        // refuse_unknown_automation.
        for extra in [
            When::ShellCommand {
                command: "echo hi".into(),
                interval_seconds: 60,
                timeout_seconds: 15,
            },
            When::External {
                label: Some("hook".into()),
            },
        ] {
            let mut def = base_def.clone();
            def.bot.extra_triggers = vec![extra];
            let saved = registry
                .create_automation(def, 100, identity.clone())
                .unwrap();
            assert!(
                as_known_to(
                    knows(STEWARD_QUEUE, false),
                    Response::Automation(Box::new(saved.clone()))
                )
                .is_err(),
                "pre-BotAutomations peer must be refused extra_triggers in Automation reply"
            );
            assert!(
                as_known_to(
                    knows(STEWARD_QUEUE, true),
                    Response::Automation(Box::new(saved))
                )
                .is_ok()
            );
        }

        // 2. Pinned scheduled bot with reuse_minutes + command: an older
        // AutomationJson peer (without BotAutomations) clearing reuse_minutes
        // and command must succeed while keeping bot.pinned intact.
        let mut pinned_def = base_def.clone();
        pinned_def.bot.pinned = true;
        let pinned = registry
            .create_automation(pinned_def, 100, identity.clone())
            .unwrap();

        let mut extra_def = base_def.clone();
        extra_def.bot.extra_triggers = vec![When::ShellCommand {
            command: "echo hi".into(),
            interval_seconds: 60,
            timeout_seconds: 15,
        }];
        let with_extra = registry
            .create_automation(extra_def, 100, identity.clone())
            .unwrap();
        let mut mixed = with_extra.definition.clone();
        mixed
            .add_trigger(When::PullRequestMerged {
                scope: crate::automations::PromptScope::Project,
            })
            .unwrap();
        let mixed = registry.create_automation(mixed, 120, identity).unwrap();

        let mut state = HostState::new(HostSessionProof {
            host_session_id: HostSessionId::new("older-json-peer-fixture"),
            boot_id: BootId::new("boot"),
            host_incarnation: HostIncarnation::new("incarnation"),
        });
        state.install_model(registry);
        let host = Arc::new(HostLock::new(state));

        // Pre-BotAutomations peer is refused Show/Edit/SetEnabled on extra_triggers bot.
        for op in [
            Request::Show { id: with_extra.id },
            Request::SetEnabled {
                id: with_extra.id,
                revision: with_extra.revision,
                enabled: true,
                confirmed: true,
                shown_command: None,
            },
        ] {
            assert!(
                refuse_unknown_automation(&host, &op, |def| {
                    def.all_triggers()
                        .all(|when| knows(STEWARD_QUEUE, false).trigger(when))
                        && def.bot.extra_triggers.is_empty()
                })
                .is_err()
            );
        }

        // One that knows bots, but not that any triggers go together, may turn
        // such a bot on and off, but not write it.
        let edit = |bot: &crate::automations::Automation| Request::Edit {
            id: bot.id,
            revision: bot.revision,
            definition: bot.definition.clone(),
        };
        let newer = Capabilities::supported();
        let older = newer.without(Capability::BotTriggers);
        let refused = refuse_edit_without_triggers(&host, &edit(&mixed), older).unwrap_err();
        assert_eq!(refused.message, NEEDS_NEWER_TO_CHANGE);
        assert!(refuse_edit_without_triggers(&host, &edit(&mixed), newer).is_ok());
        assert!(refuse_edit_without_triggers(&host, &edit(&with_extra), older).is_ok());
        let show = Request::Show { id: mixed.id };
        assert!(refuse_edit_without_triggers(&host, &show, older).is_ok());

        // Pre-BotAutomations AutomationJson edit clearing reuse_minutes and
        // command keeps bot.pinned without restoring reuse_minutes or command.
        let mut edited_def = base_def;
        edited_def.reuse_minutes = None;
        edited_def.command = None;
        edited_def.bot = BotOptions::default();
        let mut op = Request::Edit {
            id: pinned.id,
            revision: pinned.revision,
            definition: edited_def,
        };
        crate::host::automations::service::keep_bot_options_for_older_peers(&host, &mut op);
        let Request::Edit { definition, .. } = op else {
            unreachable!()
        };
        assert!(definition.bot.pinned, "bot.pinned must be preserved");
        assert_eq!(
            definition.reuse_minutes, None,
            "AutomationJson peer must be able to clear reuse_minutes"
        );
        assert_eq!(
            definition.command, None,
            "AutomationJson peer must be able to clear command"
        );
    }
}
