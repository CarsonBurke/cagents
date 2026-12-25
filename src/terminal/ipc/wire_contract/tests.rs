use super::*;
use crate::terminal_ipc::{
    ClientEnvelope, ClientRequest, OLDEST_PROTOCOL, PROTOCOL_VERSION, ServerEnvelope,
    ServerMessage, ServerResponse, decoding_from, encoding_for,
};

mod operations;

const RECORD: &str = "CAGENTS_RECORD_WIRE_FORMAT";

fn traced() -> Shapes {
    Shapes::trace::<ClientEnvelope, ServerEnvelope>().unwrap_or_else(|error| panic!("{error}"))
}

#[test]
fn candidate_steward_trigger_downgrades_to_manual_before_protocol_318() {
    use crate::{automations::Trigger, candidates::StewardMode};

    let attempt = uuid::Uuid::from_u128(42);
    let candidate = uuid::Uuid::from_u128(99);
    let trigger = Trigger::RetiredCandidateSteward {
        attempt,
        candidate,
        mode: StewardMode::Merge,
    };
    let older = encoding_for(AUTOMATION_STEWARD - 1, || postcard::to_stdvec(&trigger)).unwrap();
    assert_eq!(
        postcard::from_bytes::<Trigger>(&older).unwrap(),
        Trigger::Manual { request: attempt }
    );
    let current = encoding_for(AUTOMATION_STEWARD, || postcard::to_stdvec(&trigger)).unwrap();
    assert_eq!(postcard::from_bytes::<Trigger>(&current).unwrap(), trigger);
}

#[test]
fn a_steward_queue_trigger_reads_as_run_by_hand_before_its_protocol() {
    use crate::automations::Trigger;

    let attempt = uuid::Uuid::from_u128(42);
    let trigger = Trigger::StewardQueue {
        attempt,
        work: "fix/quota".into(),
        pull_request: None,
        mode: crate::candidates::steward::Mode::Merge,
    };
    let older = encoding_for(STEWARD_QUEUE - 1, || postcard::to_stdvec(&trigger)).unwrap();
    assert_eq!(
        postcard::from_bytes::<Trigger>(&older).unwrap(),
        Trigger::Manual { request: attempt }
    );
    // As JSON text inside a reply by name, too.
    let text = encoding_for(STEWARD_QUEUE - 1, || serde_json::to_string(&trigger)).unwrap();
    assert_eq!(
        serde_json::from_str::<Trigger>(&text).unwrap(),
        Trigger::Manual { request: attempt }
    );
    let current = encoding_for(STEWARD_QUEUE, || postcard::to_stdvec(&trigger)).unwrap();
    assert_eq!(postcard::from_bytes::<Trigger>(&current).unwrap(), trigger);
}

#[test]
fn a_confirmed_empty_transcript_reports_ordinary_coverage_to_an_older_peer() {
    use crate::work::TranscriptCoverage;

    for (partial, legacy) in [
        (false, TranscriptCoverage::Complete),
        (true, TranscriptCoverage::Partial),
    ] {
        let empty = TranscriptCoverage::Empty { partial };
        let bytes = postcard::to_stdvec(&empty).unwrap();
        assert_eq!(
            postcard::from_bytes::<TranscriptCoverage>(&bytes).unwrap(),
            empty
        );
        let bytes = encoding_for(297, || postcard::to_stdvec(&empty)).unwrap();
        assert_eq!(bytes, postcard::to_stdvec(&legacy).unwrap());
    }
}

/// Read the leading discriminant of a postcard enum.
fn variant_index(value: &impl serde::Serialize) -> u32 {
    let encoded = postcard::to_stdvec(value).unwrap();
    postcard::take_from_bytes::<u32>(&encoded).unwrap().0
}

#[test]
fn terminal_scheduled_time_round_trips_only_when_the_peer_supports_it() {
    use crate::agent::{Activity, ActivityState, Provider};

    let saved = Activity {
        last_scheduled_at: Some(1_796_791_080_887),
        ..Activity::new(Provider::Claude, ActivityState::Idle)
    };
    for protocol in [TERMINAL_SCHEDULED_RUNS - 1, TERMINAL_SCHEDULED_RUNS] {
        // An activity is followed by other fields inside terminal frames.
        // Including another value catches a misplaced trailing field.
        let bytes = encoding_for(protocol, || postcard::to_stdvec(&(saved, 7u32))).unwrap();
        let (actual, following): (Activity, u32) =
            decoding_from(protocol, || postcard::from_bytes(&bytes)).unwrap();
        assert_eq!(following, 7);
        assert_eq!(actual.provider, saved.provider);
        assert_eq!(actual.state, saved.state);
        assert_eq!(
            actual.last_scheduled_at,
            saved
                .last_scheduled_at
                .filter(|_| protocol == TERMINAL_SCHEDULED_RUNS),
        );
    }
}

#[test]
fn an_editor_panes_line_reaches_only_a_peer_that_reads_it() {
    use crate::{
        model::{CardId, CardKind, LineReveal, ProjectId, RepositoryView},
        workspace_model::views::Pane,
    };

    let reveal = LineReveal {
        line: 12,
        request: uuid::Uuid::new_v4(),
    };
    let pane = Pane {
        id: CardId::new(),
        title: "lib.rs".into(),
        user_title: None,
        agent_title: None,
        pending_terminal_start: false,
        width_fraction: 0.5,
        kind: CardKind::Repository(RepositoryView {
            project: ProjectId::from_uuid(uuid::Uuid::nil()),
            repository: "/repo/.git".into(),
            worktree: "/repo".into(),
            selected_file: Some("src/lib.rs".into()),
            reveal: Some(reveal),
        }),
        scope: None,
    };
    for protocol in [FILE_OPENS - 1, FILE_OPENS] {
        // A pane is followed by other fields inside a view, so a misplaced
        // trailing field shows in the value after it.
        let bytes = encoding_for(protocol, || postcard::to_stdvec(&(&pane, 7u32))).unwrap();
        let (actual, following): (Pane, u32) =
            decoding_from(protocol, || postcard::from_bytes(&bytes)).unwrap();
        assert_eq!(following, 7);
        let mut expected = pane.clone();
        if protocol < FILE_OPENS {
            // An older window still opens the file, at its top.
            let CardKind::Repository(view) = &mut expected.kind else {
                unreachable!()
            };
            view.reveal = None;
        }
        assert_eq!(actual, expected, "protocol {protocol}");
    }
}

#[test]
fn workspace_delta_requests_and_receipts_round_trip_as_framed_messages() {
    use crate::{
        model::{CardId, ChannelId, HostSessionProof},
        terminal_ipc::{read_frame, write_frame},
        workspace_model::{
            ModelEdit,
            delta::{EditEffects, EditReceipt, ViewRevision},
            views::{Change, Scope},
        },
    };

    let scope = Scope::Channel(ChannelId::new());
    let closed = CardId::new();
    let edit = ModelEdit::ChangeView {
        scope: scope.clone(),
        expected_revision: 7,
        operation: uuid::Uuid::new_v4(),
        change: Change::Remove { id: closed },
    };
    let proof = HostSessionProof {
        host_session_id: "workspace-wire".into(),
        boot_id: "boot".into(),
        host_incarnation: "incarnation".into(),
    };
    for request in [
        ClientRequest::ReadWorkspaceMetadata {
            query: crate::workspace_model::metadata::Query::Identity,
        },
        ClientRequest::ReadWorkspaceMetadata {
            query: crate::workspace_model::metadata::Query::Projects,
        },
        ClientRequest::ReadWorkspaceMetadata {
            query: crate::workspace_model::metadata::Query::Agents,
        },
        ClientRequest::ReadWorkspaceMetadata {
            query: crate::workspace_model::metadata::Query::AgentLabels,
        },
        ClientRequest::ReadWorkspaceMetadata {
            query: crate::workspace_model::metadata::Query::Sequence,
        },
        ClientRequest::ReadWorkspaceSnapshot,
        ClientRequest::ReadWorkspaceView {
            scope: scope.clone(),
        },
        ClientRequest::ApplyWorkspaceEdit { edit },
    ] {
        let mut frame = Vec::new();
        write_frame(
            &mut frame,
            &ClientEnvelope {
                version: PROTOCOL_VERSION,
                request_id: 41,
                proof: Some(proof.clone()),
                request: request.clone(),
            },
        )
        .unwrap();
        let decoded: ClientEnvelope = read_frame(&mut frame.as_slice()).unwrap().unwrap();
        assert_eq!(decoded.request, request);
        assert_eq!(decoded.request_id, 41);
        assert_eq!(decoded.version, PROTOCOL_VERSION);
        assert_eq!(decoded.proof, Some(proof.clone()));
    }

    use crate::workspace_model::metadata::Reply;
    let identity = uuid::Uuid::new_v4();
    for metadata in [
        Reply::Identity(identity),
        Reply::Projects {
            identity,
            projects: vec![],
        },
        Reply::Agents {
            identity,
            agents: vec![],
        },
        Reply::AgentLabels {
            identity,
            labels: vec![(
                crate::model::AgentId::new(),
                "reviewer · Review the one-row cards".into(),
            )],
        },
        Reply::Sequence {
            identity,
            sequence: 12,
        },
    ] {
        let mut frame = Vec::new();
        write_frame(
            &mut frame,
            &ServerEnvelope {
                version: PROTOCOL_VERSION,
                request_id: Some(41),
                proof: proof.clone(),
                message: ServerMessage::Response {
                    response: ServerResponse::WorkspaceMetadata(metadata.clone()),
                },
            },
        )
        .unwrap();
        let decoded: ServerEnvelope = read_frame(&mut frame.as_slice()).unwrap().unwrap();
        assert_eq!(decoded.proof, proof);
        assert_eq!(decoded.request_id, Some(41));
        let ServerMessage::Response {
            response: ServerResponse::WorkspaceMetadata(decoded),
        } = decoded.message
        else {
            panic!("metadata response")
        };
        assert_eq!(decoded, metadata);
    }

    let receipt = EditReceipt {
        identity: uuid::Uuid::new_v4(),
        sequence: 12,
        effects: EditEffects {
            views: vec![ViewRevision {
                scope,
                before: Some(7),
                after: Some(12),
            }],
            closed: vec![closed],
            ..Default::default()
        },
    };
    let mut frame = Vec::new();
    write_frame(
        &mut frame,
        &ServerEnvelope {
            version: PROTOCOL_VERSION,
            request_id: Some(41),
            proof,
            message: ServerMessage::Response {
                response: ServerResponse::WorkspaceEdit(receipt.clone()),
            },
        },
    )
    .unwrap();
    let decoded: ServerEnvelope = read_frame(&mut frame.as_slice()).unwrap().unwrap();
    assert_eq!(decoded.version, PROTOCOL_VERSION);
    assert_eq!(decoded.request_id, Some(41));
    let ServerMessage::Response {
        response: ServerResponse::WorkspaceEdit(decoded),
    } = decoded.message
    else {
        panic!("a correlated workspace delta receipt was expected");
    };
    assert_eq!(decoded, receipt);
}

#[test]
fn this_protocols_wire_format_is_recorded() {
    let current = traced();
    if std::env::var_os(RECORD).is_some() {
        // Written to the checkout the test ran in; scripts/cargo-gate brings
        // it back from a build host's copy. Printed as well, for a runner
        // that does not.
        let path = fixture(PROTOCOL_VERSION);
        let text = serde_json::to_string_pretty(&current).unwrap() + "\n";
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, &text).unwrap();
        println!("{RECORD} {}\n{text}{RECORD} end", path.display());
        return;
    }
    let recorded = recorded(PROTOCOL_VERSION);
    // The older-client proof uses this key when omitting newer card fields.
    assert!(current.containers.contains_key("cagents::work::Item"));
    let mut changed = differences(
        &recorded,
        &current,
        Vec::new(),
        Vec::new(),
        Vec::new(),
        Vec::new(),
        Vec::new(),
    );
    changed.extend(differences(
        &current,
        &recorded,
        Vec::new(),
        Vec::new(),
        Vec::new(),
        Vec::new(),
        Vec::new(),
    ));
    assert!(
        changed.is_empty(),
        "the wire format differs from protocol {PROTOCOL_VERSION}'s recording. Postcard is \
         positional, so bump PROTOCOL_VERSION, record the new protocol with {RECORD}=1, and \
         prove or retire each OlderClient:\n{}",
        changed.join("\n")
    );
    // `differences` ignores type names, but the exceptions made for older
    // clients are looked up by them, and the daemon's proof reads this
    // recording rather than the types.
    let names = |shapes: &Shapes| shapes.containers.keys().cloned().collect::<BTreeSet<_>>();
    assert!(
        recorded == current,
        "the wire format is unchanged, but protocol {PROTOCOL_VERSION}'s recording names its \
         types differently. Record it again with {RECORD}=1; PROTOCOL_VERSION stays. Only one \
         of the two has: {:?}",
        names(&recorded)
            .symmetric_difference(&names(&current))
            .collect::<Vec<_>>()
    );
}

/// The lifecycle contract with a source of `protocol`: the frozen variants,
/// those its protocol added, and the unsolicited chat events it already sends.
fn selected_for(protocol: u16) -> Vec<(&'static str, Vec<&'static str>)> {
    let mut selected = crate::update::source::LIFECYCLE_VARIANTS
        .iter()
        .map(|(container, variants)| (*container, variants.to_vec()))
        .collect::<Vec<_>>();
    for &(container, variant, since) in crate::update::source::LIFECYCLE_SINCE
        .iter()
        .chain(crate::update::source::UNSOLICITED_SINCE)
    {
        if protocol < since {
            continue;
        }
        match selected.iter_mut().find(|(name, _)| *name == container) {
            Some((_, variants)) => variants.push(variant),
            None => selected.push((container, vec![variant])),
        }
    }
    selected
}

/// Compare lifecycle and inspection in both directions: unlike general older
/// clients, nested enums may neither add nor remove variants. Both envelope
/// headers are included, so proof fields and request correlation stay frozen.
/// A variant in `restated` is sent to that older side as one it knows, so it
/// is neither an addition it can't decode nor a removal.
fn lifecycle_differences(
    older: &Shapes,
    current: &Shapes,
    restated: &[(&'static str, &'static str)],
    selected: &[(&'static str, Vec<&'static str>)],
) -> Vec<String> {
    decoding_lifecycle_differences(older, current, restated, &[], selected)
}

/// As [`lifecycle_differences`], where this side decodes the older side's
/// messages without `decoded` fields.
fn decoding_lifecycle_differences(
    older: &Shapes,
    current: &Shapes,
    restated: &[(&'static str, &'static str)],
    decoded: &[(&'static str, &'static str)],
    selected: &[(&'static str, Vec<&'static str>)],
) -> Vec<String> {
    let mut changed = Vec::new();
    for (reversed, (older, current)) in [(false, (older, current)), (true, (current, older))] {
        let mut comparison = Comparison {
            older,
            current,
            gated: Vec::new(),
            refused: Vec::new(),
            restated: restated.to_vec(),
            // Compared the other way round, `older` is this side's types.
            decoded_without: if reversed {
                decoded.to_vec()
            } else {
                Vec::new()
            },
            requests_decoded_without: Vec::new(),
            // This side writes its requests to the older daemon without the
            // fields it restates for it.
            request_without: restated.to_vec(),
            selected: selected.to_vec(),
            visited: BTreeSet::new(),
            differences: Vec::new(),
        };
        comparison.shape(
            Direction::Request,
            &older.client,
            &current.client,
            "ClientEnvelope",
        );
        comparison.shape(
            Direction::Reply,
            &older.server,
            &current.server,
            "ServerEnvelope",
        );
        changed.extend(comparison.differences);
    }
    changed
}

#[test]
fn every_current_client_update_source_preserves_the_frozen_lifecycle_and_inspector_wire_format() {
    let current = traced();
    let current_recording = recorded(PROTOCOL_VERSION);
    for protocol in crate::update::source::protocols() {
        let older = recorded(protocol);
        let restated = restated_for(protocol);
        let decoded = decoded_for(protocol);
        let selected = selected_for(protocol);
        let mut changed = decoding_lifecycle_differences(
            &older,
            &current_recording,
            &restated,
            &decoded,
            &selected,
        );
        // Also compare actual Rust types: regenerating the current fixture
        // cannot bless an incompatible change to an admitted source's subset.
        changed.extend(decoding_lifecycle_differences(
            &older, &current, &restated, &decoded, &selected,
        ));
        assert!(
            changed.is_empty(),
            "update source protocol {protocol} no longer has this build's frozen lifecycle and inspector wire format:\n{}",
            changed.join("\n")
        );
    }
}

/// What this build and one of `protocol` would misread of each other, over the
/// whole wire: a daemon serves the clients before it in their own number.
fn range_differences(older: &Shapes, current: &Shapes, protocol: u16) -> Vec<String> {
    decoding_lifecycle_differences(
        older,
        current,
        &restated_for(protocol),
        &decoded_for(protocol),
        &[],
    )
}

#[test]
fn every_protocol_in_the_range_is_read_in_both_directions() {
    let current = traced();
    let recordings = (OLDEST_PROTOCOL..=PROTOCOL_VERSION)
        .filter(|&protocol| fixture(protocol).is_file())
        .collect::<Vec<_>>();
    assert_eq!(
        recordings.first(),
        Some(&OLDEST_PROTOCOL),
        "keep the recording of OLDEST_PROTOCOL: its clients are served in full"
    );
    for protocol in recordings {
        let older = recorded(protocol);
        let mut differences = range_differences(&older, &current, protocol);
        // What the client sends, too: a field this build leaves out for it has
        // to be read as absent from it.
        differences.extend(older_client_differences(
            &older,
            &current,
            protocol,
            Vec::new(),
            Vec::new(),
        ));
        assert!(
            differences.is_empty(),
            "protocol {protocol} is in the range this build serves (OLDEST_PROTOCOL), \
             and would misread it. Add a request, reply or notification by name instead of as a \
             variant, and leave an added field out for older peers, in both directions (see \
             peer_encoding.rs). Only if no release speaks {OLDEST_PROTOCOL}, raise \
             OLDEST_PROTOCOL:\n{}",
            differences.join("\n")
        );
    }
}

/// The oldest protocol of the range is one a release speaks, or no release
/// speaks the range yet.
#[test]
fn the_range_reaches_back_to_every_release_that_has_it() {
    // 0.2.19 is the last release without a range.
    const LAST_WITHOUT: u16 = 318;
    let released = crate::update::source::RELEASED_SOURCES
        .iter()
        .map(|source| source.protocol)
        .filter(|&protocol| protocol > LAST_WITHOUT)
        .min();
    assert!(
        released.is_none_or(|released| OLDEST_PROTOCOL <= released),
        "a release speaks protocol {released:?}, so OLDEST_PROTOCOL has to stay there"
    );
}

#[test]
fn the_range_admits_no_new_variant_and_no_unanswered_field() {
    let baseline = recorded(PROTOCOL_VERSION);
    let key = |name: &str| {
        baseline
            .containers
            .keys()
            .find(|key| short(key) == name)
            .unwrap()
            .clone()
    };
    for name in ["ClientRequest", "ServerMessage", "ServerResponse"] {
        let mut next = baseline.clone();
        let Container::Enum(variants) = next.containers.get_mut(&key(name)).unwrap() else {
            panic!("{name} must be an enum");
        };
        variants.push(("Later".into(), Some(Fields::Unit)));
        assert!(
            !range_differences(&baseline, &next, PROTOCOL_VERSION).is_empty(),
            "a variant added to {name}"
        );
    }
    let mut next = baseline.clone();
    let Container::Struct(fields) = next.containers.get_mut("cagents::chat::Snapshot").unwrap()
    else {
        panic!("a chat snapshot must be a struct");
    };
    fields.push(("later".into(), Shape::Bool));
    assert!(!range_differences(&baseline, &next, PROTOCOL_VERSION).is_empty());
}

/// Only a field marked as read as absent may be missing from what an older
/// source answers: one this build is merely sent without still fails.
#[test]
fn an_older_source_may_omit_only_the_fields_read_as_absent() {
    let current = traced();
    let protocol = crate::update::source::protocols()
        .find(|&protocol| protocol < HISTORY_EXTENTS)
        .unwrap();
    let older = recorded(protocol);
    let restated = restated_for(protocol);
    let selected = selected_for(protocol);
    assert!(
        decoding_lifecycle_differences(
            &older,
            &current,
            &restated,
            &decoded_for(protocol),
            &selected
        )
        .is_empty()
    );
    let decoded: Vec<_> = decoded_for(protocol)
        .into_iter()
        .filter(|field| *field != ("cagents::chat::Snapshot", "history"))
        .collect();
    let unmarked = decoding_lifecycle_differences(&older, &current, &restated, &decoded, &selected);
    assert!(
        unmarked
            .iter()
            .any(|difference| difference.contains("history") || difference.contains("snapshot")),
        "{unmarked:?}"
    );
}

#[test]
fn inspector_proof_detects_each_request_response_and_reachable_history_change() {
    // Every admitted Current source must prove the inspector as well as
    // lifecycle control. These mutations catch narrowing the subset.
    for protocol in crate::update::source::protocols() {
        let baseline = recorded(protocol);
        for (container, names) in [
            (
                "ClientRequest",
                &[
                    "ChatStart",
                    "ResolveUpgradeChat",
                    "ChatVisibility",
                    "ChatRead",
                    "StartupState",
                ][..],
            ),
            (
                "ServerResponse",
                &[
                    "accepted",
                    "chat_snapshot",
                    "upgrade_chat_resolved",
                    "startup_state",
                ][..],
            ),
        ] {
            let key = baseline
                .containers
                .keys()
                .find(|key| short(key) == container)
                .unwrap();
            for name in names {
                let mut changed = baseline.clone();
                let Container::Enum(variants) = changed.containers.get_mut(key).unwrap() else {
                    panic!()
                };
                let index = variants
                    .iter()
                    .position(|(variant, _)| variant == name)
                    .unwrap();
                variants.swap(index, index - 1);
                assert!(
                    !lifecycle_differences(&baseline, &changed, &[], &selected_for(protocol))
                        .is_empty(),
                    "protocol {protocol}: inspector variant {name} must be frozen"
                );
            }
        }

        let mut changed = baseline.clone();
        let Container::Struct(fields) = changed
            .containers
            .get_mut("cagents::chat::Snapshot")
            .unwrap()
        else {
            panic!()
        };
        fields.push(("future_history_field".into(), Shape::Bool));
        assert!(
            !lifecycle_differences(&baseline, &changed, &[], &selected_for(protocol)).is_empty()
        );
    }
}

#[test]
fn readiness_proof_detects_startup_phase_variants_and_nested_payload_changes() {
    for protocol in crate::update::source::protocols() {
        let baseline = recorded(protocol);
        let key = baseline
            .containers
            .keys()
            .find(|key| short(key) == "StartupState")
            .unwrap();
        for mutation in [
            "variant_position",
            "new_phase",
            "restoring_count",
            "retained_detail",
        ] {
            let mut changed = baseline.clone();
            let Container::Enum(variants) = changed.containers.get_mut(key).unwrap() else {
                panic!("StartupState must be an enum");
            };
            match mutation {
                "variant_position" => variants.swap(0, 1),
                "new_phase" => variants.push(("future_phase".into(), Some(Fields::Unit))),
                "restoring_count" | "retained_detail" => {
                    let name = if mutation == "restoring_count" {
                        "restoring"
                    } else {
                        "retained"
                    };
                    let (_, Some(Fields::Struct(fields))) = variants
                        .iter_mut()
                        .find(|(variant, _)| variant == name)
                        .unwrap()
                    else {
                        panic!("{name} must retain its named payload");
                    };
                    fields.push(("incompatible_readiness_field".into(), Shape::Bool));
                }
                _ => unreachable!(),
            }
            assert!(
                !lifecycle_differences(&baseline, &changed, &[], &selected_for(protocol))
                    .is_empty(),
                "protocol {protocol}: readiness mutation {mutation} must be rejected"
            );
        }
    }
}

#[test]
fn lifecycle_proof_detects_variant_positions_and_reachable_payload_changes() {
    let baseline = recorded(128);
    let selected = selected_for(128);
    let key = |name: &str| {
        baseline
            .containers
            .keys()
            .find(|key| short(key) == name)
            .unwrap()
            .clone()
    };
    let mut changed = baseline.clone();
    let Container::Enum(variants) = changed.containers.get_mut(&key("ClientRequest")).unwrap()
    else {
        panic!()
    };
    variants.swap(0, 1);
    assert!(!lifecycle_differences(&baseline, &changed, &[], &selected).is_empty());

    let mut changed = baseline.clone();
    let Container::Struct(fields) = changed.containers.get_mut(&key("DaemonImpact")).unwrap()
    else {
        panic!()
    };
    fields.push(("future_field".into(), Shape::Bool));
    assert!(!lifecycle_differences(&baseline, &changed, &[], &selected).is_empty());

    let mut changed = baseline.clone();
    let Container::Enum(variants) = changed.containers.get_mut(&key("Disposition")).unwrap() else {
        panic!()
    };
    variants.push(("future_variant".into(), Some(Fields::Unit)));
    assert!(!lifecycle_differences(&baseline, &changed, &[], &selected).is_empty());

    // The newer daemon can evolve unrelated agent operations independently.
    let mut changed = baseline.clone();
    let Container::Enum(variants) = changed
        .containers
        .get_mut("cagents::agent_execution::Reply")
        .unwrap()
    else {
        panic!()
    };
    variants.push(("unrelated_variant".into(), Some(Fields::Unit)));
    assert!(lifecycle_differences(&baseline, &changed, &[], &selected).is_empty());
}

#[test]
fn lifecycle_proof_covers_the_unsolicited_chat_events_a_source_already_sends() {
    let baseline = recorded(173);
    let mut changed = baseline.clone();
    let key = changed
        .containers
        .keys()
        .find(|key| short(key) == "ServerMessage")
        .unwrap()
        .clone();
    let Container::Enum(variants) = changed.containers.get_mut(&key).unwrap() else {
        panic!()
    };
    assert_eq!(variants.pop().unwrap().0, "chat_agent_addresses");
    assert!(!lifecycle_differences(&baseline, &changed, &[], &selected_for(173)).is_empty());
    // A source from before it never sends it.
    assert!(lifecycle_differences(&baseline, &changed, &[], &selected_for(172)).is_empty());
}

/// How a provider addresses a chat's subagents travels beside its snapshot,
/// whose layout every admitted update source shares. A source daemon from
/// before its introduction cannot send it.
/// Sources since then send it, and the lifecycle proof compares it.
#[test]
fn agent_addresses_are_beyond_every_older_source_recording() {
    let addresses = ServerMessage::ChatAgentAddresses {
        chat_id: crate::model::TerminalId::new(),
        addresses: Vec::new(),
    };
    const AGENT_ADDRESSES_SINCE: u16 = 173;
    assert!(crate::update::source::UNSOLICITED_SINCE.contains(&(
        "ServerMessage",
        "chat_agent_addresses",
        AGENT_ADDRESSES_SINCE
    )));
    let index = variant_index(&addresses);
    // It was appended when introduced; later protocols may append more.
    assert_eq!(
        index + 1,
        variant_count(&recorded(AGENT_ADDRESSES_SINCE), "ServerMessage")
    );
    let older =
        crate::update::source::protocols().filter(|&protocol| protocol < AGENT_ADDRESSES_SINCE);
    for protocol in older {
        assert!(
            variant_count(&recorded(protocol), "ServerMessage") <= index,
            "protocol {protocol} already had a message at its position"
        );
    }
}

/// Only a window watching notifications is told a project's automation
/// requests changed. Update sources do not watch them; recordings before
/// protocol 178 have no message at its position.
#[test]
fn automation_request_changes_are_beyond_recordings_before_their_introduction() {
    let changed = ServerMessage::AutomationProposalsChanged {
        repository: "/fixture".into(),
    };
    let index = variant_index(&changed);
    const AUTOMATION_REQUEST_CHANGES_SINCE: u16 = 178;
    assert_eq!(
        index + 1,
        variant_count(&recorded(AUTOMATION_REQUEST_CHANGES_SINCE), "ServerMessage")
    );
    let older = crate::update::source::protocols()
        .filter(|&protocol| protocol < AUTOMATION_REQUEST_CHANGES_SINCE);
    for protocol in older {
        assert!(
            variant_count(&recorded(protocol), "ServerMessage") <= index,
            "protocol {protocol} already had a message at its position"
        );
    }
}

#[test]
fn active_models_are_beyond_every_older_source_recording() {
    let model = ServerMessage::ChatActiveModel {
        chat_id: crate::model::TerminalId::new(),
        revision: 1,
        model: None,
    };
    const ACTIVE_MODELS_SINCE: u16 = 182;
    // The protocol 182 recording had 22 ServerMessage variants.
    const SERVER_MESSAGES_AT_INTRODUCTION: u32 = 22;
    assert!(crate::update::source::UNSOLICITED_SINCE.contains(&(
        "ServerMessage",
        "chat_active_model",
        ACTIVE_MODELS_SINCE
    )));
    let index = variant_index(&model);
    assert_eq!(index + 1, SERVER_MESSAGES_AT_INTRODUCTION);
    let older =
        crate::update::source::protocols().filter(|&protocol| protocol < ACTIVE_MODELS_SINCE);
    for protocol in older {
        assert!(
            variant_count(&recorded(protocol), "ServerMessage") <= index,
            "protocol {protocol} already had a message at its position"
        );
    }
}

#[test]
fn attachment_worker_metadata_is_beyond_older_sources() {
    let marker = ServerMessage::TerminalWorker {
        terminal_id: crate::model::TerminalId::new(),
        instance: uuid::Uuid::new_v4(),
    };
    let index = variant_index(&marker);
    // The protocol 183 recording had 23 ServerMessage variants.
    const SERVER_MESSAGES_AT_INTRODUCTION: u32 = 23;
    assert_eq!(index + 1, SERVER_MESSAGES_AT_INTRODUCTION);
    assert!(crate::update::source::UNSOLICITED_SINCE.contains(&(
        "ServerMessage",
        "terminal_worker",
        183
    )));
    for protocol in crate::update::source::protocols().filter(|protocol| *protocol < 183) {
        assert!(variant_count(&recorded(protocol), "ServerMessage") <= index);
    }
}

/// Only a window watching notifications is told a project's automation
/// requests changed. Update sources do not watch them; recordings before
/// protocol 178 have no message at its position.
#[test]
fn actual_main_178_receives_the_frozen_internal_error_for_store_contention() {
    use crate::terminal_ipc::{ProtocolError, ProtocolErrorCode, ServerEnvelopeRef, write_frame};
    let frozen = recorded(178);
    let Some(Container::Enum(variants)) = frozen
        .containers
        .get("cagents::terminal::ipc::ProtocolErrorCode")
    else {
        panic!("missing frozen error codes")
    };
    assert!(!variants.iter().any(|(name, _)| name == "store_busy"));
    let internal = variants
        .iter()
        .position(|(name, _)| name == "internal")
        .unwrap();
    assert_eq!(variant_index(&ProtocolErrorCode::Internal), internal as u32);
    let proof = crate::model::HostSessionProof {
        host_session_id: "fixture-host".into(),
        boot_id: "fixture-boot".into(),
        host_incarnation: "fixture-daemon".into(),
    };
    let encode = |code| {
        let message = ServerMessage::Error(ProtocolError::new(code, "database is locked", true));
        let mut bytes = Vec::new();
        write_frame(
            &mut bytes,
            &ServerEnvelopeRef {
                version: 178,
                request_id: Some(17),
                proof: &proof,
                message: &message,
            },
        )
        .unwrap();
        bytes
    };
    assert_eq!(
        encode(ProtocolErrorCode::StoreBusy),
        encode(ProtocolErrorCode::Internal)
    );
}

/// Protocol 187 has no code for a refusal that came before anything changed,
/// so it is sent the `InvalidRequest` it would have had, at that position.
#[test]
fn actual_main_187_receives_invalid_request_for_a_refusal_before_any_effect() {
    use crate::terminal_ipc::{ProtocolError, ProtocolErrorCode, ServerEnvelopeRef, write_frame};
    let frozen = recorded(187);
    let Some(Container::Enum(variants)) = frozen
        .containers
        .get("cagents::terminal::ipc::ProtocolErrorCode")
    else {
        panic!("missing frozen error codes")
    };
    assert!(!variants.iter().any(|(name, _)| name == "not_admitted"));
    let invalid = variants
        .iter()
        .position(|(name, _)| name == "invalid_request")
        .unwrap();
    assert_eq!(
        variant_index(&ProtocolErrorCode::InvalidRequest),
        invalid as u32
    );
    let proof = crate::model::HostSessionProof {
        host_session_id: "fixture-host".into(),
        boot_id: "fixture-boot".into(),
        host_incarnation: "fixture-daemon".into(),
    };
    let encode = |code| {
        let message = ServerMessage::Error(ProtocolError::new(
            code,
            "This conversation has an explicitly pinned account",
            false,
        ));
        let mut bytes = Vec::new();
        write_frame(
            &mut bytes,
            &ServerEnvelopeRef {
                version: 187,
                request_id: Some(17),
                proof: &proof,
                message: &message,
            },
        )
        .unwrap();
        bytes
    };
    assert_eq!(
        encode(ProtocolErrorCode::NotAdmitted),
        encode(ProtocolErrorCode::InvalidRequest)
    );
}

/// An older client reads only the capabilities its protocol knows, and a
/// snapshot from an older source defaults the missing fields without
/// consuming the next bytes of the message.
#[test]
fn queued_input_fields_follow_the_peers_protocol() {
    use crate::chat::{Capabilities, SendNow, Snapshot};

    let snapshot = Snapshot {
        generation: 3,
        capabilities: Capabilities {
            steer: true,
            interrupt_modes: vec!["foreground".into()],
            send_queued_now: true,
            queue_holds: true,
            ..Capabilities::default()
        },
        send_now: Some(SendNow::Delivering),
        ..Snapshot::default()
    };
    let message = (snapshot.clone(), 7u8);
    let current = encoding_for(QUEUE_HOLDS, || postcard::to_stdvec(&message)).unwrap();
    for (protocol, omitted) in [
        (SEND_QUEUED_NOW - 1, 4),
        (SEND_QUEUED_NOW, 1),
        (QUEUE_HOLDS, 0),
    ] {
        let sent = encoding_for(protocol, || postcard::to_stdvec(&message)).unwrap();
        assert_eq!(sent.len() + omitted, current.len(), "protocol {protocol}");
        let (read, after): (Snapshot, u8) =
            decoding_from(protocol, || postcard::from_bytes(&sent)).unwrap();
        let mut expected = snapshot.clone();
        expected.capabilities.queue_holds = protocol >= QUEUE_HOLDS;
        if protocol < SEND_QUEUED_NOW {
            expected.capabilities.send_queued_now = false;
            expected.send_now = None;
        }
        assert_eq!(after, 7, "protocol {protocol}");
        assert_eq!(read, expected, "protocol {protocol}");
    }
    // Saved JSON carries the current fields independently of the wire layout.
    let saved: Snapshot = serde_json::from_slice(&serde_json::to_vec(&snapshot).unwrap()).unwrap();
    assert_eq!(saved, snapshot);
}

#[test]
fn acp_reasoning_observations_follow_the_peers_protocol() {
    use crate::chat::Snapshot;

    let snapshot = Snapshot {
        reasoning_observed_at: Some(
            std::collections::BTreeMap::from([("spark".into(), 42)]).into(),
        ),
        ..Default::default()
    };
    let message = (snapshot.clone(), 7u8);
    for protocol in [ACP_REASONING_OBSERVATIONS - 1, ACP_REASONING_OBSERVATIONS] {
        let sent = encoding_for(protocol, || postcard::to_stdvec(&message)).unwrap();
        let (read, after): (Snapshot, u8) =
            decoding_from(protocol, || postcard::from_bytes(&sent)).unwrap();
        let expected = if protocol == ACP_REASONING_OBSERVATIONS {
            snapshot.clone()
        } else {
            Snapshot::default()
        };
        assert_eq!(read, expected);
        assert_eq!(after, 7);
    }
}

#[test]
fn active_model_sidechannel_round_trips_without_changing_snapshot_encoding() {
    let model = crate::chat::ActiveModel {
        id: "claude-opus-5-5".into(),
        label: "Opus 5.5".into(),
        reasoning: Some("high".into()),
        default_reasoning: None,
        aliases: vec!["opusplan".into()],
    };
    let mut snapshot = crate::chat::Snapshot::default();
    let before = postcard::to_allocvec(&snapshot).unwrap();
    snapshot.active_model = Some(model.clone());
    snapshot.active_model_revision = 3;
    assert_eq!(postcard::to_allocvec(&snapshot).unwrap(), before);
    let message = ServerMessage::ChatActiveModel {
        chat_id: crate::model::TerminalId::new(),
        revision: 3,
        model: Some(model),
    };
    let encoded = postcard::to_allocvec(&message).unwrap();
    let decoded: ServerMessage = postcard::from_bytes(&encoded).unwrap();
    assert_eq!(decoded, message);
}

/// An older client has no edit for an agent's channel name, so the edge
/// holding one refuses to encode for it and the daemon withholds it; it is
/// sent an agent's name as the person's, and a pane without one.
#[test]
fn an_agents_names_reach_an_older_client_only_as_names_it_knows() {
    use crate::{
        model::{CardId, ChannelId, ChannelTitleSource},
        terminal_ipc::AGENT_NAMES,
        workspace_model::{ModelChannel, ModelEdit, views::Pane},
    };

    let older = AGENT_NAMES - 1;
    let edit = ModelEdit::AgentRetitleChannel {
        id: ChannelId::new(),
        title: "Release".into(),
    };
    assert!(encoding_for(older, || postcard::to_stdvec(&edit)).is_err());
    let bytes = postcard::to_stdvec(&edit).unwrap();
    assert_eq!(postcard::from_bytes::<ModelEdit>(&bytes).unwrap(), edit);

    let channel = ModelChannel {
        id: ChannelId::new(),
        repository: "/repo".into(),
        title: "Release".into(),
        title_source: ChannelTitleSource::Agent,
        ordinal: 1,
        checkout: None,
        internal: false,
        agent_title: Some("Release".into()),
    };
    let bytes = encoding_for(older, || postcard::to_stdvec(&channel)).unwrap();
    let seen: ModelChannel = decoding_from(older, || postcard::from_bytes(&bytes)).unwrap();
    assert_eq!(seen.title_source, ChannelTitleSource::Manual);
    assert_eq!(seen.title, "Release");
    assert_eq!(seen.agent_title, None);
    let bytes = postcard::to_stdvec(&channel).unwrap();
    assert_eq!(
        postcard::from_bytes::<ModelChannel>(&bytes).unwrap(),
        channel
    );

    let pane = Pane {
        id: CardId::new(),
        title: "shell".into(),
        user_title: None,
        agent_title: Some("Lead".into()),
        pending_terminal_start: false,
        width_fraction: 0.5,
        kind: crate::model::CardKind::Settings,
        scope: None,
    };
    let bytes = encoding_for(older, || postcard::to_stdvec(&(&pane, 7u32))).unwrap();
    let (seen, following): (Pane, u32) =
        decoding_from(older, || postcard::from_bytes(&bytes)).unwrap();
    assert_eq!(following, 7);
    assert_eq!(seen.agent_title, None);
    assert_eq!(seen.title, pane.title);
}

/// What cards say of their work is new to an older client, which is sent the
/// card it knows.
#[test]
fn card_descriptions_are_omitted_for_older_clients_and_preserved_for_current() {
    use crate::{
        terminal_ipc::WORK_DESCRIPTIONS,
        work::{Column, Item, ItemKey, PullRequest, PullRequestState, Size},
    };

    let size = Some(Size {
        additions: 14,
        deletions: 5,
        files: 3,
    });
    let item = Item {
        project: "/repo/.git".into(),
        project_name: "repo".into(),
        key: ItemKey::Branch("fix/redirect".into()),
        branch: Some("fix/redirect".into()),
        worktree: None,
        head: None,
        comparison: None,
        dirty: None,
        pull_request: Some(PullRequest {
            number: 7,
            title: "Fix the redirect".into(),
            url: "https://github.com/owner/repo/pull/7".into(),
            state: PullRequestState::Open,
            draft: false,
            head_oid: "a".into(),
            contains_local_head: true,
            checks: None,
            review: None,
            updated_at: "2026-10-01T00:00:00Z".into(),
            read: None,
            size,
            created_at: Some("2026-09-30T00:00:00Z".into()),
            mergeable: Some(true),
        }),
        linear: None,
        sessions: Vec::new(),
        last_activity: None,
        error: None,
        column: Column::InReview,
        derived: Column::InReview,
        pinned: false,
        head_comparison: None,
        subject: Some("fix: keep the query on a redirect".into()),
        summary: Some("Signing in lost the page asked for.".into()),
        size,
    };
    // An older client's encoding is today's of a card without them, cut
    // before them: three absent.
    let older = WORK_DESCRIPTIONS - 1;
    let pull_request = item.pull_request.as_ref().unwrap();
    let known = PullRequest {
        size: None,
        created_at: None,
        mergeable: None,
        ..pull_request.clone()
    };
    assert_eq!(
        [
            encoding_for(older, || postcard::to_stdvec(pull_request)).unwrap(),
            vec![0, 0, 0]
        ]
        .concat(),
        postcard::to_stdvec(&known).unwrap()
    );
    let described = Item {
        pull_request: None,
        ..item.clone()
    };
    let known = Item {
        subject: None,
        summary: None,
        size: None,
        ..described.clone()
    };
    assert_eq!(
        [
            encoding_for(older, || postcard::to_stdvec(&described)).unwrap(),
            vec![0, 0, 0]
        ]
        .concat(),
        postcard::to_stdvec(&known).unwrap()
    );

    let bytes = postcard::to_stdvec(&(&item, 9u32)).unwrap();
    let (seen, following): (Item, u32) = postcard::from_bytes(&bytes).unwrap();
    assert_eq!((&seen, following), (&item, 9));
}

/// When the checks were read is new to an older client, which is sent the read
/// it knows.
#[test]
fn check_reads_are_omitted_for_older_clients_and_preserved_for_current() {
    use crate::{terminal_ipc::CHECK_READS, work::Read};

    let read = Read {
        at_unix_ms: 9,
        ..Read::new("someone", 0)
    };
    let older = encoding_for(CHECK_READS - 1, || postcard::to_stdvec(&read)).unwrap();
    assert_eq!(
        [older, vec![0]].concat(),
        postcard::to_stdvec(&read).unwrap()
    );

    let read = Read::new("someone", 7);
    let bytes = postcard::to_stdvec(&(&read, 9u32)).unwrap();
    let (seen, following): (Read, u32) = postcard::from_bytes(&bytes).unwrap();
    assert_eq!((seen, following), (read, 9));
}

#[test]
fn conversation_pull_request_changed_files_is_omitted_for_older_clients_and_preserved_for_current()
{
    use crate::{
        github_identity::GitHubRepoKey,
        terminal_ipc::CONVERSATION_PULL_REQUEST_FILES,
        work::{ConversationPullRequest, DiffStat, Relation},
    };

    let row = ConversationPullRequest {
        repository: GitHubRepoKey::new("github.com", None, "owner", "repo").unwrap(),
        number: 42,
        relation: Relation::Created,
        by_subagent: false,
        current_branch: false,
        pull_request: None,
        observed_at_unix_ms: Some(1_000),
        diff: Some(DiffStat {
            additions: 14,
            deletions: 5,
        }),
        checks: Vec::new(),
        changed_files: Some(4),
    };
    let older = CONVERSATION_PULL_REQUEST_FILES - 1;
    let older_bytes = encoding_for(older, || postcard::to_stdvec(&(&row, 9u32))).unwrap();
    let current_bytes = postcard::to_stdvec(&(&row, 9u32)).unwrap();
    assert!(
        older_bytes.len() < current_bytes.len(),
        "older protocol must omit trailing changed_files"
    );
    let (decoded, following): (ConversationPullRequest, u32) =
        postcard::from_bytes(&current_bytes).unwrap();
    assert_eq!(following, 9);
    assert_eq!(decoded, row);
}

/// The daemon's occupancy blocker on a removal plan is omitted for older peers,
/// decoded as absent from older daemons, and preserved on the current protocol.
#[test]
fn removal_plan_blocker_is_omitted_for_older_peers_and_preserved_for_current() {
    use crate::{
        terminal_ipc::REMOVAL_PLAN_BLOCKERS,
        work::RemovalPlan,
        worktree_content::{Inspection, Verdict},
    };

    let plan = RemovalPlan {
        project: "/repo/.git".into(),
        project_name: "repo".into(),
        item: "feat/metrics".into(),
        inspection: Inspection {
            path: "/repo/.worktrees/feat-metrics".into(),
            branch: Some("feat/metrics".into()),
            head: Some("1".repeat(40)),
            verdict: Verdict::CommitsKept,
            landed_in: None,
            staged: 0,
            modified: 0,
            untracked: 0,
            untracked_bytes: 0,
            filtered: Vec::new(),
            nested: Vec::new(),
            ignored: Vec::new(),
            ignored_total: 0,
            token: Some("tok-1".into()),
        },
        merged_pull_request: None,
        blocker: Some(
            "A chat is running in this worktree (7584e428, metrics). \
             Close it with `cagents agent close 99998888`, then try again."
                .into(),
        ),
    };
    let older = REMOVAL_PLAN_BLOCKERS - 1;
    let older_bytes = encoding_for(older, || postcard::to_stdvec(&(&plan, 9u32))).unwrap();
    let current_bytes = postcard::to_stdvec(&(&plan, 9u32)).unwrap();
    assert!(
        older_bytes.len() < current_bytes.len(),
        "older protocol must omit trailing blocker"
    );

    let (decoded_older, following): (RemovalPlan, u32) =
        decoding_from(older, || postcard::from_bytes(&older_bytes)).unwrap();
    assert_eq!(following, 9);
    assert_eq!(
        decoded_older,
        RemovalPlan {
            blocker: None,
            ..plan.clone()
        }
    );

    let (decoded_current, following): (RemovalPlan, u32) =
        postcard::from_bytes(&current_bytes).unwrap();
    assert_eq!(following, 9);
    assert_eq!(decoded_current, plan);
}
