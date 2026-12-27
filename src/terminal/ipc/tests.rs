use std::{
    io::{Cursor, Read},
    sync::Arc,
};

use crate::{
    model::{BootId, HostIncarnation, HostSessionId},
    terminal::TerminalEvent,
};

use super::framing::{FRAME_REUSE_FLOOR, LENGTH_PREFIX_BYTES, encode_frame};
use super::*;

#[test]
fn a_page_follows_only_when_it_ascends_past_the_last_and_only_the_final_one_is_empty() {
    let page = |ids: &[u128]| {
        ids.iter()
            .map(|&id| {
                TerminalDescriptor::relaunchable(
                    TerminalId::from_uuid(uuid::Uuid::from_u128(id)),
                    LaunchRecipe {
                        program: "/bin/sh".into(),
                        arguments: Vec::new(),
                        working_directory: "/".into(),
                        environment: Default::default(),
                        unset_environment: Default::default(),
                    },
                    None,
                )
            })
            .collect::<Vec<_>>()
    };
    let after = |id: u128| Some(TerminalId::from_uuid(uuid::Uuid::from_u128(id)));
    assert!(page_follows(None, &page(&[1, 2]), false));
    assert!(page_follows(after(2), &page(&[3]), false));
    assert!(page_follows(after(3), &page(&[]), true));
    assert!(page_follows(None, &page(&[]), true));
    // An empty page that is not the last never ends the listing.
    assert!(!page_follows(after(3), &page(&[]), false));
    // One that repeats or goes back past `after`.
    assert!(!page_follows(after(2), &page(&[2, 3]), true));
    assert!(!page_follows(after(2), &page(&[1]), true));
    // One out of order or repeating within itself.
    assert!(!page_follows(None, &page(&[2, 1]), true));
    assert!(!page_follows(None, &page(&[1, 1]), true));
}

#[test]
fn scrollback_options_keep_legacy_json_and_positional_wire_bytes() {
    #[derive(Debug, PartialEq, Eq, Serialize, Deserialize)]
    struct LegacyOptions {
        columns: u16,
        rows: u16,
        cell_width_px: u32,
        cell_height_px: u32,
        max_scrollback: usize,
        initially_visible: bool,
        theme: TerminalTheme,
    }
    for budget in [
        0,
        10_000,
        TerminalConfig::DEFAULT_SCROLLBACK_BYTES,
        TerminalConfig::MAX_SCROLLBACK_BYTES,
    ] {
        let legacy = LegacyOptions {
            columns: 80,
            rows: 24,
            cell_width_px: 9,
            cell_height_px: 18,
            max_scrollback: budget,
            initially_visible: true,
            theme: TerminalTheme::default(),
        };
        let decoded: TerminalSpawnOptions =
            serde_json::from_value(serde_json::to_value(&legacy).unwrap()).unwrap();
        assert_eq!(decoded.max_scrollback_bytes, budget);
        assert_eq!(
            decoded.minimum_contrast,
            crate::terminal::TerminalMinimumContrast::Standard
        );
        let mut old_frame = Vec::new();
        write_frame(&mut old_frame, &legacy).unwrap();
        let mut new_frame = Vec::new();
        encoding_for(TERMINAL_MINIMUM_CONTRAST - 1, || {
            write_frame(&mut new_frame, &decoded)
        })
        .unwrap();
        assert_eq!(old_frame, new_frame);
        assert_eq!(
            decoding_from(TERMINAL_MINIMUM_CONTRAST - 1, || {
                read_frame::<TerminalSpawnOptions>(&mut Cursor::new(&old_frame))
            })
            .unwrap(),
            Some(decoded)
        );
        assert_eq!(
            read_frame::<LegacyOptions>(&mut Cursor::new(&new_frame)).unwrap(),
            Some(legacy)
        );
    }
    let options = TerminalSpawnOptions::from(TerminalConfig::default());
    assert_eq!(options.max_scrollback_bytes, 16 * 1024 * 1024);
    let mut duplicate = serde_json::to_value(options).unwrap();
    duplicate["max_scrollback"] = serde_json::json!(10_000);
    assert!(serde_json::from_value::<TerminalSpawnOptions>(duplicate).is_err());
}

#[test]
fn retained_claude_snapshot_continuity_uses_the_matched_public_wire() {
    let response = ServerResponse::ChatSnapshot {
        chat_id: TerminalId::new(),
        snapshot: Some(crate::chat::Snapshot {
            native_continuity: crate::chat::NativeContinuity::RetainedClaudeActor { protocol: 2 },
            ..Default::default()
        }),
    };
    let mut bytes = Vec::new();
    write_frame(&mut bytes, &response).unwrap();
    assert_eq!(
        read_frame::<ServerResponse>(&mut Cursor::new(bytes)).unwrap(),
        Some(response)
    );
    let mut legacy = serde_json::to_value(crate::chat::Snapshot::default()).unwrap();
    legacy.as_object_mut().unwrap().remove("native_continuity");
    let legacy: crate::chat::Snapshot = serde_json::from_value(legacy).unwrap();
    assert_eq!(
        legacy.native_continuity,
        crate::chat::NativeContinuity::ReconnectOnly
    );
}

#[test]
fn frame_codec_sheds_oversized_capacity_after_small_frame_without_losing_reuse() {
    let mut codec = FrameCodec::new(MAX_FRAME_BYTES);
    let large = "x".repeat(3 * 1024 * 1024);
    let mut frames = Vec::new();
    codec.write(&mut frames, &large).unwrap();
    assert!(codec.write_buffer.capacity() >= large.len());
    for _ in 0..8 {
        codec.write(&mut frames, &"small").unwrap();
    }
    assert!(codec.write_buffer.capacity() <= FRAME_REUSE_FLOOR);
    let reused = codec.write_buffer.capacity();
    codec.write(&mut Vec::new(), &"small").unwrap();
    assert_eq!(codec.write_buffer.capacity(), reused);
    let mut reader = Cursor::new(frames);
    assert_eq!(codec.read::<String>(&mut reader).unwrap(), Some(large));
    assert!(codec.read_buffer.capacity() >= 3 * 1024 * 1024);
    for _ in 0..8 {
        assert_eq!(
            codec.read::<String>(&mut reader).unwrap().as_deref(),
            Some("small")
        );
    }
    assert!(codec.read_buffer.capacity() <= FRAME_REUSE_FLOOR);
}

/// A connection to an older service carries everything as that service knows
/// it, in both directions, and leaves other connections alone.
#[test]
fn a_codec_writes_and_reads_the_protocol_it_speaks() {
    use crate::chat::{ChangeKind, FileChange, LineOrigin, ToolStatus};

    let older = WAITING_TOOL_STATUS - 1;
    let mut codec = FrameCodec::new(MAX_FRAME_BYTES);
    assert_eq!(codec.protocol(), PROTOCOL_VERSION);
    let mut today = Vec::new();
    codec.write(&mut today, &ToolStatus::Waiting).unwrap();

    codec.speak(older);
    assert_eq!(codec.protocol(), older);
    let mut before = Vec::new();
    codec.write(&mut before, &ToolStatus::Waiting).unwrap();
    assert_ne!(before, today);
    assert_eq!(
        read_frame::<ToolStatus>(&mut before.as_slice()).unwrap(),
        Some(ToolStatus::Running)
    );
    let mut again = Vec::new();
    write_frame(&mut again, &ToolStatus::Waiting).unwrap();
    assert_eq!(again, today);

    codec.speak(PATCH_LINE_ORIGIN - 1);
    let mut change = Vec::new();
    write_frame(&mut change, &("a.rs", ChangeKind::Updated, "+b\n")).unwrap();
    let change = codec
        .read::<FileChange>(&mut change.as_slice())
        .unwrap()
        .unwrap();
    assert_eq!(change.lines, LineOrigin::Excerpt);
}

#[test]
fn frame_codec_keeps_initialized_read_bytes_for_smaller_frames() {
    let mut frames = Vec::new();
    write_frame(&mut frames, &"first frame").unwrap();
    let initialized = frames.len() - LENGTH_PREFIX_BYTES;
    write_frame(&mut frames, &"short").unwrap();
    write_frame(&mut frames, &"third frame").unwrap();

    let mut reader = Cursor::new(frames);
    let mut codec = FrameCodec::new(MAX_FRAME_BYTES);
    for expected in ["first frame", "short", "third frame"] {
        assert_eq!(
            codec.read::<String>(&mut reader).unwrap().as_deref(),
            Some(expected)
        );
        assert_eq!(codec.read_buffer.len(), initialized);
        codec.release_spare();
        assert_eq!(codec.read_buffer.len(), initialized);
    }
    assert_eq!(codec.read::<String>(&mut reader).unwrap(), None);
}

#[test]
fn recoverable_input_notice_does_not_reclassify_error_or_admission_evidence() {
    let message = "Previously delivered input was preserved; unsent input was canceled.";
    let notice = TerminalEvent::InputNotice {
        operation: "cancel terminal input",
        message: message.into(),
    };
    let mut bytes = Vec::new();
    write_frame(&mut bytes, &WireTerminalEvent::from(notice.clone())).unwrap();
    let received = read_frame::<WireTerminalEvent>(&mut Cursor::new(bytes))
        .unwrap()
        .unwrap();
    assert_eq!(TerminalEvent::from(received), notice);

    // An old or genuine failure with identical text is still a failure.
    // Only the explicit event variant carries recoverable semantics.
    let error = TerminalEvent::from(WireTerminalEvent::Error {
        operation: "cancel terminal input".into(),
        message: message.into(),
    });
    assert!(matches!(error, TerminalEvent::Error { .. }));
    assert!(matches!(
        WireTerminalEvent::from(TerminalEvent::InputRejected {
            operation: "write terminal input",
            message: "local correlated refusal".into(),
        }),
        WireTerminalEvent::Error { .. }
    ));
    const { assert!(PROTOCOL_VERSION > 105) };
}

#[test]
fn clipboard_replies_keep_their_request_on_the_matched_wire() {
    let request = uuid::Uuid::new_v4();
    let terminal_id = TerminalId::new();
    for version in [PROTOCOL_VERSION, CANDIDATE_LINE_PROTOCOL] {
        for result in [Ok("selection".into()), Err("selection unavailable".into())] {
            let reply = TerminalEvent::ClipboardText { request, result };
            let envelope = ServerEnvelope {
                version,
                request_id: None,
                proof: proof("host", "boot", "incarnation"),
                message: ServerMessage::Event {
                    terminal_id,
                    sequence: 3,
                    event: WireTerminalEvent::from(reply.clone()),
                },
            };
            let mut bytes = Vec::new();
            write_frame(&mut bytes, &envelope).unwrap();
            let decoded = read_frame::<ServerEnvelope>(&mut Cursor::new(bytes))
                .unwrap()
                .unwrap();
            let ServerMessage::Event { event, .. } = decoded.message else {
                panic!("expected a terminal event");
            };
            if version == CANDIDATE_LINE_PROTOCOL
                && let TerminalEvent::ClipboardText {
                    result: Err(message),
                    ..
                } = reply
            {
                assert_eq!(
                    event,
                    WireTerminalEvent::Error {
                        operation: "copy terminal selection".into(),
                        message,
                    }
                );
            } else {
                assert_eq!(TerminalEvent::from(event), reply);
            }
        }
    }
}

#[test]
fn unconfirmed_terminal_close_result_downgrades_for_older_clients() {
    let terminal_id = TerminalId::new();
    let outcome = TerminalCloseResult::Unconfirmed {
        reason: "Terminal process cleanup remains unconfirmed".into(),
        processes: vec![crate::terminal::ipc::LostProcess {
            process: crate::terminal::ipc::ProcessStart {
                pid: 4242,
                start: 100,
            },
            name: "sleep".into(),
            command: "sleep 60".into(),
            proved: false,
        }],
    };
    for version in [CANDIDATE_LINE_PROTOCOL, PROTOCOL_VERSION] {
        let envelope = ServerEnvelope {
            version,
            request_id: Some(1),
            proof: proof("host", "boot", "incarnation"),
            message: ServerMessage::Response {
                response: ServerResponse::TerminalCloseChecked {
                    terminal_id,
                    outcome: outcome.clone(),
                },
            },
        };
        let mut bytes = Vec::new();
        encoding_for(version, || write_frame(&mut bytes, &envelope)).unwrap();
        let decoded = read_frame::<ServerEnvelope>(&mut Cursor::new(bytes))
            .unwrap()
            .unwrap();
        let ServerMessage::Response {
            response:
                ServerResponse::TerminalCloseChecked {
                    outcome: decoded_outcome,
                    ..
                },
        } = decoded.message
        else {
            panic!("expected TerminalCloseChecked");
        };
        if version < UNCONFIRMED_TERMINAL_CLEANUP {
            assert_eq!(
                decoded_outcome,
                TerminalCloseResult::Unknown("Terminal process cleanup remains unconfirmed".into())
            );
        } else {
            assert_eq!(decoded_outcome, outcome);
        }
    }
}

#[test]
fn worker_history_errors_keep_their_operation() {
    // The UI reports these as notices; "remote terminal" fails the pane.
    for operation in [
        "search terminal",
        "retain completed terminal history",
        "retain completed terminal screen",
        "review completed terminal",
    ] {
        let event = TerminalEvent::from(WireTerminalEvent::Error {
            operation: operation.into(),
            message: "refused".into(),
        });
        assert!(
            matches!(event, TerminalEvent::Error { operation: received, .. } if received == operation),
            "{operation}"
        );
    }
}

#[test]
fn alternating_large_frames_and_acknowledgements_keep_hot_capacity_until_hidden() {
    let mut codec = FrameCodec::new(MAX_FRAME_BYTES);
    let large = "x".repeat(3 * 1024 * 1024);
    codec.write(&mut Vec::new(), &large).unwrap();
    let hot = codec.write_buffer.capacity();
    for _ in 0..8 {
        codec.write(&mut Vec::new(), &"ack").unwrap();
        assert_eq!(codec.write_buffer.capacity(), hot);
        codec.write(&mut Vec::new(), &large).unwrap();
        assert_eq!(codec.write_buffer.capacity(), hot);
    }
    codec.release_spare();
    assert!(codec.write_buffer.capacity() <= FRAME_REUSE_FLOOR);
}

#[test]
fn frame_codec_resumes_after_timeouts_inside_prefix_and_payload() {
    struct TimeoutReader {
        bytes: Vec<u8>,
        offset: usize,
        timeouts: Vec<usize>,
    }

    impl Read for TimeoutReader {
        fn read(&mut self, output: &mut [u8]) -> io::Result<usize> {
            if self.timeouts.first() == Some(&self.offset) {
                self.timeouts.remove(0);
                return Err(io::ErrorKind::WouldBlock.into());
            }
            if self.offset == self.bytes.len() {
                return Ok(0);
            }
            let next_timeout = self.timeouts.first().copied().unwrap_or(self.bytes.len());
            let length = output
                .len()
                .min(next_timeout - self.offset)
                .min(self.bytes.len() - self.offset);
            output[..length].copy_from_slice(&self.bytes[self.offset..self.offset + length]);
            self.offset += length;
            Ok(length)
        }
    }

    let mut bytes = Vec::new();
    write_frame(&mut bytes, &"a split payload".to_owned()).unwrap();
    write_frame(&mut bytes, &"next frame".to_owned()).unwrap();
    let mut reader = TimeoutReader {
        bytes,
        offset: 0,
        timeouts: vec![2, LENGTH_PREFIX_BYTES + 2],
    };
    let mut codec = FrameCodec::new(MAX_FRAME_BYTES);
    assert!(matches!(
        codec.read::<String>(&mut reader),
        Err(FrameError::Io(error)) if error.kind() == io::ErrorKind::WouldBlock
    ));
    codec.release_spare();
    // A writer on the same connection must not overwrite a partial read.
    codec.write(&mut Vec::new(), &"outbound").unwrap();
    assert!(matches!(
        codec.read::<String>(&mut reader),
        Err(FrameError::Io(error)) if error.kind() == io::ErrorKind::WouldBlock
    ));
    codec.release_spare();
    assert_eq!(
        codec.read::<String>(&mut reader).unwrap(),
        Some("a split payload".into())
    );
    assert_eq!(
        codec.read::<String>(&mut reader).unwrap(),
        Some("next frame".into())
    );
    assert_eq!(codec.read::<String>(&mut reader).unwrap(), None);
}

#[test]
fn terminal_title_round_trips_through_every_descriptor_carrier() {
    for title in [
        None,
        Some(String::new()),
        Some("Native terminal 界".to_owned()),
    ] {
        let mut terminal = TerminalDescriptor::relaunchable(
            TerminalId::new(),
            LaunchRecipe {
                program: "/bin/sh".into(),
                arguments: vec![],
                working_directory: "/fixture".into(),
                environment: Default::default(),
                unset_environment: Default::default(),
            },
            None,
        );
        terminal.title = title.clone();
        let peer = proof("title-peer", "private-boot", "private-incarnation");
        for message in [
            ServerMessage::Response {
                response: ServerResponse::Connected {
                    proof: peer.clone(),
                    resumed: vec![terminal.clone()],
                },
            },
            ServerMessage::Response {
                response: ServerResponse::Listed {
                    terminals: vec![terminal.clone()],
                },
            },
            ServerMessage::Response {
                response: ServerResponse::Spawned {
                    terminal: terminal.clone(),
                },
            },
            ServerMessage::Response {
                response: ServerResponse::Attached {
                    terminal: terminal.clone(),
                },
            },
            ServerMessage::TerminalCreated {
                terminal: terminal.clone(),
            },
        ] {
            let envelope = ServerEnvelope {
                version: PROTOCOL_VERSION,
                request_id: Some(1),
                proof: peer.clone(),
                message,
            };
            let mut bytes = Vec::new();
            write_frame(&mut bytes, &envelope).unwrap();
            let decoded: ServerEnvelope = read_frame(&mut Cursor::new(bytes)).unwrap().unwrap();
            assert_eq!(decoded, envelope);
        }
        let mut old_json = serde_json::to_value(&terminal).unwrap();
        old_json.as_object_mut().unwrap().remove("title");
        let decoded: TerminalDescriptor = serde_json::from_value(old_json).unwrap();
        assert_eq!(decoded.title, None, "only JSON omission has a default");
    }
}

#[test]
fn terminal_recovery_origin_round_trips_in_framed_inventory() {
    for origin in [None, Some(TerminalId::new())] {
        let mut terminal = TerminalDescriptor::relaunchable(
            TerminalId::new(),
            LaunchRecipe::shell(PathBuf::from("/tmp")).unwrap(),
            None,
        );
        terminal.session.recovery_origin = origin;
        let message = ServerEnvelope {
            version: PROTOCOL_VERSION,
            request_id: Some(1),
            proof: proof("session", "boot", "incarnation"),
            message: ServerMessage::Response {
                response: ServerResponse::Listed {
                    terminals: vec![terminal],
                },
            },
        };
        let mut bytes = Vec::new();
        write_frame(&mut bytes, &message).unwrap();
        let decoded: ServerEnvelope = read_frame(&mut Cursor::new(bytes)).unwrap().unwrap();
        assert_eq!(decoded, message);
    }
}

#[test]
fn intentional_exit_provenance_survives_a_framed_daemon_event() {
    for intentional in [false, true] {
        let event = TerminalEvent::Exited {
            exit_code: 1,
            signal: Some("Killed".into()),
            intentional,
        };
        let message = ServerEnvelope {
            version: PROTOCOL_VERSION,
            request_id: None,
            proof: proof("session", "boot", "incarnation"),
            message: ServerMessage::Event {
                terminal_id: TerminalId::new(),
                sequence: 1,
                event: event.clone().into(),
            },
        };
        let mut bytes = Vec::new();
        write_frame(&mut bytes, &message).unwrap();
        let decoded: ServerEnvelope = read_frame(&mut Cursor::new(bytes)).unwrap().unwrap();
        let ServerMessage::Event { event: decoded, .. } = decoded.message else {
            panic!("exit event changed kind");
        };
        assert_eq!(TerminalEvent::from(decoded), event);
    }
}

/// The daemon's writer serializes `ServerEnvelopeRef`, but every peer
/// decodes `ServerEnvelope`. A field reorder or type change on either side
/// would silently mis-decode, so pin that what one encodes the other
/// decodes, rather than the shape.
#[test]
fn borrowed_envelope_encodes_identically() {
    let envelope = ServerEnvelope {
        version: PROTOCOL_VERSION,
        request_id: Some(7),
        proof: proof("session", "boot", "incarnation"),
        message: ServerMessage::Redraw {
            terminal_id: TerminalId::new(),
            generation: 42,
        },
    };
    let mut owned = Vec::new();
    write_frame(&mut owned, &envelope).unwrap();
    let mut borrowed = Vec::new();
    write_frame(
        &mut borrowed,
        &ServerEnvelopeRef {
            version: envelope.version,
            request_id: envelope.request_id,
            proof: &envelope.proof,
            message: &envelope.message,
        },
    )
    .unwrap();
    assert_eq!(owned, borrowed);
    let decoded: ServerEnvelope = read_frame(&mut borrowed.as_slice()).unwrap().unwrap();
    assert_eq!(decoded, envelope);
}

#[test]
fn an_envelope_for_an_older_client_encodes_its_message_for_it() {
    use crate::chat::*;
    let chat_id = TerminalId::new();
    let message = |status| ServerMessage::Response {
        response: ServerResponse::ChatFileChangePatches {
            chat_id,
            page: FileChangePage {
                request_id: 8,
                key: FileChangeKey {
                    source: FileChangeSource::Subagent {
                        id: "delegate".into(),
                    },
                    path: "a.rs".into(),
                },
                revision: 5,
                patches: vec![FileChangePatch {
                    lines: crate::chat::LineOrigin::File,
                    ownership_unverified: false,
                    item_id: "edit".into(),
                    kind: ChangeKind::Updated,
                    status,
                    imported: false,
                    offset: 0,
                    total_bytes: 3,
                    diff: "+a\n".into(),
                    patch_too_large: false,
                }],
                next: None,
                error: None,
            },
        },
    };
    let proof = proof("session", "boot", "incarnation");
    let encode = |version, message: &ServerMessage| {
        let mut bytes = Vec::new();
        write_frame(
            &mut bytes,
            &ServerEnvelopeRef {
                version,
                request_id: Some(7),
                proof: &proof,
                message,
            },
        )
        .unwrap();
        bytes
    };
    let ended = message(ToolStatus::Ended);
    let stopped = message(ToolStatus::Stopped);
    assert_eq!(
        encode(CANDIDATE_LINE_PROTOCOL, &ended),
        encode(CANDIDATE_LINE_PROTOCOL, &stopped)
    );
    assert_ne!(
        encode(PROTOCOL_VERSION, &ended),
        encode(PROTOCOL_VERSION, &stopped)
    );
    let waiting = message(ToolStatus::Waiting);
    let running = message(ToolStatus::Running);
    assert_eq!(
        encode(CANDIDATE_LINE_PROTOCOL, &waiting),
        encode(CANDIDATE_LINE_PROTOCOL, &running)
    );
    assert_ne!(
        encode(PROTOCOL_VERSION, &waiting),
        encode(PROTOCOL_VERSION, &running)
    );
}

fn proof(session: &str, boot: &str, incarnation: &str) -> HostSessionProof {
    HostSessionProof {
        host_session_id: HostSessionId::new(session),
        boot_id: BootId::new(boot),
        host_incarnation: HostIncarnation::new(incarnation),
    }
}
#[test]
fn managed_image_identity_roundtrips_prompt_and_snapshot_with_json_legacy_defaults() {
    let reference = crate::chat::ImageReference {
        id: uuid::Uuid::new_v4(),
        number: 19,
        device: uuid::Uuid::new_v4(),
        name: "literal *.png".into(),
        sha256: "a".repeat(64),
        extension: "png".into(),
    };
    let attachment = crate::chat::Attachment {
        path: "/private/image.png".into(),
        reference: Some(reference.clone()),
    };
    let request = ClientRequest::ChatCommand {
        chat_id: TerminalId::new(),
        command: crate::chat::Command::Prompt {
            text: format!("Inspect {}", reference.token()),
            attachments: vec![attachment.clone()],
            mode: crate::chat::PromptMode::Send,
        },
    };
    let mut bytes = Vec::new();
    write_frame(&mut bytes, &request).unwrap();
    assert_eq!(
        read_frame::<ClientRequest>(&mut Cursor::new(bytes))
            .unwrap()
            .unwrap(),
        request
    );
    let image = crate::chat::ItemContent::Image {
        path: attachment.path.to_str().unwrap().into(),
        description: reference.label(),
        reference: Some(reference.clone()),
        steered: false,
    };
    let response = ServerResponse::ChatSnapshot {
        chat_id: TerminalId::new(),
        snapshot: Some(crate::chat::Snapshot {
            items: vec![Arc::new(crate::chat::Item {
                id: "image".into(),
                role: crate::chat::Role::User,
                content: image.clone(),
                started_at: None,
                at: None,
            })],
            ..Default::default()
        }),
    };
    let mut bytes = Vec::new();
    write_frame(&mut bytes, &response).unwrap();
    assert_eq!(
        read_frame::<ServerResponse>(&mut Cursor::new(bytes))
            .unwrap()
            .unwrap(),
        response
    );
    let legacy = serde_json::json!({"path":"/legacy.png"});
    assert_eq!(
        serde_json::from_value::<crate::chat::Attachment>(legacy)
            .unwrap()
            .reference,
        None
    );
    let mut legacy_image = serde_json::to_value(image).unwrap();
    legacy_image["Image"]
        .as_object_mut()
        .unwrap()
        .remove("reference");
    assert!(matches!(
        serde_json::from_value::<crate::chat::ItemContent>(legacy_image).unwrap(),
        crate::chat::ItemContent::Image {
            reference: None,
            ..
        }
    ));
    #[derive(serde::Serialize)]
    struct LegacyAttachment {
        path: PathBuf,
    }
    let legacy = postcard::to_stdvec(&LegacyAttachment {
        path: "/legacy.png".into(),
    })
    .unwrap();
    assert!(
        postcard::from_bytes::<crate::chat::Attachment>(&legacy).is_err(),
        "JSON defaults cannot repair positional postcard layout"
    );
    const {
        assert!(
            PROTOCOL_VERSION > 104,
            "image reference fields require matched positional peers"
        )
    };
}

#[test]
fn chat_fast_mode_and_estimate_round_trip_with_legacy_json_defaults() {
    let snapshot = crate::chat::Snapshot {
        fast_mode: Some(crate::chat::FastMode {
            state: crate::chat::FastModeState::Cooldown,
            disabled_reason: None,
        }),
        capabilities: crate::chat::Capabilities {
            fast_mode: true,
            ..Default::default()
        },
        usage: crate::chat::Usage {
            cost_estimate: Some(crate::chat::pricing::CostEstimate {
                microusd: 12345,
                partial: true,
            }),
            ..Default::default()
        },
        ..Default::default()
    };
    let response = ServerResponse::ChatSnapshot {
        chat_id: TerminalId::new(),
        snapshot: Some(snapshot.clone()),
    };
    let mut bytes = Vec::new();
    write_frame(&mut bytes, &response).unwrap();
    let decoded: ServerResponse = read_frame(&mut Cursor::new(bytes)).unwrap().unwrap();
    assert_eq!(decoded, response);
    let request = ClientRequest::ChatCommand {
        chat_id: TerminalId::new(),
        command: crate::chat::Command::SetFastMode { enabled: true },
    };
    let mut bytes = Vec::new();
    write_frame(&mut bytes, &request).unwrap();
    let decoded: ClientRequest = read_frame(&mut Cursor::new(bytes)).unwrap().unwrap();
    assert_eq!(decoded, request);
    let mut legacy = serde_json::to_value(snapshot).unwrap();
    legacy.as_object_mut().unwrap().remove("fast_mode");
    legacy["capabilities"]
        .as_object_mut()
        .unwrap()
        .remove("fast_mode");
    legacy["usage"]
        .as_object_mut()
        .unwrap()
        .remove("cost_estimate");
    let restored: crate::chat::Snapshot = serde_json::from_value(legacy).unwrap();
    assert!(restored.fast_mode.is_none());
    assert!(!restored.capabilities.fast_mode);
    assert!(restored.usage.cost_estimate.is_none());
}

#[test]
fn chat_completion_time_round_trips_and_old_json_remains_unknown() {
    let snapshot = crate::chat::Snapshot {
        finished_at: Some(1_700_000_000_123),
        turn_generation: 7,
        ..Default::default()
    };
    let mut bytes = Vec::new();
    let response = ServerResponse::ChatSnapshot {
        chat_id: TerminalId::new(),
        snapshot: Some(snapshot.clone()),
    };
    write_frame(&mut bytes, &response).unwrap();
    let decoded: ServerResponse = read_frame(&mut Cursor::new(bytes)).unwrap().unwrap();
    assert_eq!(decoded, response);
    let mut legacy = serde_json::to_value(snapshot).unwrap();
    legacy.as_object_mut().unwrap().remove("finished_at");
    let restored: crate::chat::Snapshot = serde_json::from_value(legacy).unwrap();
    assert_eq!(restored.finished_at, None);
    assert_eq!(restored.turn_generation, 7);
}

#[test]
fn chat_prompt_suggestion_round_trips_and_old_json_remains_absent() {
    let snapshot = crate::chat::Snapshot {
        session_id: Some("session-exact".into()),
        turn_generation: 7,
        prompt_suggestion: Some(crate::chat::PromptSuggestion {
            session_id: "session-exact".into(),
            source: "turn-exact".into(),
            turn_generation: 7,
            text: "Check the resulting diff\nThen run tests".into(),
        }),
        ..Default::default()
    };
    let response = ServerResponse::ChatSnapshot {
        chat_id: TerminalId::new(),
        snapshot: Some(snapshot.clone()),
    };
    let mut bytes = Vec::new();
    write_frame(&mut bytes, &response).unwrap();
    let decoded: ServerResponse = read_frame(&mut Cursor::new(bytes)).unwrap().unwrap();
    assert_eq!(decoded, response);
    let mut legacy = serde_json::to_value(snapshot).unwrap();
    legacy.as_object_mut().unwrap().remove("prompt_suggestion");
    let restored: crate::chat::Snapshot = serde_json::from_value(legacy).unwrap();
    assert_eq!(restored.prompt_suggestion, None);
    assert_eq!(restored.turn_generation, 7);
}

#[test]
fn chat_text_copy_request_and_reply_preserve_exact_source_and_raw_text() {
    use crate::chat::{Command, TextCopyPage, TextCopyScope, TextCopySource};
    let chat_id = TerminalId::new();
    let source = TextCopySource {
        cache: uuid::Uuid::new_v4(),
        scope: TextCopyScope::Subagent {
            id: "same#opaque-id".into(),
        },
        token: 17,
        revision: 29,
        bytes: 9,
    };
    let request = ClientRequest::ChatCommand {
        chat_id,
        command: Command::ReadTextCopy {
            source: source.clone(),
            offset: 3,
        },
    };
    let encoded = postcard::to_allocvec(&request).unwrap();
    assert_eq!(
        postcard::from_bytes::<ClientRequest>(&encoded).unwrap(),
        request
    );
    let response = ServerResponse::ChatTextCopy {
        chat_id,
        page: TextCopyPage {
            source,
            offset: 3,
            text: "猫\r\n ".into(),
            done: true,
        },
    };
    let encoded = postcard::to_allocvec(&response).unwrap();
    assert_eq!(
        postcard::from_bytes::<ServerResponse>(&encoded).unwrap(),
        response
    );
}

#[test]
fn chat_file_changes_query_replies_and_old_snapshot_defaults_round_trip() {
    use crate::chat::*;
    let chat_id = TerminalId::new();
    let key = FileChangeKey {
        source: FileChangeSource::Subagent {
            id: "delegate".into(),
        },
        path: "a.rs".into(),
    };
    let cursor = FilePatchCursor {
        ordinal: 4,
        file_index: 1,
        offset: 9,
    };
    let commands = [
        Command::LoadFileChanges {
            request_id: 7,
            after: Some(key.clone()),
        },
        Command::LoadFileChangePatches {
            request_id: 8,
            key: key.clone(),
            cursor: Some(cursor.clone()),
            revision: 5,
        },
    ];
    for command in commands {
        let request = ClientRequest::ChatCommand { chat_id, command };
        let mut bytes = Vec::new();
        write_frame(&mut bytes, &request).unwrap();
        assert_eq!(
            read_frame::<ClientRequest>(&mut Cursor::new(bytes))
                .unwrap()
                .unwrap(),
            request
        );
    }
    let responses = [
        ServerResponse::ChatFileChanges {
            chat_id,
            summary: FileChangesSummary {
                request_id: 7,
                revision: 5,
                total_files: 1,
                applied_files: 1,
                ..Default::default()
            },
        },
        ServerResponse::ChatFileChangePatches {
            chat_id,
            page: FileChangePage {
                request_id: 8,
                key,
                revision: 5,
                patches: vec![FileChangePatch {
                    lines: crate::chat::LineOrigin::File,
                    ownership_unverified: true,
                    item_id: "edit".into(),
                    kind: ChangeKind::Updated,
                    status: ToolStatus::Succeeded,
                    imported: false,
                    offset: 9,
                    total_bytes: 99,
                    diff: "+λ\n".into(),
                    patch_too_large: false,
                }],
                next: Some(cursor),
                error: None,
            },
        },
    ];
    for response in responses {
        let mut bytes = Vec::new();
        write_frame(&mut bytes, &response).unwrap();
        let decoded: ServerResponse = read_frame(&mut Cursor::new(bytes)).unwrap().unwrap();
        assert_eq!(decoded, response);
    }
    let mut legacy = serde_json::to_value(Snapshot::default()).unwrap();
    legacy.as_object_mut().unwrap().remove("file_changes");
    let restored: Snapshot = serde_json::from_value(legacy).unwrap();
    assert_eq!(restored.file_changes.total_files, 0);
}
#[test]
fn framing_round_trips_and_rejects_oversized_prefixes() {
    let message = ClientEnvelope {
        version: PROTOCOL_VERSION,
        request_id: 19,
        proof: None,
        request: ClientRequest::List,
    };
    let mut bytes = Vec::new();
    write_frame(&mut bytes, &message).unwrap();
    let decoded: ClientEnvelope = read_frame(&mut Cursor::new(bytes)).unwrap().unwrap();
    assert_eq!(decoded, message);

    let oversized = ((MAX_FRAME_BYTES as u32) + 1).to_be_bytes();
    let error = read_frame::<ClientEnvelope>(&mut Cursor::new(oversized)).unwrap_err();
    assert!(matches!(error, FrameError::InvalidLength { .. }));
}

#[test]
fn client_frame_limit_is_checked_before_payload_allocation() {
    let declared = 65u32;
    let error =
        read_frame_with_limit::<ClientEnvelope>(&mut Cursor::new(declared.to_be_bytes()), 64)
            .unwrap_err();
    assert!(matches!(
        error,
        FrameError::InvalidLength {
            actual: 65,
            maximum: 64
        }
    ));
}

#[test]
fn frame_encoding_refuses_to_grow_past_its_ceiling() {
    let mut buffer = Vec::new();
    // `MAX_INPUT_BYTES` of payload cannot fit in a 64-byte frame.
    let error = encode_frame(
        &mut buffer,
        64,
        &ClientRequest::Input {
            terminal_id: TerminalId::new(),
            bytes: vec![0u8; 1024],
        },
    )
    .unwrap_err();
    assert!(matches!(
        error,
        FrameError::InvalidLength { maximum: 64, .. }
    ));
}

#[test]
fn every_host_proof_component_fences_stale_clients() {
    let current = proof("session", "boot", "incarnation");
    assert!(validate_proof(Some(&current), &current).is_ok());
    for supplied in [
        Some(proof("old", "boot", "incarnation")),
        Some(proof("session", "old", "incarnation")),
        Some(proof("session", "boot", "old")),
        None,
    ] {
        let error = validate_proof(supplied.as_ref(), &current).unwrap_err();
        assert_eq!(error.code, ProtocolErrorCode::ProofMismatch);
        assert!(!error.retryable);
    }
}
