use super::*;
use crate::{
    agent_execution::{ResultSummary, State},
    model::RunId,
};

#[test]
fn an_unlabeled_image_keeps_its_place_in_the_caption_list() {
    crate::chat::attachment_assets::with_test_image(|image| {
        let directory = tempfile::tempdir().unwrap();
        let legacy = directory.path().join("screenshot.png");
        std::fs::copy(
            &crate::chat::attachment_assets::test_image("legacy pixels.png").path,
            &legacy,
        )
        .unwrap();
        let reference = image.reference.clone().unwrap();
        let text = format!("Compare {} with the screenshot", reference.token());
        let mut adapter = Omp {
            ready: true,
            ..Default::default()
        };
        let sent = adapter
            .command(Command::Prompt {
                text: text.clone(),
                attachments: vec![chat::Attachment::file(&legacy), image.clone()],
                mode: PromptMode::Send,
            })
            .unwrap();
        let request = &sent.writes[0];
        let message = request["message"].as_str().unwrap();
        assert_eq!(
            message,
            format!(
                "{text}\nImage inputs (in order):\n{}: {}\nUnlabeled image: {}",
                reference.token(),
                image.path.canonicalize().unwrap().display(),
                legacy.canonicalize().unwrap().display()
            )
        );
        let mut content = vec![json!({"type":"text","text":message})];
        content.extend(request["images"].as_array().unwrap().iter().cloned());
        let received = adapter
            .receive(json!({"type":"message_end","message":{
                "role":"user","timestamp":123,"content":content
            }}))
            .unwrap();
        let items = received
            .events
            .iter()
            .filter_map(|event| match event {
                Event::Item(item) => Some(&item.content),
                _ => None,
            })
            .collect::<Vec<_>>();
        assert_eq!(items.len(), 3);
        assert!(matches!(items[0], ItemContent::Text { text: restored, .. } if restored == &text));
        assert!(
            matches!(items[1], ItemContent::Image { reference: Some(r), description, .. }
                if r == &reference && description == &reference.label())
        );
        assert!(matches!(
            items[2],
            ItemContent::Image {
                reference: None,
                description,
                path, .. } if description.is_empty() && path.starts_with("data:image/")
        ));
    });
}

#[test]
fn nonimage_legacy_files_do_not_consume_managed_image_mapping_slots() {
    crate::chat::attachment_assets::with_test_image(|image| {
        let directory = tempfile::tempdir().unwrap();
        let document = directory.path().join("notes.txt");
        std::fs::write(&document, b"ordinary document").unwrap();
        let mut attachments = vec![image.clone()];
        attachments.extend((0..129).map(|_| chat::Attachment::file(document.clone())));
        let mut adapter = Omp {
            ready: true,
            ..Default::default()
        };
        let sent = adapter
            .command(Command::Prompt {
                text: image.reference.as_ref().unwrap().token(),
                attachments,
                mode: PromptMode::Send,
            })
            .unwrap();
        assert_eq!(sent.writes[0]["images"].as_array().unwrap().len(), 1);
        assert_eq!(
            sent.writes[0]["message"]
                .as_str()
                .unwrap()
                .matches("Attached file (read this exact path)")
                .count(),
            129
        );
    });
}

/// OMP is sent an image within its limit inline; any other file, such
/// as a spreadsheet, and a larger image go by their paths. The history
/// reads back as the reader's words, the image and the files.
#[test]
fn any_file_or_an_oversized_image_goes_by_its_path_and_replays_as_the_file() {
    crate::chat::attachment_assets::with_test_image(|image| {
        let directory = tempfile::tempdir().unwrap();
        let sheet = directory.path().join("10Gmail121226B (2) (1).xlsx");
        std::fs::write(&sheet, b"PK\x03\x04\x14\x00\x06\x00").unwrap();
        let large = directory.path().join("large.png");
        std::fs::write(&large, b"\x89PNG\r\n\x1a\n").unwrap();
        std::fs::OpenOptions::new()
            .write(true)
            .open(&large)
            .unwrap()
            .set_len(MAX_IMAGE + 1)
            .unwrap();
        let reference = image.reference.clone().unwrap();
        let text = format!("Total these and look at {}", reference.token());
        let mut adapter = Omp {
            ready: true,
            ..Default::default()
        };
        let sent = adapter
            .command(Command::Prompt {
                text: text.clone(),
                attachments: vec![
                    chat::Attachment::file(sheet.clone()),
                    image.clone(),
                    chat::Attachment::file(large.clone()),
                ],
                mode: PromptMode::Send,
            })
            .unwrap();
        let request = &sent.writes[0];
        let images = request["images"].as_array().unwrap();
        assert_eq!(images.len(), 1, "only the small image goes inline");
        let message = request["message"].as_str().unwrap();
        for path in [&sheet, &large] {
            let caption =
                super::super::file_references::caption(&path.canonicalize().unwrap()).unwrap();
            assert!(message.contains(&caption), "{message}");
        }

        let mut content = vec![json!({"type":"text","text":message})];
        content.extend(images.iter().cloned());
        let history = json!({"role":"user","id":"omp-files","content":content});
        let restored = adapter.message_items(&history, "user");
        assert!(
            matches!(&restored[0].content, ItemContent::Text { text: shown, .. } if shown == &text),
            "{restored:?}"
        );
        let files = restored
            .iter()
            .filter_map(|item| item.content.attached_file())
            .collect::<Vec<_>>();
        let sheet = sheet.canonicalize().unwrap();
        assert_eq!(files, [sheet.to_str().unwrap()]);
        assert!(restored.iter().any(|item| matches!(&item.content,
            ItemContent::Image { path, reference: None, .. } if std::path::Path::new(path) == large.canonicalize().unwrap())));
        assert!(restored.iter().any(|item| matches!(&item.content,
            ItemContent::Image { reference: Some(restored), .. } if restored == &reference)));
    });
}

/// The images of one message share its frame, which can be no larger than the
/// runtime writes.
#[test]
fn images_past_what_a_frame_holds_go_by_their_paths() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("screenshot.png");
    let mut png = super::super::file_references::tests::PIXEL.to_vec();
    png.resize(8 * 1024 * 1024, 0);
    std::fs::write(&path, png).unwrap();
    let mut adapter = Omp {
        ready: true,
        ..Default::default()
    };
    let sent = adapter
        .command(Command::Prompt {
            text: "Compare these".into(),
            attachments: vec![chat::Attachment::file(path.clone()); 4],
            mode: PromptMode::Send,
        })
        .unwrap();
    let request = &sent.writes[0];
    assert!(request.to_string().len() < 32 * 1024 * 1024);
    assert_eq!(request["images"].as_array().unwrap().len(), 2);
    let caption = super::super::file_references::caption(&path.canonicalize().unwrap()).unwrap();
    assert_eq!(
        request["message"]
            .as_str()
            .unwrap()
            .matches(&caption)
            .count(),
        2
    );
}

/// A prompt takes any number of stored images. Past those the image
/// list captions, the rest go by their paths, each after the label the
/// message names it by, and a replay restores each as that image.
#[test]
fn stored_images_past_the_list_go_by_path_and_keep_their_numbers() {
    crate::chat::attachment_assets::with_test_image(|first| {
        let mut attachments = vec![first];
        attachments.extend(
            (1..=super::super::image_references::MAX_IMAGE_LIST)
                .map(|index| crate::chat::attachment_assets::test_image(&format!("image {index}"))),
        );
        let text = attachments
            .iter()
            .map(|attachment| attachment.reference.as_ref().unwrap().token())
            .collect::<Vec<_>>()
            .join(" ");
        let mut adapter = Omp {
            ready: true,
            ..Default::default()
        };
        let sent = adapter
            .command(Command::Prompt {
                text: text.clone(),
                attachments: attachments.clone(),
                mode: PromptMode::Send,
            })
            .unwrap();
        let request = &sent.writes[0];
        let images = request["images"].as_array().unwrap();
        assert_eq!(images.len(), super::super::image_references::MAX_IMAGE_LIST);
        let last = attachments.last().unwrap();
        let reference = last.reference.as_ref().unwrap();
        let message = request["message"].as_str().unwrap();
        let path = crate::chat::attachment_assets::resolve(last)
            .unwrap()
            .path
            .canonicalize()
            .unwrap();
        let caption =
            super::super::file_references::labeled_caption(Some(reference), &path).unwrap();
        assert!(caption.starts_with(&format!("{} Attached file", reference.token())));
        assert!(message.contains(&format!("\n{caption}\n")), "{message}");

        let mut content = vec![json!({"type":"text","text":message})];
        content.extend(images.iter().cloned());
        let history = json!({"role":"user","id":"omp-many","content":content});
        let restored = adapter.message_items(&history, "user");
        assert!(
            matches!(&restored[0].content, ItemContent::Text { text: shown, .. } if shown == &text),
            "{:?}",
            restored[0]
        );
        assert!(restored.iter().any(|item| matches!(&item.content,
            ItemContent::Image { path: shown, reference: Some(restored), description, .. }
                if restored == reference
                    && description == &reference.label()
                    && std::path::Path::new(shown) == path)));

        // A label whose receipt this device can't verify claims nothing.
        let forged = message.replace(
            &caption,
            &format!(
                "[Image 999999] {}",
                super::super::file_references::caption(&path).unwrap()
            ),
        );
        let mut content = vec![json!({"type":"text","text":forged})];
        content.extend(images.iter().cloned());
        let history = json!({"role":"user","id":"omp-forged","content":content});
        let restored = adapter.message_items(&history, "user");
        assert!(restored.iter().any(|item| matches!(&item.content,
            ItemContent::Image { path: shown, reference: None, description, .. }
                if shown.is_empty() && description.starts_with("Image 999999 is unavailable"))));
    });
}

#[test]
fn referenced_image_array_mapping_restores_only_verified_retained_history() {
    crate::chat::attachment_assets::with_test_image(|first| {
        let second = crate::chat::attachment_assets::test_image("second.png");
        let display = tempfile::tempdir().unwrap();
        let mut hinted = first.clone();
        hinted.path = display.path().join(first.path.file_name().unwrap());
        std::fs::copy(&second.path, &hinted.path).unwrap();
        let first_ref = first.reference.as_ref().unwrap();
        let second_ref = second.reference.as_ref().unwrap();
        let text = format!(
            "Earlier [Image 77777] was dark; compare new {} between {} after",
            second_ref.token(),
            first_ref.token()
        );
        let mut adapter = Omp {
            ready: true,
            ..Default::default()
        };
        let submitted = adapter
            .command(Command::Prompt {
                text: text.clone(),
                attachments: vec![hinted, second.clone()],
                mode: PromptMode::Send,
            })
            .unwrap();
        let request = &submitted.writes[0];
        let images = request["images"].as_array().unwrap();
        assert_eq!(images.len(), 2);
        assert_ne!(
            std::fs::read(&first.path).unwrap(),
            std::fs::read(&second.path).unwrap(),
            "image order fixture must contain different pixels"
        );
        assert_eq!(
            STANDARD
                .decode(images[1]["data"].as_str().unwrap())
                .unwrap(),
            std::fs::read(&first.path).unwrap()
        );
        assert_eq!(
            STANDARD
                .decode(images[0]["data"].as_str().unwrap())
                .unwrap(),
            std::fs::read(&second.path).unwrap()
        );
        let mut content = vec![json!({"type":"text","text":request["message"]})];
        content.extend(images.iter().cloned());
        let mut history = json!({"role":"user","id":"omp-images","content":content});
        let restored = adapter.message_items(&history, "user");
        assert!(
            matches!(&restored[0].content, ItemContent::Text { text: restored, .. } if restored == &text)
        );
        let identities = restored
            .iter()
            .filter_map(|item| match &item.content {
                ItemContent::Image {
                    reference: Some(reference),
                    ..
                } => Some(reference.id),
                _ => None,
            })
            .collect::<Vec<_>>();
        assert_eq!(identities, [second_ref.id, first_ref.id]);
        let message = request["message"].as_str().unwrap();
        assert!(
            !message.contains(&first_ref.device.to_string())
                && !message.contains(&first_ref.sha256)
                && !message.contains("<cagents"),
            "the model reads labels and paths, not bookkeeping"
        );
        // A transcript written with the old JSON list still restores.
        let mut legacy = history.clone();
        legacy["content"][0]["text"] = json!(format!(
            "{text}{}",
            super::super::image_references::legacy::image_list(&[
                Some(second_ref.clone()),
                Some(first_ref.clone())
            ])
            .unwrap()
        ));
        let legacy = adapter.message_items(&legacy, "user");
        assert!(
            matches!(&legacy[0].content, ItemContent::Text { text: restored, .. } if restored == &text)
        );
        assert!(
            matches!(&legacy[2].content, ItemContent::Image { reference: Some(r), .. } if r.id == first_ref.id)
        );
        let mut swapped = history.clone();
        let (a, b) = (
            format!("{}:", second_ref.token()),
            format!("{}:", first_ref.token()),
        );
        swapped["content"][0]["text"] =
            json!(message.replace(&a, "\0").replace(&b, &a).replace('\0', &b));
        assert_ne!(swapped["content"][0]["text"], json!(message));
        assert!(
            adapter
                .message_items(&swapped, "user")
                .iter()
                .all(|item| !matches!(
                    &item.content,
                    ItemContent::Image {
                        reference: Some(_),
                        ..
                    }
                )),
            "a label must name the pixels at its own position"
        );
        // The user's own text may contain the heading; only the last
        // one starts the list.
        let mut quoting = history.clone();
        let quoted = format!("Quote:\nImage inputs (in order):\n[Image 1]: /x.png\n{text}");
        quoting["content"][0]["text"] = json!(format!("{quoted}{}", &message[text.len()..]));
        let quoting = adapter.message_items(&quoting, "user");
        assert!(
            matches!(&quoting[0].content, ItemContent::Text { text: restored, .. } if restored == &quoted)
        );
        assert_eq!(
            quoting
                .iter()
                .filter(|item| matches!(
                    &item.content,
                    ItemContent::Image {
                        reference: Some(_),
                        ..
                    }
                ))
                .count(),
            2
        );
        history["content"][1]["data"] = json!(STANDARD.encode(b"different image"));
        let untrusted = adapter.message_items(&history, "user");
        assert!(
            matches!(&untrusted[0].content, ItemContent::Text { text: visible, .. } if visible.ends_with(&message[text.len()..]))
        );
        assert!(untrusted.iter().all(|item| !matches!(
            &item.content,
            ItemContent::Image {
                reference: Some(_),
                ..
            }
        )));
        history["content"] = json!(request["message"]);
        let unavailable = adapter.message_items(&history, "user");
        assert_eq!(
            unavailable.len(),
            1,
            "text-only provider history never manufactures image items"
        );
    });
}

/// Oh My Pi would hold a steered or queued message until something else
/// started a turn, so one that arrives after its turn ended starts the next.
#[test]
fn a_message_for_a_turn_that_has_ended_starts_the_next_one() {
    for mode in [PromptMode::Steer, PromptMode::Queue] {
        let mut adapter = Omp {
            ready: true,
            session_id: Some("original".into()),
            ..Default::default()
        };
        let sent = adapter
            .command(Command::Prompt {
                text: "next".into(),
                attachments: Vec::new(),
                mode,
            })
            .unwrap();
        assert_eq!(sent.writes[0]["type"], "prompt", "{mode:?}");
        assert!(adapter.queue.is_empty(), "{mode:?}");
    }
}

#[test]
fn branching_restores_the_selected_prompt_after_the_confirmed_session_reset() {
    let mut adapter = Omp {
        ready: true,
        session_id: Some("original".into()),
        ..Default::default()
    };
    assert!(
        adapter
            .command(Command::SetInterruptMode {
                mode: "unknown".into()
            })
            .is_err()
    );
    let timing = adapter
        .command(Command::SetInterruptMode {
            mode: "wait".into(),
        })
        .unwrap();
    assert_eq!(timing.writes[0]["type"], "set_interrupt_mode");
    assert_eq!(timing.writes[0]["mode"], "wait");
    adapter.activity.start_turn();
    let prompt = |mode| Command::Prompt {
        text: "next".into(),
        attachments: Vec::new(),
        mode,
    };
    assert!(adapter.command(prompt(PromptMode::Send)).is_err());
    let queued = adapter.command(prompt(PromptMode::Queue)).unwrap();
    assert!(queued.writes.is_empty());
    assert!(queued.prompt_queued);
    let queued_id = match &queued.events[0] {
        Event::QueueChanged(messages) => {
            assert_eq!(messages.len(), 1);
            assert_eq!(messages[0].text, "next");
            messages[0].id.clone()
        }
        other => panic!("expected QueueChanged, got {other:?}"),
    };
    adapter
        .command(Command::RemoveQueued { id: queued_id })
        .unwrap();
    assert!(
        adapter
            .command(Command::Branch {
                id: Some("entry-exact".into())
            })
            .is_err()
    );
    adapter.activity.end_turn();
    let branch = adapter
        .command(Command::Branch {
            id: Some("entry-exact".into()),
        })
        .unwrap();
    assert_eq!(branch.writes[0]["entryId"], "entry-exact");
    let response = adapter.receive(json!({"type":"response","id":branch.writes[0]["id"],"command":"branch","success":true,"data":{"text":"Selected prompt"}})).unwrap();
    assert!(response.events.contains(&Event::Ready(false)));
    assert!(
        !response
            .events
            .iter()
            .any(|event| matches!(event, Event::Composer { .. }))
    );
    let state = adapter.receive(json!({"type":"response","id":response.writes[0]["id"],"command":"get_state","success":true,"data":{"sessionId":"branched","isStreaming":false,"interruptMode":"wait","queuedMessages":{"followUp":[]}}})).unwrap();
    let reset = state
        .events
        .iter()
        .position(|event| matches!(event, Event::Reset { .. }))
        .unwrap();
    let draft = state
        .events
        .iter()
        .position(
            |event| matches!(event, Event::Composer { text, .. } if text == "Selected prompt"),
        )
        .unwrap();
    assert!(reset < draft);
    assert_eq!(adapter.session_id.as_deref(), Some("branched"));
    assert!(state.events.contains(&Event::InterruptMode("wait".into())));
}

/// The mode a chat is left with once `events` reach one that worked in `before`.
fn mode_after(before: Option<&str>, events: Vec<Event>) -> Option<String> {
    let mut chat = crate::chat::Snapshot {
        permission_mode: before.map(Into::into),
        ..Default::default()
    };
    crate::chat::runtime::project_events_for_test(&mut chat, events);
    chat.permission_mode
}

/// Oh My Pi goes on in the branch with the mode its command line gave it, so
/// the agents the chat starts are held to that one: never to asking when it
/// is known, nor to a wider one, and to asking when it isn't.
#[test]
fn a_branch_keeps_the_approval_mode_the_process_holds() {
    for mode in [Some("always-ask"), Some("write"), Some("yolo"), None] {
        let mut adapter = Omp {
            ready: true,
            session_id: Some("original".into()),
            approval_mode: mode,
            ..Default::default()
        };
        let branch = adapter
            .command(Command::Branch {
                id: Some("entry".into()),
            })
            .unwrap();
        let answered = adapter
            .receive(json!({
                "type": "response", "id": branch.writes[0]["id"], "command": "branch",
                "success": true, "data": {"text": "Selected prompt"},
            }))
            .unwrap();
        let state = write(&answered, "get_state");
        let switched = adapter.receive(state_reply(&state, "branched")).unwrap();
        assert!(
            switched
                .events
                .iter()
                .any(|event| matches!(event, Event::Reset { .. }))
        );
        assert_eq!(adapter.session_id.as_deref(), Some("branched"));
        // Whatever was shown before, only the mode the process holds is kept.
        assert_eq!(mode_after(mode, switched.events.clone()).as_deref(), mode);
        assert_eq!(mode_after(Some("yolo"), switched.events).as_deref(), mode);
    }
}

/// Reading the history again clears the chat too, in the same process.
#[test]
fn reading_the_history_again_keeps_the_approval_mode() {
    for mode in [Some("write"), None] {
        let mut adapter = Omp {
            session_id: Some("current".into()),
            approval_mode: mode,
            history_recovery_deadline: Some(Instant::now() + HISTORY_RECOVERY_TIMEOUT),
            history_retry: Some(HistoryRetry {
                cursor: None,
                discard_prefix: true,
                probe_at: None,
            }),
            ..Default::default()
        };
        let mut step = Step::default();
        adapter.load_history_when_idle(&mut step);
        assert!(
            step.events
                .iter()
                .any(|event| matches!(event, Event::Reset { .. }))
        );
        assert_eq!(mode_after(Some("yolo"), step.events).as_deref(), mode);
    }
}

/// `abort` spares a subagent run as a background job, and OMP's RPC has
/// no command that stops one, so neither is offered.
#[test]
fn a_background_job_is_neither_stopped_by_abort_nor_stoppable_alone() {
    let mut adapter = Omp {
        ready: true,
        ..Default::default()
    };
    adapter.activity.start_turn();
    let interrupt = adapter.command(Command::Interrupt).unwrap();
    assert_eq!(interrupt.writes[0]["type"], "abort");
    let started = adapter.receive(json!({"type":"subagent_lifecycle","payload":{"id":"child","status":"started","detached":true,"progress":{"id":"child","status":"running"}}})).unwrap();
    assert!(started.events.iter().any(
        |event| matches!(event, Event::Subagent { id, background: Some(true), .. } if id == "child")
    ));
    assert!(
        adapter
            .command(Command::StopSubagent { id: "child".into() })
            .is_err()
    );
    let aborted = adapter.receive(json!({"type":"subagent_progress","payload":{"progress":{"id":"child","status":"aborted"}}})).unwrap();
    assert!(aborted.events.iter().any(|event| matches!(event, Event::Subagent { id, status: Some(ToolStatus::Stopped), .. } if id == "child")));
}

fn subagent_lifecycle(adapter: &mut Omp, id: &str, status: &str) -> Step {
    adapter
        .receive(json!({"type":"subagent_lifecycle","payload":{
            "id":id,"status":status,"detached":true
        }}))
        .unwrap()
}

fn request_subagent_roster(adapter: &mut Omp) -> Value {
    adapter
        .command(Command::Refresh)
        .unwrap()
        .writes
        .into_iter()
        .find(|request| request["type"] == "get_subagents")
        .expect("refresh requests the subagent roster")
}

fn subagent_roster(adapter: &mut Omp, request: Value, rows: Value) -> Step {
    adapter
        .receive(
            json!({"type":"response","id":request["id"],"command":"get_subagents",
                "success":true,"data":{"subagents":rows}
            }),
        )
        .unwrap()
}

#[test]
fn subagent_roster_preserves_live_completion_and_still_discovers_other_children() {
    let mut adapter = Omp {
        ready: true,
        ..Default::default()
    };
    let started = subagent_lifecycle(&mut adapter, "child", "started");
    child_history_response(&mut adapter, &started, &[], true);
    let request = request_subagent_roster(&mut adapter);
    let completed = subagent_lifecycle(&mut adapter, "child", "completed");
    assert!(completed.events.iter().any(|event| matches!(event,
        Event::Subagent { id, status: Some(ToolStatus::Succeeded), background: Some(true), .. }
            if id == "child"
    )));

    let roster = subagent_roster(
        &mut adapter,
        request,
        json!([
            {"id":"child","status":"running","description":"Old name","detached":false,
             "progress":{"id":"child","status":"running"}},
            {"id":"child-other","status":"running","description":"Other child"}
        ]),
    );
    assert!(matches!(roster.events.as_slice(),
        [Event::Subagent { id, status: Some(ToolStatus::Running), .. }] if id == "child-other"
    ));
    assert_eq!(roster.writes.len(), 1);
    assert_eq!(roster.writes[0]["subagentId"], "child-other");
    assert_eq!(adapter.child_finished, ["child"]);

    let restarted = subagent_lifecycle(&mut adapter, "child", "started");
    assert!(restarted.events.iter().any(|event| matches!(event,
        Event::Subagent { id, status: Some(ToolStatus::Running), .. } if id == "child"
    )));
    assert!(adapter.child_finished.is_empty());
}

#[test]
fn subagent_roster_classifies_finished_children_before_admitting_rows_at_capacity() {
    let mut adapter = Omp {
        ready: true,
        ..Default::default()
    };
    subagent_lifecycle(&mut adapter, "child", "started");
    let request = request_subagent_roster(&mut adapter);
    subagent_lifecycle(&mut adapter, "child", "completed");
    subagent_lifecycle(&mut adapter, "next-finished", "aborted");
    for index in 0..MAX_CHILDREN - 2 {
        subagent_lifecycle(&mut adapter, &format!("running-{index}"), "started");
    }
    assert_eq!(adapter.children.len(), MAX_CHILDREN);

    let roster = subagent_roster(
        &mut adapter,
        request,
        json!([
            {"id":"new","status":"running"},
            {"id":"child","status":"running"}
        ]),
    );
    assert!(matches!(roster.events.as_slice(),
        [Event::Subagent { id, status: Some(ToolStatus::Running), .. }] if id == "new"
    ));
    assert_eq!(roster.writes.len(), 1);
    assert_eq!(roster.writes[0]["subagentId"], "new");
    assert_eq!(adapter.child_finished, ["next-finished"]);
    assert_eq!(adapter.children.len(), MAX_CHILDREN);
}

#[test]
fn subagent_roster_keeps_completion_after_a_live_start_evicts_the_child() {
    let mut adapter = Omp {
        ready: true,
        ..Default::default()
    };
    subagent_lifecycle(&mut adapter, "child", "started");
    for index in 0..MAX_CHILDREN - 1 {
        subagent_lifecycle(&mut adapter, &format!("running-{index}"), "started");
    }
    let request = request_subagent_roster(&mut adapter);
    subagent_lifecycle(&mut adapter, "child", "completed");
    subagent_lifecycle(&mut adapter, "new", "started");
    assert!(!adapter.children.contains_key("child"));
    assert_eq!(adapter.children.len(), MAX_CHILDREN);
    // This child can now be evicted to admit the stale row.
    subagent_lifecycle(&mut adapter, "running-0", "completed");

    let rows = json!([{"id":"child","status":"running"}]);
    let late = subagent_roster(&mut adapter, json!({"id":"previous"}), rows.clone());
    assert!(late.events.is_empty());
    let roster = subagent_roster(&mut adapter, request, rows.clone());
    assert!(roster.events.is_empty());
    assert!(roster.writes.is_empty());
    assert_eq!(adapter.child_finished, ["running-0"]);

    let request = request_subagent_roster(&mut adapter);
    let current = subagent_roster(&mut adapter, request, rows);
    assert!(matches!(current.events.as_slice(),
        [Event::Subagent { id, status: Some(ToolStatus::Running), .. }] if id == "child"
    ));
}

#[test]
fn subagent_roster_filters_finished_children_before_limiting_discovery() {
    let mut adapter = Omp {
        ready: true,
        ..Default::default()
    };
    let mut rows = Vec::new();
    for index in 0..MAX_CHILDREN {
        let id = format!("finished-{index}");
        subagent_lifecycle(&mut adapter, &id, "completed");
        rows.push(json!({"id":id,"status":"running"}));
    }
    rows.push(json!({"id":"new","status":"running"}));

    let request = request_subagent_roster(&mut adapter);
    let roster = subagent_roster(&mut adapter, request, Value::Array(rows));
    assert!(matches!(roster.events.as_slice(),
        [Event::Subagent { id, status: Some(ToolStatus::Running), .. }] if id == "new"
    ));
    assert_eq!(roster.writes.len(), 1);
    assert_eq!(roster.writes[0]["subagentId"], "new");
}

#[test]
fn subagent_roster_accepts_a_live_restart_before_the_reply() {
    let mut adapter = Omp {
        ready: true,
        ..Default::default()
    };
    subagent_lifecycle(&mut adapter, "child", "started");
    let request = request_subagent_roster(&mut adapter);
    subagent_lifecycle(&mut adapter, "child", "completed");
    subagent_lifecycle(&mut adapter, "child", "started");

    let roster = subagent_roster(
        &mut adapter,
        request,
        json!([{"id":"child","status":"running"}]),
    );
    assert!(matches!(roster.events.as_slice(),
        [Event::Subagent { id, status: Some(ToolStatus::Running), .. }] if id == "child"
    ));
}

#[test]
fn subagent_roster_refreshes_when_too_many_children_finish_in_flight() {
    let mut adapter = Omp {
        ready: true,
        ..Default::default()
    };
    let request = request_subagent_roster(&mut adapter);
    for index in 0..=MAX_ROSTER_FINISHED {
        subagent_lifecycle(&mut adapter, &format!("finished-{index}"), "completed");
    }

    let roster = subagent_roster(
        &mut adapter,
        request,
        json!([{"id":"finished-0","status":"running"}]),
    );
    assert!(roster.events.is_empty());
    assert_eq!(roster.writes.len(), 1);
    let retry = &roster.writes[0];
    assert_eq!(retry["type"], "get_subagents");
    let current = subagent_roster(
        &mut adapter,
        retry.clone(),
        json!([{"id":"new","status":"running"}]),
    );
    assert!(matches!(current.events.as_slice(),
        [Event::Subagent { id, status: Some(ToolStatus::Running), .. }] if id == "new"
    ));
}

/// Agents of one type are told apart by their short description; the
/// type names one only when it has none, and the task prompt never does.
#[test]
fn subagents_go_by_their_description_then_their_type() {
    for (payload, label) in [
        (
            json!({"id":"child","agent":"explore","description":" Map the parser\nin detail","task":"Long prompt","progress":{"id":"child","status":"running"}}),
            "Map the parser",
        ),
        (
            json!({"id":"child","agent":"explore","progress":{"id":"child","status":"running","description":"Read logs"}}),
            "Read logs",
        ),
        (
            json!({"id":"child","agent":"explore","description":" \n","task":"Long prompt","progress":{"id":"child","status":"running"}}),
            "explore",
        ),
    ] {
        let mut adapter = Omp {
            ready: true,
            ..Default::default()
        };
        let started = adapter
            .receive(json!({"type":"subagent_lifecycle","payload":payload}))
            .unwrap();
        assert!(
            started.events.iter().any(|event| matches!(event,
                Event::Subagent { id, kind, .. } if id == "child" && kind == label)),
            "{payload}"
        );
    }
    // OMP's progress frames name the agent's type, and their progress
    // need not repeat the description, which then still names it.
    let mut adapter = Omp {
        ready: true,
        ..Default::default()
    };
    adapter.receive(json!({"type":"subagent_lifecycle","payload":{"id":"child","agent":"explore","status":"started","description":"Map the parser","progress":{"id":"child","status":"running"}}})).unwrap();
    let progress = adapter.receive(json!({"type":"subagent_progress","payload":{"agent":"explore","task":"Long prompt","progress":{"id":"child","status":"running"}}})).unwrap();
    assert!(progress.events.iter().any(|event| matches!(event,
        Event::Subagent { id, kind, .. } if id == "child" && kind.is_empty())));
}

fn rpc_chunks(body: &[u8], chunk_size: usize) -> Vec<Value> {
    body.chunks(chunk_size)
        .enumerate()
        .map(|(index, data)| {
            json!({
                "type": "rpc_chunk",
                "chunkId": "rpc-1",
                "index": index,
                "count": body.len().div_ceil(chunk_size),
                "byteLength": body.len(),
                "data": STANDARD.encode(data),
            })
        })
        .collect()
}

#[test]
fn oversized_optional_child_history_preserves_parent_control() {
    const PACKET: usize = 256;
    let mut adapter = Omp {
        ready: true,
        chunks: chunks::Reader::with_limits(2048, PACKET, 512),
        ..Default::default()
    };
    adapter.activity.start_turn();
    let metadata = adapter.receive(json!({"type":"subagent_lifecycle","payload":{"progress":{"id":"child","status":"running"},"task":"review"}})).unwrap();
    let request_id = metadata.writes[0]["id"].as_str().unwrap();
    let data = json!({"messages": [
        {"role": "assistant", "timestamp": 1, "content": "€".repeat(250)},
    ]});
    // Use the field order OMP writes, and split a UTF-8 character at a
    // chunk boundary so the prefix cannot be parsed as a whole string.
    let body = format!(
        r#"{{"type":"response","id":"{request_id}","command":"get_subagent_messages","success":true,"data":{data}}}"#
    );
    assert!(
        body.as_bytes()
            .chunks(PACKET)
            .any(|part| std::str::from_utf8(part).is_err())
    );
    let mut frames = rpc_chunks(body.as_bytes(), PACKET);
    let last = frames.pop().unwrap();
    for frame in frames {
        assert!(adapter.receive(frame).unwrap().events.is_empty());
        assert!(adapter.child_requests.contains_key(request_id));
    }
    let dropped = adapter.receive(last).unwrap();
    assert!(dropped.events.iter().any(|event| matches!(event,
        Event::Subagent { id, description, .. }
            if id == "child" && description.contains("exceeds the display limit")
    )));
    assert!(!adapter.child_requests.contains_key(request_id));
    let live = adapter.receive(json!({"type":"subagent_event","payload":{"id":"child","event":{"type":"message_end","message":{"role":"assistant","timestamp":123,"content":[{"type":"text","text":"still live"}]}}}})).unwrap();
    assert!(
        live.events
            .iter()
            .any(|event| matches!(event, Event::SubagentItem { id, .. } if id == "child"))
    );
    assert!(adapter.command(Command::Interrupt).is_ok());
}

#[test]
fn required_history_larger_than_a_child_preview_completes_opening() {
    use crate::chat::runtime::history_test::HistoryHarness;

    const PACKET: usize = 256;
    let mut adapter = Omp {
        chunks: chunks::Reader::with_limits(2048, PACKET, 512),
        ..Default::default()
    };
    let page = adapter.history_page(None);
    let content = "Saved output\n".repeat(60);
    let response = json!({
        "type": "response", "command": "get_messages_page", "id": page["id"],
        "success": true, "data": {
            "messages": [{"role": "assistant", "timestamp": 1, "content": content}],
            "nextCursor": null,
        },
    });
    let mut history = HistoryHarness::default();
    for frame in rpc_chunks(&serde_json::to_vec(&response).unwrap(), PACKET) {
        history.apply_step(adapter.receive(frame).unwrap());
    }
    assert!(history.ready);
    assert!(history.items.iter().any(|item| matches!(
        &item.content, ItemContent::Text { text, .. } if text == &content
    )));
}

#[test]
fn child_partial_replaces_overlapping_history_and_preserves_configured_auto() {
    let mut adapter = Omp::default();
    let metadata = adapter.receive(json!({"type":"subagent_progress","payload":{"progress":{"id":"child","status":"running"}}})).unwrap();
    let live = json!({"type":"message_update","assistantMessageEvent":{"partial":{"role":"assistant","timestamp":123,"content":[{"type":"text","text":"hello world"}]},"type":"text_delta","contentIndex":0,"delta":" world"}});
    adapter
        .receive(json!({"type":"subagent_event","payload":{"id":"child","event":live}}))
        .unwrap();
    let hydrated = adapter.receive(json!({"type":"response","id":metadata.writes[0]["id"],"command":"get_subagent_messages","success":true,"data":{"messages":[{"role":"assistant","timestamp":123,"content":[{"type":"text","text":"hello world"}]}]}})).unwrap();
    assert!(
        !hydrated
            .events
            .iter()
            .any(|event| matches!(event, Event::SubagentTextDelta { .. }))
    );
    let items = child_items(&hydrated);
    assert!(
        matches!(items.as_slice(), [Item { content: ItemContent::Text { text, .. }, .. }] if text == "hello world")
    );
    let thinking = adapter
        .receive(json!({"type":"thinking_level_changed","thinkingLevel":"low","configured":"auto"}))
        .unwrap();
    assert!(thinking.events.iter().any(
        |event| matches!(event, Event::Models { reasoning:Some(level), .. } if level == "auto")
    ));
}

fn child_items(step: &Step) -> Vec<&Item> {
    step.events
        .iter()
        .filter_map(Event::subagent_items)
        .flat_map(|(_, items)| items)
        .collect()
}

fn undated(items: Vec<&Item>) -> Vec<Item> {
    let undate = |item: &Item| Item {
        at: None,
        ..item.clone()
    };
    items.into_iter().map(undate).collect()
}

fn child_failure_notices(step: &Step) -> Vec<(&str, &str)> {
    assert!(
        !step
            .events
            .iter()
            .any(|event| matches!(event, Event::Error { .. }))
    );
    step.events
        .iter()
        .filter_map(Event::subagent_items)
        .inspect(|(id, _)| assert_eq!(*id, "child"))
        .flat_map(|(_, items)| items)
        .filter_map(|item| {
            chat::failure::provider_error_text(crate::agent::Provider::Omp, item)
                .map(|reason| (item.id.as_str(), reason))
        })
        .collect()
}

fn child_reply(timestamp: u64, stop_reason: &str, reason: &str) -> Value {
    json!({
        "role":"assistant","timestamp":timestamp,"content":[],
        "stopReason":stop_reason,"errorMessage":reason
    })
}

fn child_frame(adapter: &mut Omp, event: Value) -> Step {
    adapter
        .receive(json!({"type":"subagent_event","payload":{"id":"child","event":event}}))
        .unwrap()
}

#[test]
fn child_history_keeps_only_the_last_failure_of_each_failed_exchange() {
    let mut adapter = Omp::default();
    let metadata = adapter
        .receive(json!({"type":"subagent_progress","payload":{
            "progress":{"id":"child","status":"failed"}
        }}))
        .unwrap();
    let hydrated = adapter
        .receive(json!({
            "type":"response","id":metadata.writes[0]["id"],"command":"get_subagent_messages",
            "success":true,"data":{"messages":[
                {"role":"user","timestamp":1,"content":"First request"},
                child_reply(2,"error","Retried"),
                child_reply(3,"error","First failure"),
                {"role":"user","timestamp":4,"content":"Second request"},
                child_reply(5,"error","Recovered"),
                child_reply(6,"stop",""),
                {"role":"user","timestamp":7,"content":"Third request"},
                child_reply(8,"error","API quota exhausted")
            ]}
        }))
        .unwrap();
    assert_eq!(
        child_failure_notices(&hydrated),
        [
            ("assistant:3:provider-error", "First failure"),
            ("assistant:8:provider-error", "API quota exhausted"),
        ]
    );
}

#[test]
fn live_child_errors_wait_for_terminal_end_and_share_history_identity() {
    let mut adapter = Omp::default();
    let metadata = adapter
        .receive(json!({"type":"subagent_progress","payload":{
            "progress":{"id":"child","status":"running"}
        }}))
        .unwrap();
    let retried = child_reply(1, "error", "Transient failure");
    let failed = child_reply(2, "error", "API quota exhausted");
    for event in [
        json!({"type":"agent_start"}),
        json!({"type":"message_end","message":retried}),
        json!({"type":"agent_end","isTerminal":false,"messages":[retried]}),
    ] {
        assert!(child_failure_notices(&child_frame(&mut adapter, event)).is_empty());
    }
    let hydrated = adapter
        .receive(json!({
            "type":"response","id":metadata.writes[0]["id"],"command":"get_subagent_messages",
            "success":true,"data":{"messages":[retried]}
        }))
        .unwrap();
    assert!(child_failure_notices(&hydrated).is_empty());
    assert!(
        child_failure_notices(&child_frame(
            &mut adapter,
            json!({"type":"message_end","message":failed})
        ))
        .is_empty()
    );
    let terminal = child_frame(
        &mut adapter,
        json!({"type":"agent_end","messages":[failed]}),
    );
    assert_eq!(
        child_failure_notices(&terminal),
        [("assistant:2:provider-error", "API quota exhausted"),]
    );
    let mut reopened = Omp::default();
    let metadata = reopened
        .receive(json!({"type":"subagent_progress","payload":{
            "progress":{"id":"child","status":"failed"}
        }}))
        .unwrap();
    let restored = reopened
        .receive(json!({
            "type":"response","id":metadata.writes[0]["id"],"command":"get_subagent_messages",
            "success":true,"data":{"messages":[failed]}
        }))
        .unwrap();
    assert_eq!(
        child_failure_notices(&restored),
        child_failure_notices(&terminal)
    );

    for event in [
        json!({"type":"agent_start"}),
        json!({"type":"message_end","message":child_reply(3,"error","Recovered")}),
        json!({"type":"message_end","message":child_reply(4,"stop","")}),
        json!({"type":"agent_end"}),
    ] {
        assert!(child_failure_notices(&child_frame(&mut adapter, event)).is_empty());
    }
}

#[test]
fn terminal_child_frame_can_settle_an_error_known_only_from_running_history() {
    let mut adapter = Omp::default();
    let metadata = adapter
        .receive(json!({"type":"subagent_progress","payload":{
            "progress":{"id":"child","status":"running"}
        }}))
        .unwrap();
    let hydrated = adapter
        .receive(json!({
            "type":"response","id":metadata.writes[0]["id"],"command":"get_subagent_messages",
            "success":true,"data":{"messages":[child_reply(1,"error","API quota exhausted")]}
        }))
        .unwrap();
    assert!(child_failure_notices(&hydrated).is_empty());
    let terminal = child_frame(&mut adapter, json!({"type":"agent_end","messages":[]}));
    assert_eq!(
        child_failure_notices(&terminal),
        [("assistant:1:provider-error", "API quota exhausted"),]
    );
    let repeated = child_frame(&mut adapter, json!({"type":"agent_end","messages":[]}));
    assert!(child_failure_notices(&repeated).is_empty());
}

fn child_progress(adapter: &mut Omp, status: &str) -> Step {
    adapter
        .receive(json!({"type":"subagent_progress","payload":{
            "progress":{"id":"child","status":status}
        }}))
        .unwrap()
}

fn child_failed(adapter: &mut Omp) -> Step {
    adapter
        .receive(json!({"type":"subagent_lifecycle","payload":{"id":"child","status":"failed"}}))
        .unwrap()
}

fn child_history_response(
    adapter: &mut Omp,
    request: &Step,
    messages: &[Value],
    success: bool,
) -> Step {
    adapter
        .receive(json!({
            "type":"response","id":request.writes[0]["id"],"command":"get_subagent_messages",
            "success":success,"data":{"messages":messages}
        }))
        .unwrap()
}

#[test]
fn buffered_child_failure_at_the_saved_reply_timestamp_stays_superseded() {
    for saw_message_end in [false, true] {
        let mut adapter = Omp::default();
        let requested = child_progress(&mut adapter, "running");
        let failed = child_reply(3, "error", "Recovered failure");
        let mut succeeded = child_reply(3, "stop", "");
        succeeded["content"] = json!([{"type":"text","text":"Recovered reply"}]);
        if saw_message_end {
            child_frame(&mut adapter, json!({"type":"message_end","message":failed}));
        }
        child_frame(
            &mut adapter,
            json!({"type":"agent_end","messages":[failed]}),
        );
        child_failed(&mut adapter);
        let hydrated = child_history_response(&mut adapter, &requested, &[failed, succeeded], true);
        assert!(child_failure_notices(&hydrated).is_empty());
        assert!(child_items(&hydrated).iter().any(|item| matches!(
            &item.content,
            ItemContent::Text { text, .. } if text == "Recovered reply"
        )));
    }
}

#[test]
fn child_history_overlap_leaves_an_identical_unfinished_message_live() {
    let mut adapter = Omp::default();
    let requested = child_progress(&mut adapter, "running");
    let message =
        json!({"role":"assistant","timestamp":123,"content":[{"type":"text","text":"Same reply"}]});
    child_frame(
        &mut adapter,
        json!({"type":"message_end","message":message}),
    );
    child_frame(
        &mut adapter,
        json!({"type":"message_start","message":{"role":"assistant","timestamp":123}}),
    );
    child_frame(
        &mut adapter,
        json!({"type":"message_update","assistantMessageEvent":{"type":"text_delta",
            "contentIndex":0,"delta":"Same reply","partial":message}}),
    );
    let hydrated = child_history_response(
        &mut adapter,
        &requested,
        std::slice::from_ref(&message),
        true,
    );
    let end = child_frame(
        &mut adapter,
        json!({"type":"message_end","message":message}),
    );
    let ids: Vec<_> = [child_items(&hydrated), child_items(&end)]
        .concat()
        .iter()
        .map(|item| item.id.as_str())
        .collect();
    assert_eq!(
        ids,
        [
            "assistant:123:0",
            "assistant:123:occurrence:2:0",
            "assistant:123:occurrence:2:0"
        ]
    );
}

#[test]
fn late_child_end_reuses_saved_reply_without_hiding_a_distinct_completion() {
    use crate::chat::runtime::history_test::HistoryHarness;

    for with_start in [false, true] {
        for same_completion in [false, true] {
            let mut adapter = Omp::default();
            let mut transcript = HistoryHarness::default();
            let requested = child_progress(&mut adapter, "running");
            transcript.apply(requested.events.clone());
            let saved = json!({"role":"assistant","timestamp":123,"completedAt":124,
                "stopReason":"stop","content":[{"type":"thinking","thinking":"Check the file"},
                    {"type":"text","text":"The records match."}]});
            let mut earlier = saved.clone();
            earlier["completedAt"] = 123.into();
            earlier["content"][1]["text"] = "The records match the copy.".into();
            if with_start {
                let start = child_frame(
                    &mut adapter,
                    json!({"type":"message_start","message":{
                        "role":"assistant","timestamp":123,"content":[]
                    }}),
                );
                assert!(start.events.is_empty());
            }
            let update = |adapter: &mut Omp, prefix: &str| {
                child_frame(
                    adapter,
                    json!({"type":"message_update","assistantMessageEvent":{
                        "partial":{"role":"assistant","timestamp":123,
                            "content":[{"type":"thinking","thinking":"Check the file"},
                                {"type":"text","text":prefix}]}
                    }}),
                )
            };
            assert!(update(&mut adapter, "The records").events.is_empty());
            transcript.apply_step(child_history_response(
                &mut adapter,
                &requested,
                &[earlier, saved.clone()],
                true,
            ));
            assert!(matches!(
                &transcript.snapshot.subagents[0].items[3].content,
                ItemContent::Text { text, .. } if text == "The records match."
            ));
            assert!(update(&mut adapter, "The records match").events.is_empty());
            let mut end = saved;
            if !same_completion {
                end["completedAt"] = 125.into();
            }
            transcript.apply_step(child_frame(
                &mut adapter,
                json!({"type":"message_end","message":end}),
            ));
            let rows: Vec<_> = transcript.snapshot.subagents[0]
                .items
                .iter()
                .map(|item| item.id.as_str())
                .collect();
            let mut expected = vec![
                "assistant:123:0",
                "assistant:123:1",
                "assistant:123:occurrence:2:0",
                "assistant:123:occurrence:2:1",
            ];
            if !same_completion {
                expected.extend([
                    "assistant:123:occurrence:3:0",
                    "assistant:123:occurrence:3:1",
                ]);
            }
            assert_eq!(rows, expected);
        }
    }
}

#[test]
fn late_child_end_and_summary_do_not_restore_an_old_failure() {
    let mut adapter = Omp::default();
    let requested = child_progress(&mut adapter, "running");
    let mut failed = child_reply(123, "error", "Earlier request failed");
    failed["content"] = json!([{"type":"text","text":"Reading records"}]);
    let succeeded = json!({"role":"assistant","timestamp":124,"stopReason":"stop",
        "content":[{"type":"text","text":"Read the records successfully."}]});
    let partial = json!({"role":"assistant","timestamp":123,
        "content":[{"type":"text","text":"Reading"}]});
    child_frame(
        &mut adapter,
        json!({"type":"message_update","assistantMessageEvent":{"partial":partial}}),
    );
    let hydrated =
        child_history_response(&mut adapter, &requested, &[failed.clone(), succeeded], true);
    assert!(child_failure_notices(&hydrated).is_empty());
    let end = child_frame(&mut adapter, json!({"type":"message_end","message":failed}));
    assert!(end.events.is_empty());
    let summary = child_frame(
        &mut adapter,
        json!({"type":"agent_end","messages":[failed]}),
    );
    assert!(summary.events.is_empty());
}

#[test]
fn child_history_reuses_keys_for_content_seen_before_metadata() {
    let mut adapter = Omp::default();
    let mut message = child_reply(123, "error", "API quota exhausted");
    message["provider"] = "anthropic".into();
    message["responseId"] = "msg_early".into();
    message["content"] = json!([{"type":"text","text":"Early reply"}]);
    let start = json!({"role":"assistant","timestamp":123,"provider":"anthropic","content":[]});
    child_frame(
        &mut adapter,
        json!({"type":"message_start","message":start}),
    );
    let mut partial = start;
    partial["content"] = message["content"].clone();
    let update = child_frame(
        &mut adapter,
        json!({"type":"message_update","assistantMessageEvent":{"partial":partial}}),
    );
    let live = child_frame(
        &mut adapter,
        json!({"type":"message_end","message":message}),
    );
    assert_eq!(update.events, live.events);
    let terminal = child_frame(
        &mut adapter,
        json!({"type":"agent_end","messages":[message]}),
    );
    assert_eq!(
        child_failure_notices(&terminal),
        [("assistant:123:provider-error", "API quota exhausted")]
    );
    let requested = child_progress(&mut adapter, "failed");
    let saved = child_history_response(&mut adapter, &requested, &[message], true);
    // Only the saved ones say when they came.
    assert_eq!(
        undated([child_items(&live), child_items(&terminal)].concat()),
        undated(child_items(&saved))
    );
}

#[test]
fn child_history_overlap_keeps_a_distinct_completed_response_with_equal_text() {
    let mut adapter = Omp::default();
    let requested = child_progress(&mut adapter, "running");
    let saved = json!({"role":"assistant","timestamp":123,"responseId":"msg_saved",
        "content":[{"type":"text","text":"Same reply"}],"stopReason":"stop"});
    let mut live = saved.clone();
    live["responseId"] = "msg_live".into();
    child_frame(&mut adapter, json!({"type":"message_end","message":live}));
    let hydrated = child_history_response(&mut adapter, &requested, &[saved], true);
    let ids: Vec<_> = child_items(&hydrated)
        .iter()
        .map(|item| item.id.as_str())
        .collect();
    assert_eq!(ids, ["assistant:123:0", "assistant:123:occurrence:2:0"]);
}

#[test]
fn replayed_child_end_closes_a_message_started_before_metadata() {
    let mut adapter = Omp::default();
    let start = json!({"role":"assistant","timestamp":123,"content":[]});
    child_frame(
        &mut adapter,
        json!({"type":"message_start","message":start}),
    );
    let requested = child_progress(&mut adapter, "running");
    let first = json!({"role":"assistant","timestamp":123,"stopReason":"stop",
        "content":[{"type":"text","text":"First reply"}]});
    child_frame(&mut adapter, json!({"type":"message_end","message":first}));
    child_history_response(&mut adapter, &requested, &[first], true);

    let next = child_frame(
        &mut adapter,
        json!({"type":"message_end","message":{"role":"assistant","timestamp":123,
            "content":[{"type":"text","text":"Second reply"}]}}),
    );
    assert!(
        matches!(next.events.as_slice(), [Event::SubagentItem { item, .. }]
        if item.id == "assistant:123:occurrence:2:0")
    );
}

#[test]
fn child_summary_without_a_row_leaves_the_next_occurrence_available() {
    let mut adapter = Omp::default();
    let summary = child_frame(
        &mut adapter,
        json!({"type":"agent_end","messages":[child_reply(123, "stop", "")]}),
    );
    assert!(summary.events.is_empty());

    let mut failed = child_reply(123, "error", "API quota exhausted");
    failed["content"] = json!([{"type":"text","text":"Failed reply"}]);
    let live = child_frame(&mut adapter, json!({"type":"message_end","message":failed}));
    let terminal = child_frame(
        &mut adapter,
        json!({"type":"agent_end","messages":[failed]}),
    );
    assert_eq!(
        child_failure_notices(&terminal),
        [("assistant:123:provider-error", "API quota exhausted")]
    );
    let requested = child_progress(&mut adapter, "failed");
    let saved = child_history_response(&mut adapter, &requested, &[failed], true);
    // Only the saved ones say when they came.
    assert_eq!(
        undated([child_items(&live), child_items(&terminal)].concat()),
        undated(child_items(&saved))
    );
}

#[test]
fn summary_only_child_failures_reuse_active_keys_and_distinguish_completed_responses() {
    let mut adapter = Omp::default();
    let start = json!({"role":"assistant","timestamp":123,"content":[]});
    child_frame(
        &mut adapter,
        json!({"type":"message_start","message":start}),
    );
    for (response_id, expected) in [
        ("msg_first", "assistant:123:provider-error"),
        ("msg_second", "assistant:123:occurrence:2:provider-error"),
    ] {
        let mut failed = child_reply(123, "error", "API quota exhausted");
        failed["responseId"] = response_id.into();
        let terminal = json!({"type":"agent_end","messages":[failed]});
        let step = child_frame(&mut adapter, terminal.clone());
        assert_eq!(
            child_failure_notices(&step),
            [(expected, "API quota exhausted")]
        );
        assert!(child_frame(&mut adapter, terminal).events.is_empty());
    }
}

fn child_retry_cannot_start(adapter: &mut Omp, failed: &Value) {
    for event in [
        json!({"type":"agent_start"}),
        json!({"type":"message_end","message":failed}),
        json!({"type":"agent_end","isTerminal":false,"messages":[failed]}),
        json!({"type":"auto_retry_end","success":false,"attempt":1,"finalError":"Retry continuation failed locally"}),
    ] {
        assert!(child_failure_notices(&child_frame(adapter, event)).is_empty());
    }
}

#[test]
fn failed_child_settles_a_retry_without_a_second_agent_end() {
    let mut adapter = Omp::default();
    let requested = child_progress(&mut adapter, "running");
    child_history_response(&mut adapter, &requested, &[], true);
    let failed = child_reply(1, "error", "API quota exhausted");
    child_retry_cannot_start(&mut adapter, &failed);
    assert_eq!(
        child_failure_notices(&child_progress(&mut adapter, "failed")),
        [("assistant:1:provider-error", "API quota exhausted")]
    );
    assert!(child_failure_notices(&child_failed(&mut adapter)).is_empty());
}

#[test]
fn failed_child_settles_once_after_history_and_buffered_events() {
    let failed = child_reply(1, "error", "API quota exhausted");
    for messages in [None, Some(&[][..]), Some(std::slice::from_ref(&failed))] {
        let mut adapter = Omp::default();
        let requested = child_progress(&mut adapter, "running");
        child_retry_cannot_start(&mut adapter, &failed);
        assert!(child_failure_notices(&child_failed(&mut adapter)).is_empty());
        let hydrated = child_history_response(
            &mut adapter,
            &requested,
            messages.unwrap_or_default(),
            messages.is_some(),
        );
        assert_eq!(
            child_failure_notices(&hydrated),
            [("assistant:1:provider-error", "API quota exhausted")]
        );
    }
}

#[test]
fn terminal_child_statuses_preserve_a_full_content_buffer_until_history_arrives() {
    let mut adapter = Omp::default();
    let requested = child_progress(&mut adapter, "running");
    for timestamp in 2..130 {
        child_frame(
            &mut adapter,
            json!({"type":"message_end","message":child_reply(timestamp,"stop","")}),
        );
    }
    child_progress(&mut adapter, "failed");
    child_failed(&mut adapter);

    let saved = json!({"role":"user","timestamp":1,"content":"Earlier saved prompt"});
    let hydrated = child_history_response(&mut adapter, &requested, &[saved], true);
    assert!(child_items(&hydrated).iter().any(|item| matches!(
        &item.content,
        ItemContent::Text { text, .. } if text == "Earlier saved prompt"
    )));
}

#[test]
fn child_retry_success_supersedes_a_failure_from_history_or_buffered_events() {
    let failed = child_reply(1, "error", "Transient failure");
    let succeeded = child_reply(2, "stop", "");
    for success_in_history in [true, false] {
        let mut adapter = Omp::default();
        let requested = child_progress(&mut adapter, "running");
        child_retry_cannot_start(&mut adapter, &failed);
        if !success_in_history {
            child_frame(&mut adapter, json!({"type":"agent_start"}));
            child_frame(
                &mut adapter,
                json!({"type":"message_end","message":succeeded}),
            );
        }
        // A failed child status can also follow a successful reply, for
        // example if the worker exits without the required result.
        assert!(child_failure_notices(&child_failed(&mut adapter)).is_empty());
        let mut messages = vec![failed.clone()];
        if success_in_history {
            messages.push(succeeded.clone());
        }
        let hydrated = child_history_response(&mut adapter, &requested, &messages, true);
        assert!(child_failure_notices(&hydrated).is_empty());
    }
}

#[test]
fn child_restart_during_hydration_keeps_the_preceding_runs_failure() {
    let mut adapter = Omp::default();
    let requested = child_progress(&mut adapter, "running");
    let first_prompt = json!({"role":"user","timestamp":1,"content":"First request"});
    let failed = child_reply(2, "error", "API quota exhausted");
    child_retry_cannot_start(&mut adapter, &failed);
    assert!(child_failure_notices(&child_failed(&mut adapter)).is_empty());
    child_progress(&mut adapter, "running");
    child_frame(
        &mut adapter,
        json!({"type":"message_end","message":{"role":"user","timestamp":3,"content":"Continue"}}),
    );
    child_frame(
        &mut adapter,
        json!({"type":"message_end","message":child_reply(4,"stop","")}),
    );
    let hydrated = child_history_response(&mut adapter, &requested, &[first_prompt], true);
    assert_eq!(
        child_failure_notices(&hydrated),
        [("assistant:2:provider-error", "API quota exhausted")]
    );
}

#[test]
fn stopped_child_history_keeps_its_saved_failure() {
    let mut adapter = Omp::default();
    let requested = child_progress(&mut adapter, "aborted");
    let failed = child_reply(1, "error", "API quota exhausted");
    let hydrated = child_history_response(&mut adapter, &requested, &[failed], true);
    assert_eq!(
        child_failure_notices(&hydrated),
        [("assistant:1:provider-error", "API quota exhausted")]
    );
}

// Reduced from a real OMP 18.2.9 rpc-ui Muse capture. This build ACKs
// ordinary prompts and emits agent_end, but never emits prompt_result.
fn captured_legacy_run(acknowledge: bool, stop_reason: &str) -> (Omp, crate::model::RunId, Value) {
    let mut adapter = Omp {
        ready: true,
        started: true,
        session_id: Some("01a131b1-7d42-7126-9a3c-e19d00316562".into()),
        ..Omp::default()
    };
    adapter.usage.cost_microusd = Some(0);
    let run = crate::model::RunId::new();
    let prompt = adapter
        .command_for_run(
            run,
            Command::Prompt {
                text: "Reply exactly: smoke test complete. Do not use tools.".into(),
                attachments: vec![],
                mode: PromptMode::Send,
            },
        )
        .unwrap();
    if acknowledge {
        adapter
            .receive(json!({
                "id":prompt.writes[0]["id"],"type":"response","command":"prompt","success":true
            }))
            .unwrap();
    }
    adapter.receive(json!({"type":"agent_start"})).unwrap();
    let message = json!({
        "role":"assistant","timestamp":1791835092020u64,
        "content":[{"type":"text","text":"smoke test complete"}],
        "usage":{"input":22426,"output":25,"cost":{"total":0.0022476}},
        "stopReason":stop_reason
    });
    let step = adapter
        .receive(json!({"type":"message_end","message":message}))
        .unwrap();
    assert!(step.events.iter().any(|event| matches!(event,
        Event::Item(Item { content: ItemContent::Text { text, thinking:false, .. }, .. })
            if text == "smoke test complete")));
    assert_eq!(
        step.events.contains(&Event::Execution {
            run,
            event: crate::agent_execution::ProviderEvent::Scope,
        }),
        acknowledge
    );
    (adapter, run, message)
}

#[test]
fn captured_legacy_terminal_turn_finishes_after_its_idle_probe_without_prompt_result() {
    use crate::{agent_execution::ProviderEvent, notifications::Kind};
    for (stop_reason, outcome) in [
        ("stop", Kind::Succeeded),
        ("aborted", Kind::Cancelled),
        ("error", Kind::Failed),
    ] {
        let (mut adapter, run, message) = captured_legacy_run(true, stop_reason);
        let end = adapter
            .receive(json!({"type":"agent_end","isTerminal":true,"messages":[message]}))
            .unwrap();
        assert!(end.events.iter().any(|event| matches!(event,
            Event::Execution { run: actual, event:ProviderEvent::Settled } if *actual == run)));
        assert!(end.events.iter().any(|event| matches!(event,
            Event::Usage(usage) if usage.input_tokens == 22426 && usage.output_tokens == 25)));
        assert!(!end.events.iter().any(|event| matches!(
            event,
            Event::Execution {
                event: ProviderEvent::Finished { .. },
                ..
            }
        )));
        let probe = end
            .writes
            .iter()
            .find(|frame| frame["type"] == "get_state")
            .unwrap();
        let stale = adapter
            .receive(
                json!({"type":"response","id":"old","command":"get_state","success":true,
            "data":{"sessionId":adapter.session_id,"isStreaming":false,"isCompacting":false}}),
            )
            .unwrap();
        assert!(stale.events.is_empty());
        let finished = adapter
            .receive(
                json!({"type":"response","id":probe["id"],"command":"get_state","success":true,
            "data":{"sessionId":adapter.session_id,"isStreaming":false,"isCompacting":false}}),
            )
            .unwrap();
        assert!(finished.events.iter().any(|event| matches!(event,
            Event::Execution { run:actual, event:ProviderEvent::Finished { outcome:actual_outcome } }
                if *actual == run && *actual_outcome == outcome)));
        assert!(adapter.execution.is_empty());
    }
}

#[test]
fn correlated_modern_result_wins_over_pending_legacy_probe() {
    use crate::{agent_execution::ProviderEvent, notifications::Kind};
    for (status, outcome) in [("aborted", Kind::Cancelled), ("error", Kind::Failed)] {
        let (mut adapter, run, message) = captured_legacy_run(true, "stop");
        let request = adapter.execution.meta().unwrap().request.clone();
        let end = adapter
            .receive(json!({"type":"agent_end","isTerminal":true,"messages":[message]}))
            .unwrap();
        let probe = end
            .writes
            .iter()
            .find(|frame| frame["type"] == "get_state")
            .unwrap();
        let modern = adapter
            .receive(json!({"type":"prompt_result","id":request,"status":status}))
            .unwrap();
        assert!(modern.events.iter().any(|event| matches!(event,
            Event::Execution { run: actual, event:ProviderEvent::Finished { outcome: actual_outcome } }
                if *actual == run && *actual_outcome == outcome)));
        let idle = adapter
            .receive(
                json!({"type":"response","id":probe["id"],"command":"get_state","success":true,
            "data":{"sessionId":adapter.session_id,"isStreaming":false,"isCompacting":false}}),
            )
            .unwrap();
        assert!(!idle.events.iter().any(|event| matches!(
            event,
            Event::Execution {
                event: ProviderEvent::Finished { .. },
                ..
            }
        )));
    }
}

#[test]
fn modern_idle_probe_waits_for_the_correlated_cost_cap_result() {
    use crate::{agent_execution::ProviderEvent, notifications::Kind};
    let mut adapter = Omp {
        ready: true,
        started: true,
        session_id: Some("session".into()),
        ..Omp::default()
    };
    let initial_probe = adapter.request("get_state");
    let mut initial_state = state_reply(&initial_probe, "session");
    initial_state["data"]["isSettled"] = true.into();
    adapter.receive(initial_state).unwrap();
    let run = crate::model::RunId::new();
    let prompt = adapter
        .command_for_run(
            run,
            Command::Prompt {
                text: "/run-with-image-steer".into(),
                attachments: vec![],
                mode: PromptMode::Send,
            },
        )
        .unwrap();
    let request = &prompt.writes[0]["id"];
    adapter
        .receive(json!({"type":"response","id":request,"command":"prompt","success":true}))
        .unwrap();
    adapter.receive(json!({"type":"agent_start"})).unwrap();
    // OMP can run a tool after a stop, then refuse the next model request
    // at the cost cap without emitting another assistant message.
    let message = json!({"role":"assistant","timestamp":1,"stopReason":"stop","content":[
        {"type":"text","text":"I'll check."},
        {"type":"toolCall","id":"read-1","name":"read","arguments":{"path":"README.md"}}
    ]});
    adapter
        .receive(json!({"type":"message_end","messageId":"assistant-1","message":message}))
        .unwrap();
    let end = adapter
        .receive(json!({"type":"agent_end","isTerminal":true,"yielded":true,"messages":[message]}))
        .unwrap();
    let probe = end
        .writes
        .iter()
        .find(|frame| frame["type"] == "get_state")
        .unwrap();
    // An extension's image steer can still be preparing outside the session
    // queue while RPC waits for it before writing the prompt's result.
    let mut state = state_reply(probe, "session");
    state["data"]["isSettled"] = true.into();
    let idle = adapter.receive(state).unwrap();
    let finished = |step: &Step| {
        step.events
            .iter()
            .filter_map(|event| match event {
                Event::Execution {
                    run,
                    event: ProviderEvent::Finished { outcome },
                } => Some((*run, *outcome)),
                _ => None,
            })
            .collect::<Vec<_>>()
    };
    assert!(finished(&idle).is_empty());
    assert_eq!(adapter.execution.run_id(), Some(run));

    let reason = "Cost cap reached: the next model request was not sent.";
    let receipt = json!({"type":"prompt_result","id":request,"status":"error","agentInvoked":true,
        "sessionSettled":false,"error":{"code":"cost_cap","message":reason,"retryable":false}});
    let result = adapter.receive(receipt.clone()).unwrap();
    assert_eq!(finished(&result), [(run, Kind::Failed)]);
    assert!(
        result
            .events
            .iter()
            .any(|event| matches!(event, Event::Error { message, .. } if message == reason))
    );
    assert!(adapter.execution.is_empty());
    assert!(finished(&adapter.receive(receipt).unwrap()).is_empty());
}

#[test]
fn terminal_run_usage_adds_current_run_once_to_prior_totals() {
    let (mut adapter, _, message) = captured_legacy_run(true, "stop");
    let before = chat::Usage {
        input_tokens: 100,
        output_tokens: 200,
        cost_microusd: Some(300),
        ..chat::Usage::default()
    };
    adapter.execution.meta_mut().unwrap().usage_before = before.clone();
    adapter.usage = before;
    let second =
        json!({"role":"assistant","usage":{"input":50,"output":10,"cost":{"total":0.0001}}});
    let end = adapter
        .receive(json!({"type":"agent_end","isTerminal":true,"messages":[message,second]}))
        .unwrap();
    assert!(end.events.iter().any(|event| matches!(event,
        Event::Usage(usage) if usage.input_tokens == 22576 && usage.output_tokens == 235 && usage.cost_microusd == Some(2647))));
    adapter.receive(json!({"type":"agent_start"})).unwrap();
    let later = adapter
        .receive(json!({"type":"agent_end","isTerminal":true,"messages":[second]}))
        .unwrap();
    assert!(
        !later
            .events
            .iter()
            .any(|event| matches!(event, Event::Usage(_)))
    );
    assert_eq!(adapter.usage.input_tokens, 22576);
    assert_eq!(adapter.usage.output_tokens, 235);
    assert_eq!(adapter.usage.cost_microusd, Some(2647));
}

#[test]
fn legacy_model_work_without_a_result_releases_on_exact_idle() {
    use crate::{agent_execution::ProviderEvent, notifications::Kind};

    for (acknowledge_before_start, stop_reason, stop, expected) in [
        (true, "stop", false, Kind::Succeeded),
        // A loop already running at the ACK can be an extension's, so how it
        // ended isn't this prompt's outcome, unless a Stop reached both.
        (false, "stop", false, Kind::Interrupted),
        (false, "error", false, Kind::Interrupted),
        (false, "aborted", false, Kind::Interrupted),
        (false, "aborted", true, Kind::Cancelled),
        (true, "toolUse", true, Kind::Cancelled),
        (true, "toolUse", false, Kind::Interrupted),
        (true, "", false, Kind::Interrupted),
    ] {
        let mut adapter = Omp {
            ready: true,
            started: true,
            session_id: Some("session".into()),
            ..Omp::default()
        };
        let prompt = || Command::Prompt {
            text: "Run the review".into(),
            attachments: vec![],
            mode: PromptMode::Send,
        };
        let run = RunId::new();
        let send = adapter.command_for_run(run, prompt()).unwrap();
        let ack = json!({"type":"response","id":send.writes[0]["id"],
            "command":"prompt","success":true});
        if acknowledge_before_start {
            adapter.receive(ack.clone()).unwrap();
        }
        adapter.receive(json!({"type":"agent_start"})).unwrap();
        if !acknowledge_before_start {
            adapter.receive(ack).unwrap();
            adapter.receive(json!({"type":"agent_start"})).unwrap();
        }
        let answer = adapter
            .receive(json!({"type":"message_end","message":{
                "role":"assistant","timestamp":1,"stopReason":stop_reason,"content":[]
            }}))
            .unwrap();
        assert_eq!(
            answer.events.contains(&Event::Execution {
                run,
                event: ProviderEvent::Scope,
            }),
            acknowledge_before_start
        );
        if stop {
            let interrupt = adapter.command(Command::Interrupt).unwrap();
            assert_eq!(interrupt.writes[0]["type"], "abort");
        }
        let ended = adapter.receive(json!({"type":"agent_end"})).unwrap();
        assert!(ended.events.contains(&Event::TurnSettled));
        assert_eq!(
            ended.execution_without_usage,
            (!acknowledge_before_start).then_some(run)
        );
        let ended_probe = ended
            .writes
            .iter()
            .find(|frame| frame["type"] == "get_state")
            .unwrap();

        // v18.2.x supplies a status-less receipt only for the later
        // local-only command. The receipt cannot finish this run.
        let local = adapter
            .command(Command::Slash {
                command: "/local-extension".into(),
            })
            .unwrap();
        let local_id = &local.writes[0]["id"];
        adapter
            .receive(json!({"type":"response","id":local_id,
                "command":"prompt","success":true}))
            .unwrap();
        let consumed = adapter
            .receive(json!({"type":"prompt_result","id":local_id,"agentInvoked":false}))
            .unwrap();
        assert!(
            !consumed
                .events
                .iter()
                .any(|event| matches!(event, Event::Execution { .. } | Event::TurnFinished { .. }))
        );
        let current_probe = consumed
            .writes
            .iter()
            .find(|frame| frame["type"] == "get_state")
            .unwrap();
        assert!(
            adapter
                .receive(state_reply(ended_probe, "session"))
                .unwrap()
                .events
                .is_empty()
        );
        assert!(adapter.command_for_run(RunId::new(), prompt()).is_err());

        let idle = adapter
            .receive(state_reply(current_probe, "session"))
            .unwrap();
        assert!(idle.events.contains(&Event::Execution {
            run,
            event: ProviderEvent::Finished { outcome: expected },
        }));
        // Every outcome reaches the conversation, an unknown one too.
        assert_eq!(
            idle.events
                .iter()
                .filter_map(|event| match event {
                    Event::TurnFinished { outcome, .. } => Some(*outcome),
                    _ => None,
                })
                .collect::<Vec<_>>(),
            [expected]
        );
        assert!(adapter.command_for_run(RunId::new(), prompt()).is_ok());
    }
}

#[test]
fn continuing_or_newer_turns_cannot_complete_a_legacy_terminal_probe() {
    use crate::agent_execution::ProviderEvent;
    for continuing in [json!({"isTerminal":false}), json!({"willContinue":true})] {
        let (mut adapter, _, message) = captured_legacy_run(true, "stop");
        let mut frame = continuing;
        frame["type"] = "agent_end".into();
        frame["messages"] = json!([message]);
        let step = adapter.receive(frame).unwrap();
        assert!(!step.events.iter().any(|event| matches!(
            event,
            Event::Execution {
                event: ProviderEvent::Settled | ProviderEvent::Finished { .. },
                ..
            }
        )));
        assert!(adapter.execution.meta().unwrap().observing());
        let resumed = adapter.receive(json!({"type":"agent_start"})).unwrap();
        assert!(!resumed.events.contains(&Event::TurnStarted));
        assert!(!resumed.events.contains(&Event::TurnStartConfirmed));
    }
    let (mut adapter, _, message) = captured_legacy_run(true, "stop");
    let end = adapter
        .receive(json!({"type":"agent_end","isTerminal":true,"messages":[message]}))
        .unwrap();
    let probe = end
        .writes
        .iter()
        .find(|frame| frame["type"] == "get_state")
        .unwrap();
    let newer = adapter.receive(json!({"type":"agent_start"})).unwrap();
    assert!(newer.events.contains(&Event::TurnStartConfirmed));
    let stale = adapter
        .receive(
            json!({"type":"response","id":probe["id"],"command":"get_state","success":true,
        "data":{"sessionId":adapter.session_id,"isStreaming":false,"isCompacting":false}}),
        )
        .unwrap();
    assert!(!stale.events.iter().any(|event| matches!(
        event,
        Event::Execution {
            event: ProviderEvent::Finished { .. },
            ..
        }
    )));
    // The old outcome remains available, but finishing it requires a new
    // idle reply obtained after the newer turn's terminal boundary.
    let later = adapter
        .receive(json!({"type":"agent_end","isTerminal":true}))
        .unwrap();
    let fresh = later
        .writes
        .iter()
        .find(|frame| frame["type"] == "get_state")
        .unwrap();
    let finished = adapter
        .receive(
            json!({"type":"response","id":fresh["id"],"command":"get_state","success":true,
        "data":{"sessionId":adapter.session_id,"isStreaming":false,"isCompacting":false}}),
        )
        .unwrap();
    assert!(finished.events.iter().any(|event| matches!(
        event,
        Event::Execution {
            event: ProviderEvent::Finished {
                outcome: crate::notifications::Kind::Succeeded
            },
            ..
        }
    )));
}

#[test]
fn legacy_probe_requires_explicit_idle() {
    use crate::agent_execution::ProviderEvent;
    for state in [
        json!({"isStreaming":false}),
        json!({"isCompacting":false}),
        json!({"isStreaming":true,"isCompacting":false}),
        json!({"isStreaming":false,"isCompacting":true}),
    ] {
        let (mut adapter, _, message) = captured_legacy_run(true, "stop");
        let end = adapter
            .receive(json!({"type":"agent_end","isTerminal":true,"messages":[message]}))
            .unwrap();
        let probe = end
            .writes
            .iter()
            .find(|frame| frame["type"] == "get_state")
            .unwrap();
        let mut state = state;
        state["sessionId"] = adapter.session_id.clone().into();
        let reply = adapter.receive(json!({"type":"response","id":probe["id"],"command":"get_state","success":true,"data":state})).unwrap();
        assert!(!reply.events.iter().any(|event| matches!(
            event,
            Event::Execution {
                event: ProviderEvent::Finished { .. },
                ..
            }
        )));
    }
}

#[test]
fn legacy_probe_ignores_idle_sample_from_before_maintenance() {
    use crate::{agent_execution::ProviderEvent, notifications::Kind};
    let (mut adapter, run, message) = captured_legacy_run(true, "stop");
    let end = adapter
        .receive(json!({"type":"agent_end","isTerminal":true,"messages":[message]}))
        .unwrap();
    let probe = end
        .writes
        .iter()
        .find(|frame| frame["type"] == "get_state")
        .unwrap();
    let session = adapter.session_id.clone().unwrap();
    adapter
        .receive(json!({"type":"auto_compaction_start"}))
        .unwrap();
    assert!(adapter.compacting());
    let stale = adapter.receive(state_reply(probe, &session)).unwrap();
    assert!(adapter.activity.is_busy() && adapter.execution.is_active());
    assert!(
        adapter.compacting(),
        "a stale idle sample ends no compaction"
    );
    assert!(!stale.events.iter().any(|event| matches!(
        event,
        Event::Execution {
            event: ProviderEvent::Finished { .. },
            ..
        } | Event::Status { busy: false, .. }
    )));

    let compacted = adapter
        .receive(json!({"type":"auto_compaction_end"}))
        .unwrap();
    assert!(!adapter.compacting());
    let probe = compacted
        .writes
        .iter()
        .find(|frame| frame["type"] == "get_state")
        .unwrap();
    let idle = adapter.receive(state_reply(probe, &session)).unwrap();
    assert!(idle.events.iter().any(|event| matches!(event,
        Event::Execution { run: actual, event: ProviderEvent::Finished { outcome: Kind::Succeeded } }
            if *actual == run)));
    assert!(adapter.execution.is_empty());
}

#[test]
fn legacy_statusless_consumed_prompt_is_correlated_and_finishes_once() {
    use crate::{agent_execution::ProviderEvent, notifications::Kind};
    let (mut adapter, run, _) = captured_legacy_run(true, "stop");
    let request = adapter.execution.meta().unwrap().request.clone();
    let unrelated = adapter
        .receive(json!({"type":"prompt_result","id":"old","agentInvoked":false}))
        .unwrap();
    assert!(!unrelated.events.iter().any(|event| matches!(
        event,
        Event::Execution {
            event: ProviderEvent::Finished { .. },
            ..
        }
    )));
    let result = adapter
        .receive(json!({"type":"prompt_result","id":request,"agentInvoked":false}))
        .unwrap();
    assert!(result.events.iter().any(|event| matches!(event,
        Event::Execution { run:actual, event:ProviderEvent::Finished { outcome:Kind::Succeeded } } if *actual == run)));
    let duplicate = adapter
        .receive(json!({"type":"prompt_result","id":request,"agentInvoked":false}))
        .unwrap();
    assert!(!duplicate.events.iter().any(|event| matches!(
        event,
        Event::Execution {
            event: ProviderEvent::Finished { .. },
            ..
        }
    )));
}

#[test]
fn accepted_prompt_finishes_only_from_its_correlated_prompt_result() {
    use crate::agent_execution::ProviderEvent;
    let mut adapter = Omp {
        ready: true,
        started: true,
        ..Omp::default()
    };
    let run = crate::model::RunId::new();
    let prompt = adapter
        .command_for_run(
            run,
            Command::Prompt {
                text: "owned prompt".into(),
                attachments: Vec::new(),
                mode: PromptMode::Send,
            },
        )
        .unwrap();
    let request = prompt.writes[0]["id"].clone();
    let old_end = adapter
        .receive(json!({"type":"agent_end","isTerminal":true}))
        .unwrap();
    assert!(
        !old_end
            .events
            .iter()
            .any(|event| matches!(event, Event::Execution { .. }))
    );
    adapter
        .receive(json!({"type":"response","command":"prompt","id":request,"success":true}))
        .unwrap();
    adapter.receive(json!({"type":"agent_start"})).unwrap();
    for pause in [
        json!({"type":"agent_end","isTerminal":false}),
        json!({"type":"agent_end","isTerminal":false,"yielded":false}),
    ] {
        let intermediate = adapter.receive(pause).unwrap();
        assert!(!intermediate.events.iter().any(|event| matches!(
            event,
            Event::Execution {
                event: ProviderEvent::Settled | ProviderEvent::Finished { .. },
                ..
            }
        )));
    }
    let end = adapter
        .receive(json!({"type":"agent_end","isTerminal":true}))
        .unwrap();
    assert!(end.events.iter().any(|event| matches!(event,
        Event::Execution { run: actual, event: ProviderEvent::Settled } if *actual == run)));
    assert!(!end.events.iter().any(|event| matches!(
        event,
        Event::Execution {
            event: ProviderEvent::Finished { .. },
            ..
        } | Event::TurnFinished { .. }
    )));
    let unrelated = adapter
        .receive(
            json!({"type":"prompt_result","id":"old","status":"completed","agentInvoked":true}),
        )
        .unwrap();
    assert!(
        !unrelated
            .events
            .iter()
            .any(|event| matches!(event, Event::Execution { .. }))
    );
    let result = adapter
        .receive(
            json!({"type":"prompt_result","id":request,"status":"aborted","agentInvoked":true}),
        )
        .unwrap();
    assert!(result.events.iter().any(|event| matches!(event,
        Event::Execution { run: actual, event: ProviderEvent::Finished { outcome: crate::notifications::Kind::Cancelled } } if *actual == run)));
    assert!(result.events.iter().any(|event| matches!(
        event,
        Event::TurnFinished {
            outcome: crate::notifications::Kind::Cancelled,
            ..
        }
    )));
    assert!(adapter.execution.is_empty());
    let next = crate::model::RunId::new();
    adapter
        .command_for_run(
            next,
            Command::Prompt {
                text: "next prompt".into(),
                attachments: Vec::new(),
                mode: PromptMode::Send,
            },
        )
        .unwrap();
    let late = adapter
        .receive(json!({"type":"agent_end","isTerminal":true}))
        .unwrap();
    assert!(
        !late
            .events
            .iter()
            .any(|event| matches!(event, Event::Execution { .. } | Event::TurnFinished { .. }))
    );
    assert_eq!(adapter.execution.run_id(), Some(next));
    assert!(!adapter.execution.meta().unwrap().settled());
}

#[test]
fn exact_result_and_terminal_boundary_publish_one_outcome_in_either_order() {
    use crate::{agent_execution::ProviderEvent, notifications::Kind};
    for result_first in [false, true] {
        let (mut adapter, run, mut message) = captured_legacy_run(true, "stop");
        let request = adapter.execution.meta().unwrap().request.clone();
        let result = json!({"type":"prompt_result","id":request,"agentInvoked":true,
            "status":"error","error":{"message":"Cost cap reached"}});
        let different_result = json!({"type":"prompt_result","id":request,"agentInvoked":true,
            "status":"aborted","error":{"message":"Different result"}});
        message["stopReason"] = "error".into();
        message["errorMessage"] = "The next model call exceeded its cost cap".into();
        let assistant = json!({"type":"message_end","message":message});
        let end = json!({"type":"agent_end","isTerminal":true,"messages":[message]});
        let frames = if result_first {
            let reply = json!({"type":"response","command":"prompt","id":request,
                "success":false,"error":"Different reply"});
            vec![
                result.clone(),
                result,
                different_result,
                reply,
                json!({"type":"agent_start"}),
                assistant,
                end.clone(),
                end,
            ]
        } else {
            vec![
                assistant,
                end.clone(),
                end,
                result.clone(),
                result,
                different_result,
            ]
        };
        let key = format!("omp-request:{request}");
        let mut events = Vec::new();
        for frame in frames {
            let before_end = result_first && frame["type"] != "agent_end";
            let step = adapter.receive(frame).unwrap();
            if before_end {
                assert!(adapter.activity.is_busy());
                assert!(!step.events.iter().any(|event| matches!(
                    event,
                    Event::TurnStarted
                        | Event::TurnStartConfirmed
                        | Event::TurnSettled
                        | Event::TurnFinished { .. }
                        | Event::Error { .. }
                        | Event::Execution {
                            event: ProviderEvent::Settled | ProviderEvent::Finished { .. },
                            ..
                        }
                )));
            }
            events.extend(step.events);
        }
        assert_eq!(
            events
                .iter()
                .filter_map(|event| match event {
                    Event::Execution {
                        run,
                        event: ProviderEvent::Finished { outcome },
                    } => Some((*run, *outcome)),
                    _ => None,
                })
                .collect::<Vec<_>>(),
            [(run, Kind::Failed)]
        );
        assert_eq!(
            events
                .iter()
                .filter_map(|event| match event {
                    Event::TurnFinished { key, outcome } => Some((key.as_deref(), *outcome)),
                    _ => None,
                })
                .collect::<Vec<_>>(),
            [(Some(key.as_str()), Kind::Failed)]
        );
        let usage = events
            .iter()
            .position(|event| {
                matches!(
                    event,
                    Event::Usage(usage) if usage.input_tokens == 22426 && usage.output_tokens == 25
                )
            })
            .expect("the terminal frame supplies the run's usage");
        let settled = events.iter().position(|event| matches!(
            event,
            Event::Execution { run: actual, event: ProviderEvent::Settled } if *actual == run
        )).expect("the result summary is frozen once");
        assert!(usage < settled);
        assert_eq!(
            events
                .iter()
                .filter_map(|event| match event {
                    Event::Error { message, .. } => Some(message.as_str()),
                    _ => None,
                })
                .collect::<Vec<_>>(),
            ["The next model call exceeded its cost cap"]
        );
        assert!(!adapter.activity.is_busy());
    }
}

#[test]
fn a_direct_prompt_reserves_admission_until_its_exact_disposition() {
    for terminal in ["refusal", "consumed", "result"] {
        let mut adapter = Omp {
            ready: true,
            started: true,
            session_id: Some("session".into()),
            ..Omp::default()
        };
        let prompt = || Command::Prompt {
            text: "One message".into(),
            attachments: vec![],
            mode: PromptMode::Send,
        };
        let sent = adapter.command(prompt()).unwrap();
        assert!(sent.events.contains(&Event::Status {
            busy: true,
            detail: "Working".into(),
        }));
        let id = &sent.writes[0]["id"];
        let probe = adapter.request("get_state");
        for frame in [
            state_reply(&probe, "session"),
            json!({"type":"response","command":"prompt","id":"older","success":false}),
            json!({"type":"response","command":"prompt","id":id}),
            abort_reply(&adapter.command(Command::Interrupt).unwrap().writes[0]),
        ] {
            let step = adapter.receive(frame).unwrap();
            assert!(
                !step
                    .events
                    .iter()
                    .any(|event| matches!(event, Event::Status { busy: false, .. }))
            );
            assert!(adapter.command(prompt()).is_err());
        }
        let frame = match terminal {
            "refusal" => json!({"type":"response","command":"prompt","id":id,"success":false}),
            "consumed" => json!({"type":"response","command":"prompt","id":id,"success":true,
                "data":{"agentInvoked":false}}),
            _ => json!({"type":"prompt_result","id":id,"status":"completed"}),
        };
        let finished = adapter.receive(frame).unwrap();
        assert!(finished.events.contains(&Event::Status {
            busy: false,
            detail: "Ready".into(),
        }));
        assert!(adapter.command(prompt()).is_ok());
    }
}

#[test]
fn a_direct_prompt_hands_admission_to_the_started_parent_in_either_order() {
    for ack_first in [false, true] {
        let mut adapter = Omp {
            ready: true,
            started: true,
            ..Omp::default()
        };
        let prompt = || Command::Prompt {
            text: "One message".into(),
            attachments: vec![],
            mode: PromptMode::Send,
        };
        let sent = adapter.command(prompt()).unwrap();
        let ack = json!({"type":"response","command":"prompt","id":sent.writes[0]["id"],
            "success":true});
        let start = json!({"type":"agent_start"});
        let sequence = if ack_first {
            [ack, start]
        } else {
            [start, ack]
        };
        for frame in sequence {
            adapter.receive(frame).unwrap();
            assert!(adapter.command(prompt()).is_err());
        }
        assert!(adapter.direct_prompt.is_none());
        adapter.receive(json!({"type":"agent_end"})).unwrap();
        assert!(adapter.command(prompt()).is_ok());
    }
}

#[test]
fn only_an_exact_unaccepted_prompt_can_report_a_refusal_for_recovery() {
    let mut adapter = Omp {
        ready: true,
        started: true,
        ..Omp::default()
    };
    let prompt = || Command::Prompt {
        text: "The person's request".into(),
        attachments: vec![],
        mode: PromptMode::Send,
    };
    let sent = adapter.command(prompt()).unwrap();
    let id = sent.writes[0]["id"].as_str().unwrap();
    assert!(
        matches!(sent.prompt_acknowledgement, Some(PromptAcknowledgement::Pending(ref request)) if request == id)
    );
    for frame in [
        json!({"type":"agent_start"}),
        json!({"type":"response","command":"prompt","id":"earlier","success":false}),
    ] {
        assert!(
            adapter
                .receive(frame)
                .unwrap()
                .prompt_acknowledgement
                .is_none()
        );
    }
    let refusal = json!({"type":"response","command":"prompt","id":id,"success":false,"error":"Another turn is running."});
    let refused = adapter.receive(refusal.clone()).unwrap();
    assert!(
        matches!(refused.prompt_acknowledgement, Some(PromptAcknowledgement::Settled { request, result: Err(error) })
        if request == id && error == "Oh My Pi refused the prompt. Another turn is running.")
    );
    assert!(adapter.activity.is_busy(), "the other turn is still active");

    adapter.receive(json!({"type":"agent_end"})).unwrap();
    let sent = adapter.command(prompt()).unwrap();
    let next = sent.writes[0]["id"].as_str().unwrap();
    assert!(
        adapter
            .receive(refusal)
            .unwrap()
            .prompt_acknowledgement
            .is_none()
    );
    let accepted = adapter
        .receive(json!({"type":"response","command":"prompt","id":next,"success":true}))
        .unwrap();
    assert!(
        matches!(accepted.prompt_acknowledgement, Some(PromptAcknowledgement::Settled { request, result: Ok(()) }) if request == next)
    );
    let failed_turn = json!({"type":"prompt_result","id":next,"agentInvoked":false,"status":"error","error":{"message":"Later failure"}});
    assert!(
        adapter
            .receive(failed_turn)
            .unwrap()
            .prompt_acknowledgement
            .is_none()
    );
}

#[test]
fn exact_acceptance_cannot_reuse_an_unscoped_start_that_has_already_ended() {
    let prompt = || Command::Prompt {
        text: "One message".into(),
        attachments: vec![],
        mode: PromptMode::Send,
    };
    for legacy_stop in [false, true] {
        let mut adapter = Omp {
            ready: true,
            started: true,
            session_id: Some("session".into()),
            ..Omp::default()
        };
        let sent = adapter.command(prompt()).unwrap();
        let ack = json!({"type":"response","command":"prompt","id":sent.writes[0]["id"],
            "success":true});
        adapter.receive(json!({"type":"agent_start"})).unwrap();
        let terminal = if legacy_stop {
            adapter
                .receive(json!({"type":"agent_end","isTerminal":false}))
                .unwrap();
            let stop = adapter.command(Command::Interrupt).unwrap();
            let probe = adapter.receive(abort_reply(&stop.writes[0])).unwrap();
            state_reply(&probe.writes[0], "session")
        } else {
            json!({"type":"agent_end"})
        };
        let retired = adapter.receive(terminal).unwrap();
        assert!(retired.events.contains(&Event::TurnSettled));
        let accepted = adapter.receive(ack).unwrap();
        for step in [retired, accepted] {
            assert!(
                !step
                    .events
                    .iter()
                    .any(|event| matches!(event, Event::Status { busy: false, .. }))
            );
        }
        assert!(adapter.command(prompt()).is_err());
        adapter.receive(json!({"type":"agent_start"})).unwrap();
        adapter.receive(json!({"type":"agent_end"})).unwrap();
        assert!(adapter.command(prompt()).is_ok());
    }
}

#[test]
fn legacy_direct_prompt_recovers_after_an_exact_post_ack_idle_sample() {
    use crate::{agent_execution::ProviderEvent, notifications::Kind};

    for managed in [false, true] {
        let mut adapter = Omp {
            ready: true,
            started: true,
            session_id: Some("session".into()),
            ..Omp::default()
        };
        let prompt = || Command::Prompt {
            text: "One message".into(),
            attachments: vec![],
            mode: PromptMode::Send,
        };
        let run = managed.then(RunId::new);
        let sent = if let Some(run) = run {
            adapter.command_for_run(run, prompt()).unwrap()
        } else {
            adapter.command(prompt()).unwrap()
        };
        let id = &sent.writes[0]["id"];
        adapter.receive(json!({"type":"agent_start"})).unwrap();
        adapter
            .receive(json!({"type":"message_end","message":{
                "role":"assistant","timestamp":1,"stopReason":"stop","content":[]
            }}))
            .unwrap();
        let ended = adapter.receive(json!({"type":"agent_end"})).unwrap();
        let pre_ack = ended
            .writes
            .iter()
            .find(|request| request["type"] == "get_state")
            .unwrap();
        let ack = json!({"type":"response","command":"prompt","id":id,"success":true});
        let accepted = adapter.receive(ack.clone()).unwrap();
        let [post_ack] = accepted.writes.as_slice() else {
            panic!("expected the exact acknowledgment to request one idle sample");
        };
        assert_eq!(post_ack["type"], "get_state");
        assert!(adapter.receive(ack).unwrap().writes.is_empty());
        assert!(adapter.command(prompt()).is_err());
        assert!(
            adapter
                .receive(state_reply(pre_ack, "session"))
                .unwrap()
                .events
                .is_empty()
        );

        let ready = adapter.receive(state_reply(post_ack, "session")).unwrap();
        assert!(ready.events.contains(&Event::Status {
            busy: false,
            detail: "Ready".into(),
        }));
        assert!(!ready.events.contains(&Event::TurnSettled));
        // The reply came before the acknowledgment that would tie it to
        // a managed prompt, so that turn ends without a known outcome.
        assert_eq!(
            ready
                .events
                .iter()
                .filter_map(|event| match event {
                    Event::TurnFinished { outcome, .. } => Some(*outcome),
                    _ => None,
                })
                .collect::<Vec<_>>(),
            run.map(|_| Kind::Interrupted)
                .into_iter()
                .collect::<Vec<_>>()
        );
        assert_eq!(
            ready.events.iter().find_map(|event| match event {
                Event::Execution {
                    run,
                    event: ProviderEvent::Finished { outcome },
                } => Some((*run, *outcome)),
                _ => None,
            }),
            run.map(|run| (run, Kind::Interrupted))
        );
        if managed {
            assert!(adapter.command_for_run(RunId::new(), prompt()).is_ok());
        } else {
            assert!(adapter.command(prompt()).is_ok());
        }
    }
}

#[test]
fn stopping_a_pending_slash_command_holds_managed_sends_for_its_receipt() {
    use crate::{agent_execution::ProviderEvent, notifications::Kind};
    let mut adapter = Omp {
        ready: true,
        started: true,
        session_id: Some("session".into()),
        async_slash_commands: Some(HashMap::from([(
            "slow-extension".to_owned(),
            AsyncSlashCommand::Extension,
        )])),
        ..Omp::default()
    };
    let prompt = |text: &str| Command::Prompt {
        text: text.into(),
        attachments: vec![],
        mode: PromptMode::Send,
    };
    let run = RunId::new();
    let send = adapter
        .command_for_run(run, prompt("/slow-extension"))
        .unwrap();
    let id = &send.writes[0]["id"];
    adapter
        .receive(json!({"type":"response","command":"prompt","id":id,"success":true}))
        .unwrap();
    let interrupt = adapter.command(Command::Interrupt).unwrap();
    let answered = adapter.receive(abort_reply(&interrupt.writes[0])).unwrap();
    assert!(answered.execution_capture.is_none());
    assert!(adapter.activity.is_busy(), "the command can still start");
    let stopped = expire_stop(&mut adapter);

    assert!(stopped.events.contains(&Event::Execution {
        run,
        event: ProviderEvent::Finished {
            outcome: Kind::Cancelled
        },
    }));
    assert!(matches!(
        &stopped.execution_capture,
        Some(ExecutionCapture::Discard { run: actual, .. }) if *actual == run
    ));
    assert!(!adapter.activity.is_busy());
    assert!(
        adapter
            .command_for_run(RunId::new(), prompt("Next"))
            .is_err()
    );

    adapter
        .receive(json!({"type":"prompt_result","id":id,"agentInvoked":false}))
        .unwrap();
    assert!(
        adapter
            .command_for_run(RunId::new(), prompt("Next"))
            .is_ok()
    );
}

/// A slash command stopped before the pane left its conversation can still
/// fail there, and is then told as that chat's failure, not the new one's.
#[test]
fn a_stopped_slash_command_that_fails_after_a_switch_is_an_earlier_chats() {
    for switched in [false, true] {
        let mut adapter = Omp {
            ready: true,
            started: true,
            session_id: Some("original".into()),
            async_slash_commands: Some(HashMap::from([(
                "slow-extension".to_owned(),
                AsyncSlashCommand::Extension,
            )])),
            ..Omp::default()
        };
        let state = adapter.request("get_state");
        let mut named = state_reply(&state, "original");
        named["data"]["sessionName"] = "Fix the parser".into();
        adapter.receive(named).unwrap();
        let send = adapter
            .command_for_run(
                RunId::new(),
                Command::Prompt {
                    text: "/slow-extension".into(),
                    attachments: vec![],
                    mode: PromptMode::Send,
                },
            )
            .unwrap();
        let id = &send.writes[0]["id"];
        adapter
            .receive(json!({"type":"response","command":"prompt","id":id,"success":true}))
            .unwrap();
        let interrupt = adapter.command(Command::Interrupt).unwrap();
        adapter.receive(abort_reply(&interrupt.writes[0])).unwrap();
        if switched {
            let state = adapter.request("get_state");
            adapter.receive(state_reply(&state, "new")).unwrap();
            assert_eq!(adapter.outcome_deadline(), None);
        } else {
            expire_stop(&mut adapter);
        }
        assert_eq!(
            adapter
                .unresolved_legacy_slash
                .as_ref()
                .map(|slash| slash.request.as_str()),
            id.as_str()
        );
        let failed = adapter
            .receive(json!({"type":"response","command":"prompt","id":id,
                "success":false,"error":"Cost cap reached."}))
            .unwrap();
        let expected = if switched {
            "“Fix the parser”, an earlier chat in this pane, failed: Cost cap reached."
        } else {
            "Cost cap reached."
        };
        assert_eq!(
            failed.detached_turn_content.unwrap().preview,
            expected,
            "switched: {switched}"
        );
    }
}

/// Lets the time a stopped prompt still has to start run out.
fn expire_stop(adapter: &mut Omp) -> Step {
    let deadline = adapter.outcome_deadline().expect("a stop is settling");
    assert!(
        adapter
            .expire_outcome(deadline - Duration::from_millis(1))
            .is_none()
    );
    let step = adapter.expire_outcome(deadline).unwrap();
    assert_eq!(adapter.outcome_deadline(), None);
    step
}

fn finished_as(step: &Step, run: RunId) -> Option<crate::notifications::Kind> {
    step.events.iter().find_map(|event| match event {
        Event::Execution {
            run: ended,
            event: crate::agent_execution::ProviderEvent::Finished { outcome },
        } if *ended == run => Some(*outcome),
        _ => None,
    })
}

/// OMP 18.2.9 answers an abort without proving that the prompt is gone, and
/// reports nothing of one it dropped. The chat says that it is stopping until
/// nothing has started for a while.
#[test]
fn stop_releases_an_acknowledged_prompt_that_never_started() {
    use crate::notifications::Kind;
    // Pressed early, OMP accepts the prompt before it answers the abort.
    for acknowledged_first in [true, false] {
        let (mut adapter, run, prompt) = managed_test_prompt();
        let ack = json!({"type":"response","command":"prompt",
            "id":prompt.writes[0]["id"],"success":true});
        if acknowledged_first {
            adapter.receive(ack.clone()).unwrap();
        }
        let interrupt = adapter.command(Command::Interrupt).unwrap();
        let abort = &interrupt.writes[0];
        if !acknowledged_first {
            adapter.receive(ack).unwrap();
        }
        let unrelated = adapter
            .receive(abort_reply(&json!({"id":"other"})))
            .unwrap();
        assert!(unrelated.events.is_empty());
        assert_eq!(adapter.outcome_deadline(), None);

        let answered = adapter.receive(abort_reply(abort)).unwrap();
        assert_eq!(finished_as(&answered, run), None);
        assert!(answered.events.contains(&Event::Status {
            busy: true,
            detail: chat::TURN_STOPPING.into(),
        }));
        let deadline = adapter.outcome_deadline().unwrap();
        assert!(deadline <= Instant::now() + STOPPED_PROMPT_GRACE);
        // OMP is idle before a loop starts too, so that proves nothing.
        let probe = adapter.request("get_state");
        let idle = adapter.receive(state_reply(&probe, "original")).unwrap();
        assert_eq!(finished_as(&idle, run), None);
        assert!(adapter.activity.is_busy());
        // Another press doesn't prolong the wait.
        let again = adapter.command(Command::Interrupt).unwrap();
        adapter.receive(abort_reply(&again.writes[0])).unwrap();
        assert_eq!(adapter.outcome_deadline(), Some(deadline));

        let released = expire_stop(&mut adapter);
        assert_eq!(finished_as(&released, run), Some(Kind::Cancelled));
        assert_eq!(released.execution_without_usage, Some(run));
        assert!(released.events.contains(&Event::Status {
            busy: false,
            detail: "Ready".into(),
        }));
        assert!(
            adapter
                .receive(abort_reply(abort))
                .unwrap()
                .events
                .is_empty()
        );
    }
}

#[test]
fn a_loop_that_starts_before_the_abort_is_answered_keeps_its_run() {
    let (mut adapter, run, prompt) = managed_test_prompt();
    adapter
        .receive(json!({"type":"response","command":"prompt",
            "id":prompt.writes[0]["id"],"success":true}))
        .unwrap();
    let interrupt = adapter.command(Command::Interrupt).unwrap();
    let started = adapter.receive(json!({"type":"agent_start"})).unwrap();
    assert!(started.writes.is_empty());
    let answered = adapter.receive(abort_reply(&interrupt.writes[0])).unwrap();
    assert!(answered.events.is_empty());
    assert_eq!(finished_as(&answered, run), None);
    assert!(adapter.activity.is_busy());
    assert_eq!(adapter.outcome_deadline(), None);
}

/// OMP 18.2.9 can answer the abort while it prepares the prompt, and start
/// the loop afterwards. That loop is the run's own, and is stopped too.
#[test]
fn a_loop_that_starts_after_the_answered_stop_is_stopped_too() {
    use crate::notifications::Kind;
    for reader in [true, false] {
        let (mut adapter, run, prompt) = managed_test_prompt();
        adapter
            .receive(json!({"type":"response","command":"prompt",
                "id":prompt.writes[0]["id"],"success":true}))
            .unwrap();
        let interrupt = if reader {
            adapter.interrupt_by_reader().unwrap()
        } else {
            adapter.command(Command::Interrupt).unwrap()
        };
        adapter.receive(abort_reply(&interrupt.writes[0])).unwrap();

        let started = adapter.receive(json!({"type":"agent_start"})).unwrap();
        let [abort] = started.writes.as_slice() else {
            panic!("expected one more abort, got {:?}", started.writes);
        };
        assert_eq!(abort["type"], "abort");
        assert_ne!(abort["id"], interrupt.writes[0]["id"]);
        assert!(started.events.contains(&Event::TurnStarted));
        assert_eq!(
            started.events.last(),
            Some(&Event::Status {
                busy: true,
                detail: chat::TURN_STOPPING.into(),
            })
        );
        assert_eq!(finished_as(&started, run), None);
        assert_eq!(adapter.outcome_deadline(), None);
        assert!(adapter.activity.is_busy());

        let answered = adapter.receive(abort_reply(abort)).unwrap();
        assert_eq!(answered.events.contains(&Event::ReaderStopAccepted), reader);
        adapter
            .receive(json!({"type":"message_end","message":{
                "role":"assistant","timestamp":1,"stopReason":"aborted","content":[]}}))
            .unwrap();
        let ended = adapter
            .receive(json!({"type":"agent_end","isTerminal":true}))
            .unwrap();
        assert_eq!(finished_as(&ended, run), None);
        let idle = adapter
            .receive(state_reply(&write(&ended, "get_state"), "original"))
            .unwrap();
        assert_eq!(finished_as(&idle, run), Some(Kind::Cancelled));
        assert!(!adapter.activity.is_busy());
    }
}

/// Another window can send a message while the first is stopping. The loop
/// that starts then answers it, so it isn't stopped.
#[test]
fn a_message_accepted_after_the_stop_keeps_its_loop() {
    use crate::notifications::Kind;
    for (sent_after_stop, accepted_before_stop_is_answered) in
        [(true, false), (true, true), (false, false)]
    {
        let (mut adapter, run, prompt) = managed_test_prompt();
        adapter
            .receive(json!({"type":"response","command":"prompt",
                "id":prompt.writes[0]["id"],"success":true}))
            .unwrap();
        let steer = |adapter: &mut Omp| {
            let sent = adapter
                .command(Command::Prompt {
                    text: "Do this instead".into(),
                    attachments: vec![],
                    mode: PromptMode::Steer,
                })
                .unwrap();
            assert_eq!(sent.writes[0]["type"], "steer");
            json!({"type":"response","command":"steer",
                "id":sent.writes[0]["id"],"success":true})
        };
        let early = (!sent_after_stop).then(|| steer(&mut adapter));
        let interrupt = adapter.command(Command::Interrupt).unwrap();
        let abort = abort_reply(&interrupt.writes[0]);
        let accepted = early.unwrap_or_else(|| steer(&mut adapter));
        let frames = if accepted_before_stop_is_answered {
            [accepted, abort]
        } else {
            [abort, accepted]
        };
        let ended = frames
            .into_iter()
            .filter_map(|frame| finished_as(&adapter.receive(frame).unwrap(), run))
            .collect::<Vec<_>>();
        // The run was stopped, whatever the later message starts.
        let expected: &[Kind] = if sent_after_stop {
            &[Kind::Cancelled]
        } else {
            &[]
        };
        assert_eq!(ended, expected);
        assert!(adapter.activity.is_busy());

        let started = adapter.receive(json!({"type":"agent_start"})).unwrap();
        assert_eq!(started.writes.is_empty(), sent_after_stop);
        assert_eq!(
            started.events.last(),
            Some(&Event::Status {
                busy: true,
                detail: if sent_after_stop {
                    "Working"
                } else {
                    chat::TURN_STOPPING
                }
                .into(),
            })
        );
        assert_eq!(adapter.outcome_deadline(), None);
    }
}

/// The abort of a loop that starts after all can make OMP drop a message it is
/// still taking in, as any Stop can. Whoever sent it gets it back.
#[test]
fn a_message_the_late_loops_abort_overtakes_goes_back() {
    let (mut adapter, _, prompt) = managed_test_prompt();
    adapter
        .receive(json!({"type":"response","command":"prompt",
            "id":prompt.writes[0]["id"],"success":true}))
        .unwrap();
    let interrupt = adapter.command(Command::Interrupt).unwrap();
    adapter.receive(abort_reply(&interrupt.writes[0])).unwrap();
    let (since, _) = hand(&mut adapter, "Do this instead", PromptMode::Steer);
    let started = adapter.receive(json!({"type":"agent_start"})).unwrap();
    let abort = write(&started, "abort");

    let taken = adapter.receive(answer(&since, None)).unwrap();
    assert_eq!(settled(&taken, &since), None);
    let stopped = adapter.receive(abort_reply(&abort)).unwrap();
    assert_eq!(settled(&stopped, &since), None);
    let mut state = state_reply(&write(&stopped, "get_state"), "original");
    state["data"]["queuedMessages"] = queues(&[], &[])["queuedMessages"].clone();
    state["data"]["queuedMessageCount"] = 0.into();
    let read = adapter.receive(state).unwrap();
    assert_eq!(
        settled(&read, &since),
        Some(Err(crate::chat::failure::OMP_PROMPT_STOPPED.into()))
    );
}

/// A reading can say that OMP works though no loop start was seen, and then
/// no frame says that the work has ended.
#[test]
fn a_stopped_prompt_reads_the_state_again_while_omp_works() {
    use crate::notifications::Kind;
    let (mut adapter, run, prompt) = managed_test_prompt();
    adapter
        .receive(json!({"type":"response","command":"prompt",
            "id":prompt.writes[0]["id"],"success":true}))
        .unwrap();
    let interrupt = adapter.command(Command::Interrupt).unwrap();
    adapter.receive(abort_reply(&interrupt.writes[0])).unwrap();
    let probe = adapter.request("get_state");
    let mut working = state_reply(&probe, "original");
    working["data"]["isStreaming"] = true.into();
    adapter.receive(working).unwrap();
    assert!(adapter.leave_stopped_prompt().is_none());

    let deadline = adapter.outcome_deadline().unwrap();
    let again = adapter.expire_outcome(deadline).unwrap();
    assert_eq!(finished_as(&again, run), None);
    assert!(adapter.activity.is_busy());
    assert!(adapter.outcome_deadline().unwrap() > deadline);
    adapter
        .receive(state_reply(&write(&again, "get_state"), "original"))
        .unwrap();
    let released = expire_stop(&mut adapter);
    assert_eq!(finished_as(&released, run), Some(Kind::Cancelled));
    assert!(!adapter.activity.is_busy());
}

/// The prompt's own report settles the Stop at once, without the wait.
#[test]
fn a_stopped_prompts_own_report_ends_it_at_once() {
    use crate::notifications::Kind;
    for (report, expected) in [
        (json!({"status":"aborted"}), Kind::Cancelled),
        (json!({"agentInvoked":false}), Kind::Cancelled),
        (json!({"status":"completed"}), Kind::Succeeded),
    ] {
        let (mut adapter, run, prompt) = managed_test_prompt();
        let id = &prompt.writes[0]["id"];
        adapter
            .receive(json!({"type":"response","command":"prompt","id":id,"success":true}))
            .unwrap();
        let interrupt = adapter.command(Command::Interrupt).unwrap();
        adapter.receive(abort_reply(&interrupt.writes[0])).unwrap();
        let mut frame = report;
        frame["type"] = "prompt_result".into();
        frame["id"] = id.clone();
        let ended = adapter.receive(frame).unwrap();
        assert_eq!(finished_as(&ended, run), Some(expected));
        assert!(!adapter.activity.is_busy());
        assert_eq!(adapter.outcome_deadline(), None);
    }
}

/// OMP 18.2.9 has images described and slash commands run before the loop,
/// neither of which an abort ends.
#[test]
fn a_stopped_prompt_that_omp_prepares_has_longer_to_start() {
    let mut adapter = Omp {
        ready: true,
        started: true,
        session_id: Some("session".into()),
        ..Omp::default()
    };
    let sent = adapter
        .command(Command::Prompt {
            text: "/review files".into(),
            attachments: vec![],
            mode: PromptMode::Send,
        })
        .unwrap();
    adapter
        .receive(json!({"type":"response","command":"prompt",
            "id":sent.writes[0]["id"],"success":true}))
        .unwrap();
    let interrupt = adapter.command(Command::Interrupt).unwrap();
    adapter.receive(abort_reply(&interrupt.writes[0])).unwrap();
    let wait = adapter.outcome_deadline().unwrap() - Instant::now();
    assert!(wait > STOPPED_PROMPT_GRACE && wait <= STOPPED_PREPARATION_GRACE);
    expire_stop(&mut adapter);
    assert!(!adapter.activity.is_busy());
}

#[test]
fn switching_conversations_preserves_a_finished_legacy_run() {
    use crate::{agent_execution::ProviderEvent, notifications::Kind};

    for (frozen, newer_loop, modern, expected) in [
        (false, false, false, Kind::Interrupted),
        (true, true, true, Kind::Interrupted),
        (true, false, false, Kind::Succeeded),
        // The newer loop can be the same prompt's, and hasn't ended.
        (true, true, false, Kind::Interrupted),
    ] {
        let (mut adapter, run, message) = captured_legacy_run(true, "stop");
        let request = adapter.execution.meta().unwrap().request.clone();
        let result = json!({"type":"prompt_result","id":request,"status":"completed"});
        if frozen {
            adapter
                .receive(json!({"type":"agent_end","isTerminal":true,"messages":[message]}))
                .unwrap();
            if newer_loop {
                adapter.receive(json!({"type":"agent_start"})).unwrap();
            }
        } else {
            adapter.receive(result.clone()).unwrap();
        }

        let state = adapter.request("get_state");
        let mut response = state_reply(&state, "different-conversation");
        if modern {
            response["data"]["isSettled"] = true.into();
        }
        let switched = adapter.receive(response).unwrap();
        assert!(matches!(
            &switched.events[..2],
            [
                Event::Execution {
                    run: actual,
                    event: ProviderEvent::Finished { outcome }
                },
                Event::Reset { .. }
            ] if *actual == run && *outcome == expected
        ));
        assert!(
            !switched
                .events
                .iter()
                .any(|event| matches!(event, Event::Error { .. } | Event::TurnFinished { .. }))
        );
        assert_eq!(
            adapter.session_id.as_deref(),
            Some("different-conversation")
        );
        let page = switched
            .writes
            .iter()
            .find(|frame| frame["type"] == "get_messages_page")
            .unwrap();
        adapter
            .receive(page_reply(page, "New history", None))
            .unwrap();
        let next = crate::model::RunId::new();
        adapter
            .command_for_run(
                next,
                Command::Prompt {
                    text: "Continue in the new conversation".into(),
                    attachments: vec![],
                    mode: PromptMode::Send,
                },
            )
            .unwrap();
        let late = adapter.receive(result).unwrap();
        assert!(
            !late
                .events
                .iter()
                .any(|event| matches!(event, Event::Execution { .. }))
        );
        let refused = adapter
            .receive(json!({"type":"response","id":request,"command":"prompt",
                "success":false,"error":"A refusal from the old conversation"}))
            .unwrap();
        assert!(refused.events.is_empty());
        assert!(refused.writes.is_empty());
        assert_eq!(adapter.execution.run_id(), Some(next));
    }
}

#[test]
fn newer_interactive_turn_finishes_while_older_managed_result_is_pending() {
    use crate::{agent_execution::ProviderEvent, notifications::Kind};
    let (mut adapter, run, message) = captured_legacy_run(true, "stop");
    let request = adapter.execution.meta().unwrap().request.clone();
    adapter
        .receive(json!({"type":"agent_end","isTerminal":true,"messages":[message]}))
        .unwrap();
    adapter.receive(json!({"type":"agent_start"})).unwrap();
    adapter
        .receive(json!({"type":"message_end","message":{
            "role":"assistant","timestamp":2,"stopReason":"stop",
            "content":[{"type":"text","text":"New conversation reply"}]
        }}))
        .unwrap();
    let newer = adapter
        .receive(json!({"type":"agent_end","isTerminal":true}))
        .unwrap();
    assert!(newer.events.contains(&Event::TurnFinished {
        key: None,
        outcome: Kind::Succeeded,
    }));
    assert_eq!(adapter.execution.run_id(), Some(run));

    let older = adapter
        .receive(json!({"type":"prompt_result","id":request,
            "status":"aborted","agentInvoked":true}))
        .unwrap();
    assert!(older.suppress_current_notification);
    assert!(older.events.iter().any(|event| matches!(event,
        Event::Execution { run: actual, event: ProviderEvent::Finished { outcome: Kind::Cancelled } }
            if *actual == run)));
}

#[test]
fn failed_assistant_message_keeps_provider_error_reason() {
    let mut adapter = Omp {
        ready: true,
        started: true,
        session_id: Some("01a131b1-7d42-7126-9a3c-e19d00316562".into()),
        ..Omp::default()
    };
    let prompt = adapter
        .command(Command::Prompt {
            text: "Hello".into(),
            attachments: vec![],
            mode: PromptMode::Send,
        })
        .unwrap();
    let message = json!({
        "role":"assistant","timestamp":1,"content":[],
        "stopReason":"error","errorMessage":"API quota exhausted"
    });
    let frames = [
        json!({"type":"response","command":"prompt","id":prompt.writes[0]["id"],"success":true}),
        json!({"type":"agent_start"}),
        json!({"type":"message_end","message":message}),
        json!({"type":"agent_end","isTerminal":true,"messages":[message]}),
    ];
    let mut events = Vec::new();
    for (index, frame) in frames.into_iter().enumerate() {
        let step = adapter.receive(frame).unwrap();
        if index < 3 {
            assert!(
                !step
                    .events
                    .iter()
                    .any(|event| matches!(event, Event::Error { .. })),
                "an intermediate reply must not surface a terminal error: {step:#?}"
            );
        }
        events.extend(step.events);
    }
    assert!(
        events.iter().any(|event| matches!(
            event,
            Event::TurnFinished {
                outcome: crate::notifications::Kind::Failed,
                ..
            }
        )),
        "the turn must have failed: {events:#?}"
    );
    assert!(
        events.iter().any(|event| matches!(event,
            Event::Error { message, fatal: false } if message == "API quota exhausted")),
        "provider reason was discarded: {events:#?}"
    );
    assert_eq!(
        events
            .iter()
            .filter(|event| matches!(event, Event::Error { .. }))
            .count(),
        1
    );
    let mut snapshot = chat::Snapshot {
        ready: true,
        ..Default::default()
    };
    chat::runtime::project_events_for_test(&mut snapshot, events);
    assert_eq!(snapshot.error.as_deref(), Some("API quota exhausted"));
    assert!(snapshot.ready);
    assert!(!snapshot.busy);
    let duplicate = adapter
        .receive(json!({"type":"agent_end","isTerminal":true}))
        .unwrap();
    assert!(
        !duplicate
            .events
            .iter()
            .any(|event| matches!(event, Event::Error { .. }))
    );
}

fn correlated_failure_events(
    adapter: &mut Omp,
    reason: Option<&str>,
    result_before_end: bool,
) -> Vec<Event> {
    let prompt = adapter
        .command_for_run(
            crate::model::RunId::new(),
            Command::Prompt {
                text: "Hello".into(),
                attachments: vec![],
                mode: PromptMode::Send,
            },
        )
        .unwrap();
    let request = prompt.writes[0]["id"].clone();
    let mut message = json!({
        "role":"assistant","timestamp":1,"content":[],"stopReason":"error"
    });
    if let Some(reason) = reason {
        message["errorMessage"] = reason.into();
    }
    let mut events = prompt.events;
    for frame in [
        json!({"type":"response","command":"prompt","id":request,"success":true}),
        json!({"type":"agent_start"}),
        json!({"type":"message_end","message":message}),
    ] {
        let step = adapter.receive(frame).unwrap();
        assert!(
            !step
                .events
                .iter()
                .any(|event| matches!(event, Event::Error { .. })),
            "an intermediate reply must not report an error: {step:#?}"
        );
        events.extend(step.events);
    }
    let end = json!({"type":"agent_end","isTerminal":true,"messages":[message]});
    let result = json!({
        "type":"prompt_result","id":request,"status":"error",
        "error":{"message":"Different prompt result reason"}
    });
    let terminal_frames = if result_before_end {
        [result, end]
    } else {
        [end, result]
    };
    for frame in terminal_frames {
        if frame["type"] == "prompt_result" {
            assert!(
                adapter.execution.is_active(),
                "the correlated result path must be live"
            );
        }
        events.extend(adapter.receive(frame).unwrap().events);
    }
    assert!(adapter.execution.is_empty());
    events
}

#[test]
fn correlated_terminal_error_snapshot_contains_provider_reason_once() {
    let mut adapter = Omp {
        ready: true,
        started: true,
        ..Omp::default()
    };
    let prompt = adapter
        .command_for_run(
            crate::model::RunId::new(),
            Command::Prompt {
                text: "Hello".into(),
                attachments: vec![],
                mode: PromptMode::Send,
            },
        )
        .unwrap();
    let request = &prompt.writes[0]["id"];
    let message = json!({
        "role":"assistant","timestamp":1,"content":[],
        "stopReason":"error","errorMessage":"API quota exhausted"
    });
    let mut events = prompt.events;
    for frame in [
        json!({"type":"response","command":"prompt","id":request,"success":true}),
        json!({"type":"agent_start"}),
        json!({"type":"message_end","message":message}),
        json!({"type":"agent_end","isTerminal":true,"messages":[message]}),
        json!({
            "type":"prompt_result","id":request,"status":"error",
            "error":{"message":"Different prompt result reason"}
        }),
    ] {
        events.extend(adapter.receive(frame).unwrap().events);
    }
    let error_events = events
        .iter()
        .filter(|event| matches!(event, Event::Error { .. }))
        .count();
    assert_eq!(
        error_events, 1,
        "the provider reason must be reported in Event::Error once: {events:?}"
    );
    let mut snapshot = chat::Snapshot {
        ready: true,
        ..Default::default()
    };
    chat::runtime::project_events_for_test(&mut snapshot, events);

    assert_eq!(snapshot.error.as_deref(), Some("API quota exhausted"));
    assert_eq!(snapshot.items.len(), 1, "items={:?}", snapshot.items);
    assert_eq!(snapshot.items[0].id, "assistant:1:provider-error");
    assert_eq!(
        chat::failure::provider_error_text(crate::agent::Provider::Omp, &snapshot.items[0]),
        Some("API quota exhausted")
    );
    assert!(snapshot.ready);
    assert!(!snapshot.busy);
}

#[test]
fn correlated_terminal_error_preserves_the_assistant_reason_once() {
    for result_before_end in [false, true] {
        let mut adapter = Omp {
            ready: true,
            started: true,
            ..Omp::default()
        };
        // Reusing the adapter also verifies that the report record resets
        // for a later turn rather than suppressing its provider error.
        for reason in ["API quota exhausted", "Next turn provider reason"] {
            let events = correlated_failure_events(&mut adapter, Some(reason), result_before_end);
            let errors = events
                .iter()
                .filter_map(|event| match event {
                    Event::Error { message, .. } => Some(message.as_str()),
                    _ => None,
                })
                .collect::<Vec<_>>();
            assert_eq!(
                errors,
                vec![reason],
                "the provider reason must be reported exactly once"
            );
            let mut snapshot = chat::Snapshot {
                ready: true,
                ..Default::default()
            };
            chat::runtime::project_events_for_test(&mut snapshot, events);
            assert_eq!(snapshot.error.as_deref(), Some(reason));
            assert!(!snapshot.busy);
        }
    }
}

#[test]
fn correlated_failure_without_assistant_reason_keeps_prompt_result_error() {
    let mut adapter = Omp {
        ready: true,
        started: true,
        ..Omp::default()
    };
    // Start with a reported assistant error to check that its text cannot
    // leak into later turns whose explanation is only in prompt_result.
    correlated_failure_events(&mut adapter, Some("Previous turn reason"), false);
    for result_before_end in [false, true] {
        for reason in [None, Some(""), Some(" \n ")] {
            let events = correlated_failure_events(&mut adapter, reason, result_before_end);
            let errors = events
                .iter()
                .filter_map(|event| match event {
                    Event::Error { message, .. } => Some(message.as_str()),
                    _ => None,
                })
                .collect::<Vec<_>>();
            assert_eq!(errors, vec!["Different prompt result reason"]);
            let mut snapshot = chat::Snapshot {
                ready: true,
                ..Default::default()
            };
            chat::runtime::project_events_for_test(&mut snapshot, events);
            assert_eq!(
                snapshot.error.as_deref(),
                Some("Different prompt result reason")
            );
        }
    }
}

type Notice = (
    crate::notifications::Evidence,
    crate::notifications::Content,
);

struct ManagedReplay {
    snapshot: chat::Snapshot,
    runs: Vec<(RunId, State, ResultSummary)>,
    notices: Vec<Notice>,
}

fn replay_managed_frames(
    adapter: &mut Omp,
    prompt: Step,
    frames: impl IntoIterator<Item = Value>,
) -> ManagedReplay {
    replay_managed_steps(
        prompt,
        frames
            .into_iter()
            .map(|frame| adapter.receive(frame).unwrap()),
    )
}

fn replay_managed_steps(prompt: Step, decoded: impl IntoIterator<Item = Step>) -> ManagedReplay {
    let (replay, outcome) = replay_prompt_steps(Command::Refresh, prompt, decoded);
    outcome.unwrap();
    replay
}

fn replay_prompt_steps(
    send_prompt: Command,
    prompt: Step,
    decoded: impl IntoIterator<Item = Step>,
) -> (ManagedReplay, Result<(), crate::chat::runtime::Rejection>) {
    use crate::{
        agent_execution::Update as RunUpdate,
        chat::runtime::{Handle, Update, preflight},
        model::LaunchRecipe,
    };

    struct Replay {
        steps: VecDeque<Step>,
        started: Option<crossbeam_channel::Sender<()>>,
    }
    impl Adapter for Replay {
        fn initialize(&mut self) -> Result<Step, String> {
            Ok(Step {
                events: vec![Event::Ready(true)],
                ..Default::default()
            })
        }

        fn command(&mut self, command: Command) -> Result<Step, String> {
            match command {
                Command::Refresh | Command::Prompt { .. } => {
                    if let Some(started) = self.started.take() {
                        started.send(()).unwrap();
                    }
                    self.steps
                        .pop_front()
                        .ok_or("fixture steps exhausted".into())
                }
                Command::Interrupt if self.steps.is_empty() => Ok(Step {
                    events: vec![Event::Status {
                        busy: false,
                        detail: "Fixture stopped".into(),
                    }],
                    ..Default::default()
                }),
                _ => Err("Unexpected fixture command".into()),
            }
        }

        fn receive(&mut self, _: Value) -> Result<Step, String> {
            Err("The decoded fixture has no provider writes".into())
        }
    }

    let mut steps = VecDeque::from([prompt]);
    steps.extend(decoded);
    steps.iter_mut().for_each(|step| step.writes.clear());
    let count = steps.len();

    let directory = crate::test_fixture::tempdir().unwrap();
    let spec = ProcessSpec::from(&LaunchRecipe {
        program: "/bin/cat".into(),
        arguments: Vec::new(),
        working_directory: directory.path().into(),
        environment: Default::default(),
        unset_environment: Default::default(),
    });
    let (started, first_command) = crossbeam_channel::bounded(1);
    let mut replay = Replay {
        steps,
        started: Some(started),
    };
    let mut initial = replay.initialize().unwrap();
    let store = preflight(&spec, &mut initial).unwrap();
    let (send, receive) = crossbeam_channel::unbounded();
    let (send_notice, receive_notices) = crossbeam_channel::unbounded();
    let handle = Handle::start(
        spec,
        Box::new(replay),
        initial,
        store,
        None,
        move |update| match update {
            Update::Execution {
                run,
                update: RunUpdate::Finished { state, result },
            } => {
                let _ = send.send((run, state, result));
            }
            Update::AttentionContext {
                evidence,
                content: Some(content),
            } => {
                let _ = send_notice.send((evidence, content));
            }
            _ => {}
        },
    )
    .unwrap();
    handle.check_update_readiness().unwrap();
    let outcome = std::thread::scope(|scope| {
        let prompt = scope.spawn(|| handle.try_command(send_prompt));
        first_command
            .recv_timeout(crate::test_timing::EVENTUALLY)
            .unwrap();
        // An interactive send waits for its receipt while the actor
        // processes the provider frames represented by Refresh here.
        for _ in 1..count {
            handle.command(Command::Refresh).unwrap();
        }
        prompt.join().unwrap()
    });
    let snapshot = handle.snapshot(None).unwrap();
    handle.close().unwrap();

    (
        ManagedReplay {
            snapshot,
            runs: receive.try_iter().collect(),
            notices: receive_notices.try_iter().collect(),
        },
        outcome,
    )
}

fn start_extension_run() -> (Omp, RunId, Step) {
    let mut adapter = Omp {
        ready: true,
        started: true,
        ..Omp::default()
    };
    adapter
        .receive(json!({"type":"available_commands_update",
        "commands":[{"name":"wait-for-extension","source":"extension"}]}))
        .unwrap();
    let run = RunId::new();
    let prompt = adapter
        .command_for_run(
            run,
            Command::Prompt {
                text: "/wait-for-extension".into(),
                attachments: vec![],
                mode: PromptMode::Send,
            },
        )
        .unwrap();
    (adapter, run, prompt)
}

#[test]
fn modern_extension_result_without_an_observed_turn_discards_conversation_usage() {
    let (mut adapter, run, prompt) = start_extension_run();
    let request = &prompt.writes[0]["id"];
    let frames = [
        json!({"type":"response","id":request,"command":"prompt","success":true}),
        json!({"type":"response","command":"get_session_stats","success":true,
            "data":{"tokens":{"input":31,"output":17},"cost":0.001}}),
        json!({"type":"prompt_result","id":request,"status":"aborted","agentInvoked":true}),
    ];

    let ManagedReplay {
        snapshot,
        runs: updates,
        ..
    } = replay_managed_frames(&mut adapter, prompt, frames);
    assert_eq!(updates, [(run, State::Cancelled, ResultSummary::default())]);
    assert_eq!(snapshot.usage.input_tokens, 31);
    assert_eq!(snapshot.usage.output_tokens, 17);
}

#[test]
fn local_only_acknowledgement_and_refusal_discard_an_independent_turn() {
    const REFUSAL: &str = "Extension command refused";
    for (response, state, diagnostic) in [
        (
            json!({"success":true,"data":{"agentInvoked":false}}),
            State::Succeeded,
            None,
        ),
        (
            json!({"success":false,"error":REFUSAL}),
            State::Failed,
            Some(REFUSAL.into()),
        ),
    ] {
        let (mut adapter, run, prompt) = start_extension_run();
        let request = &prompt.writes[0]["id"];
        let answer = json!({"role":"assistant","timestamp":1,"stopReason":"error",
            "errorMessage":"Independent turn failed",
            "content":[{"type":"text","text":"Independent reply"}],
            "usage":{"input":31,"output":17}});
        let mut steps: Vec<_> = [
            json!({"type":"agent_start"}),
            json!({"type":"message_end","message":answer}),
            json!({"type":"agent_end","isTerminal":true,"messages":[answer]}),
        ]
        .into_iter()
        .map(|frame| adapter.receive(frame).unwrap())
        .collect();
        let mut response = response;
        response["type"] = "response".into();
        response["id"] = request.clone();
        response["command"] = "prompt".into();
        let receipt = adapter.receive(response).unwrap();
        assert!(
            !receipt
                .events
                .iter()
                .any(|event| matches!(event, Event::TurnFinished { key: Some(_), .. }))
        );
        steps.push(receipt);

        let ManagedReplay {
            snapshot,
            runs: updates,
            ..
        } = replay_managed_steps(prompt, steps);
        assert_eq!(
            updates,
            [(
                run,
                state,
                ResultSummary {
                    diagnostic,
                    ..ResultSummary::default()
                }
            )]
        );
        assert_eq!(snapshot.usage.input_tokens, 31);
        assert_eq!(snapshot.usage.output_tokens, 17);
        assert!(snapshot.items.iter().any(|item| matches!(&item.content,
            ItemContent::Text { text, .. } if text == "Independent reply"
        )));
    }
}

#[test]
fn independent_omp_reply_and_session_usage_stay_out_of_the_extension_receipt() {
    let (mut adapter, run, prompt) = start_extension_run();
    let request = &prompt.writes[0]["id"];
    let answer = json!({"role":"assistant","timestamp":1,"stopReason":"stop",
        "content":[{"type":"text","text":"Independent reply"}],
        "usage":{"input":31,"output":17,"cost":{"total":0.001}}});
    let receipt = json!({"type":"prompt_result","id":request,"agentInvoked":false});
    let frames = [
        json!({"type":"response","id":request,"command":"prompt","success":true}),
        json!({"type":"agent_start"}),
        json!({"type":"message_end","message":answer}),
        json!({"type":"agent_end","isTerminal":true,"messages":[answer]}),
        json!({"type":"response","command":"get_session_stats","success":true,
            "data":{"tokens":{"input":31,"output":17},"cost":0.001}}),
        receipt.clone(),
        receipt,
    ];
    let ManagedReplay {
        snapshot,
        runs: updates,
        ..
    } = replay_managed_frames(&mut adapter, prompt, frames);
    let [(finished_run, state, result)] = updates.as_slice() else {
        panic!("expected one finished run, got {updates:?}");
    };
    assert_eq!((*finished_run, *state), (run, State::Succeeded));
    assert_eq!(result, &ResultSummary::default());
    assert_eq!(snapshot.usage.input_tokens, 31);
    assert_eq!(snapshot.usage.output_tokens, 17);
    assert!(snapshot.items.iter().any(|item| matches!(&item.content,
        ItemContent::Text { text, .. } if text == "Independent reply"
    )));
}

#[test]
fn modern_extension_receipt_keeps_reply_and_usage_and_reports_failures_once() {
    for (status, stop_reason, expected) in [
        ("completed", "stop", State::Succeeded),
        ("error", "error", State::Failed),
    ] {
        let mut adapter = Omp {
            ready: true,
            started: true,
            ..Omp::default()
        };
        adapter
            .receive(json!({"type":"available_commands_update",
            "commands":[{"name":"review","source":"extension"}]}))
            .unwrap();
        let run = RunId::new();
        let prompt = adapter
            .command_for_run(
                run,
                Command::Prompt {
                    text: "/review change".into(),
                    attachments: Vec::new(),
                    mode: PromptMode::Send,
                },
            )
            .unwrap();
        let request = &prompt.writes[0]["id"];
        let answer = json!({"role":"assistant","timestamp":1,"stopReason":stop_reason,
            "errorMessage":"Model failed", "content":[{"type":"text","text":"Review reply"}],
            "usage":{"input":31,"output":17}});
        let frames = [
            json!({"type":"agent_start"}),
            json!({"type":"response","id":request,"command":"prompt","success":true}),
            json!({"type":"message_end","message":answer}),
            json!({"type":"agent_end","isTerminal":true,"messages":[answer]}),
        ];
        let mut steps: Vec<_> = frames
            .into_iter()
            .map(|frame| adapter.receive(frame).unwrap())
            .collect();
        let mut receipt = json!({"type":"prompt_result","id":request,"status":status,
            "agentInvoked":true});
        if expected == State::Failed {
            receipt["error"] = json!({"message":"Model failed"});
        }
        let receipt = adapter.receive(receipt).unwrap();
        assert!(
            !receipt
                .events
                .iter()
                .any(|event| matches!(event, Event::Error { .. }))
        );
        steps.push(receipt);
        let ManagedReplay {
            snapshot,
            runs: updates,
            ..
        } = replay_managed_steps(prompt, steps);
        let [(finished_run, state, result)] = updates.as_slice() else {
            panic!("expected one finished run, got {updates:?}");
        };
        assert_eq!((*finished_run, *state), (run, expected));
        assert_eq!(result.text, "Review reply");
        assert_eq!(result.usage.input_tokens, 31);
        assert_eq!(result.usage.output_tokens, 17);
        let diagnostic = (expected == State::Failed).then_some("Model failed");
        assert_eq!(result.diagnostic.as_deref(), diagnostic);
        assert_eq!(snapshot.error.as_deref(), diagnostic);
    }
}

#[test]
fn modern_extension_receipt_supplies_the_terminal_outcome() {
    use crate::notifications::Kind;

    let (mut adapter, run, prompt) = start_extension_run();
    let id = &prompt.writes[0]["id"];
    let answer = json!({"role":"assistant","timestamp":1,"stopReason":"stop",
        "content":[{"type":"text","text":"Partial reply"}],"usage":{"input":31,"output":17}});
    let frames = [
        json!({"type":"response","id":id,"command":"prompt","success":true}),
        json!({"type":"agent_start"}),
        json!({"type":"message_end","message":answer}),
        json!({"type":"agent_end","messages":[answer]}),
        json!({"type":"prompt_result","id":id,"status":"error","agentInvoked":true,
            "error":{"message":"Cost cap reached"}}),
    ];
    let ManagedReplay { runs, notices, .. } = replay_managed_frames(&mut adapter, prompt, frames);
    let [(finished, State::Failed, result)] = runs.as_slice() else {
        panic!("expected one failed run, got {runs:?}");
    };
    assert_eq!(*finished, run);
    assert_eq!(result.text, "Partial reply");
    assert_eq!(result.diagnostic.as_deref(), Some("Cost cap reached"));
    let outcomes: Vec<_> = notices.iter().map(|(evidence, _)| evidence.kind).collect();
    assert_eq!(outcomes, [Kind::Failed]);
}

#[test]
fn modern_local_extension_failure_does_not_change_a_newer_turn() {
    use crate::notifications::Kind;

    let (mut adapter, run, prompt) = start_extension_run();
    let id = &prompt.writes[0]["id"];
    let answer = json!({"role":"assistant","timestamp":1,"stopReason":"stop",
        "content":[{"type":"text","text":"Independent reply"}],"usage":{"input":31,"output":17}});
    let newer_answer = json!({"role":"assistant","timestamp":2,"stopReason":"stop",
        "content":[{"type":"text","text":"Newer independent reply"}]});
    let frames = [
        json!({"type":"response","id":id,"command":"prompt","success":true}),
        json!({"type":"agent_start"}),
        json!({"type":"message_end","message":answer}),
        json!({"type":"agent_end","messages":[answer]}),
        json!({"type":"agent_start"}),
        json!({"type":"message_end","message":newer_answer}),
        json!({"type":"agent_end","messages":[newer_answer]}),
        json!({"type":"agent_start"}),
        json!({"type":"prompt_result","id":id,"status":"error","agentInvoked":false,
            "error":{"message":"Extension refused"}}),
    ];
    let ManagedReplay {
        snapshot,
        runs,
        notices,
    } = replay_managed_frames(&mut adapter, prompt, frames);
    assert_eq!(
        runs,
        [(
            run,
            State::Failed,
            ResultSummary {
                diagnostic: Some("Extension refused".into()),
                ..ResultSummary::default()
            }
        )]
    );
    assert!(snapshot.error.is_none());
    assert!(snapshot.busy);
    let [(newer, content), (older, _)] = notices.as_slice() else {
        panic!("expected the newer completion and late failure, got {notices:?}");
    };
    assert_eq!(newer.kind, Kind::Succeeded);
    assert_eq!(content.preview, "Newer independent reply");
    assert_eq!(older.kind, Kind::Failed);
}

#[test]
fn legacy_extension_idle_interrupts_and_blocks_managed_sends_until_the_exact_receipt() {
    for late_failure in [false, true] {
        replay_legacy_extension_recovery(late_failure);
    }
}

fn replay_legacy_extension_recovery(late_failure: bool) {
    let mut adapter = Omp {
        ready: true,
        started: true,
        session_id: Some("session".into()),
        ..Omp::default()
    };
    adapter
        .receive(json!({"type":"available_commands_update",
        "commands":[{"name":"wait-for-extension","source":"extension"}]}))
        .unwrap();
    let run = RunId::new();
    let prompt = adapter
        .command_for_run(
            run,
            Command::Prompt {
                text: "/wait-for-extension".into(),
                attachments: Vec::new(),
                mode: PromptMode::Send,
            },
        )
        .unwrap();
    let id = &prompt.writes[0]["id"];
    let answer = json!({"role":"assistant","timestamp":1,"stopReason":"stop",
        "content":[{"type":"text","text":"Independent reply"}],"usage":{"input":31,"output":17}});
    let mut steps: Vec<_> = [
        json!({"type":"response","id":id,"command":"prompt","success":true}),
        json!({"type":"agent_start"}),
        json!({"type":"message_end","message":answer}),
        json!({"type":"agent_end","messages":[answer]}),
    ]
    .into_iter()
    .map(|frame| adapter.receive(frame).unwrap())
    .collect();
    let probe = steps
        .last()
        .unwrap()
        .writes
        .iter()
        .find(|frame| frame["type"] == "get_state")
        .unwrap();
    let mut queued = state_reply(probe, "session");
    queued["data"]["queuedMessageCount"] = 1.into();
    let queued = adapter.receive(queued).unwrap();
    assert_eq!(adapter.execution.run_id(), Some(run));
    steps.push(queued);
    let probe = adapter.receive(json!({"type":"queue_update"})).unwrap();
    steps.push(
        adapter
            .receive(state_reply(&probe.writes[0], "session"))
            .unwrap(),
    );

    let next_run = RunId::new();
    let follow_up = || Command::Prompt {
        text: "Follow up".into(),
        attachments: Vec::new(),
        mode: PromptMode::Send,
    };
    assert!(adapter.command_for_run(next_run, follow_up()).is_err());
    steps.push(
        adapter
            .receive(json!({"type":"prompt_result","id":"unrelated",
        "agentInvoked":false}))
            .unwrap(),
    );
    assert!(adapter.command_for_run(next_run, follow_up()).is_err());
    let release = if late_failure {
        json!({"type":"response","id":id,"command":"prompt","success":false,
            "error":"The extension failed after returning to idle."})
    } else {
        json!({"type":"prompt_result","id":id,"agentInvoked":false})
    };
    let release = adapter.receive(release).unwrap();
    assert_eq!(release.suppress_current_notification, late_failure);
    steps.push(release);
    let next = adapter.command_for_run(next_run, follow_up()).unwrap();
    let done = adapter
        .receive(json!({"type":"prompt_result","id":next.writes[0]["id"],"agentInvoked":false}))
        .unwrap();
    steps.extend([next, done]);
    let ManagedReplay {
        snapshot,
        runs: updates,
        ..
    } = replay_managed_steps(prompt, steps);
    let [(finished_run, state, result), (followup, followup_state, _)] = updates.as_slice() else {
        panic!("expected two finished runs, got {updates:?}");
    };
    assert_eq!((*finished_run, *state), (run, State::Interrupted));
    assert!(result.text.is_empty());
    assert_eq!(result.usage, chat::Usage::default());
    assert_eq!(
        result.diagnostic.as_deref(),
        Some(
            "Oh My Pi went idle without reporting this slash command's result, so its reply and usage weren't recorded. The command may still be running. This agent takes no more work from other agents until the result shows in its chat; start a new Oh My Pi agent to go on meanwhile."
        )
    );
    assert_eq!((*followup, *followup_state), (next_run, State::Succeeded));
    assert!(snapshot.error.is_none());
    assert!(snapshot.items.iter().any(|item| matches!(&item.content,
        ItemContent::Text { text, .. } if text == "Independent reply"
    )));
}

#[test]
fn yielded_prompt_freezes_its_receipt_while_the_conversation_keeps_working() {
    for (result_before_yield, result_after_next_loop) in
        [(false, true), (false, false), (true, false)]
    {
        let mut adapter = Omp {
            ready: true,
            started: true,
            ..Omp::default()
        };
        let run = crate::model::RunId::new();
        let prompt = adapter
            .command_for_run(
                run,
                Command::Prompt {
                    text: "Check the original work".into(),
                    attachments: vec![],
                    mode: PromptMode::Send,
                },
            )
            .unwrap();
        let request = prompt.writes[0]["id"].clone();
        let answer = json!({"role":"assistant","timestamp":1,"stopReason":"stop",
            "content":[{"type":"text","text":"Original answer."}],"usage":{"input":11,"output":3}});
        let background = json!({"role":"assistant","timestamp":2,"stopReason":"stop",
            "content":[{"type":"text","text":"Background answer."}],"usage":{"input":97,"output":61}});
        let receipt = json!({"type":"prompt_result","id":request,"status":"completed",
            "agentInvoked":true,"sessionSettled":false});
        let mut frames = vec![
            json!({"type":"response","id":request,"command":"prompt","success":true}),
            json!({"type":"agent_start"}),
            json!({"type":"message_end","message":answer}),
        ];
        if result_before_yield {
            frames.push(receipt.clone());
        }
        frames.push(json!({"type":"agent_end","isTerminal":false,"yielded":true,
            "awaitingAsyncWork":true,"messages":[answer]}));
        if result_after_next_loop {
            frames.extend([
                json!({"type":"agent_start"}),
                json!({"type":"message_end","message":background}),
            ]);
        }
        if !result_before_yield {
            frames.push(receipt);
        }

        let ManagedReplay {
            snapshot,
            runs: updates,
            ..
        } = replay_managed_frames(&mut adapter, prompt, frames);
        let [(finished_run, state, result)] = updates.as_slice() else {
            panic!("expected one finished run, got {updates:?}");
        };
        assert_eq!(*finished_run, run);
        assert_eq!(*state, State::Succeeded);
        assert_eq!(result.text, "Original answer.");
        assert_eq!(result.usage.input_tokens, 11);
        assert_eq!(result.usage.output_tokens, 3);
        assert!(snapshot.busy && snapshot.parent_turn_active);
        let replies: Vec<_> = snapshot
            .items
            .iter()
            .filter_map(|item| match &item.content {
                ItemContent::Text { text, .. } if item.role == Role::Assistant => {
                    Some(text.as_str())
                }
                _ => None,
            })
            .collect();
        let expected = if result_after_next_loop {
            &["Original answer.", "Background answer."][..]
        } else {
            &["Original answer."][..]
        };
        assert_eq!(replies, expected);
    }
}

#[test]
fn an_exact_result_after_yield_sets_the_outcome_of_the_later_terminal_boundary() {
    assert_failed_prompt_outcome_at_terminal(false);
}

#[test]
fn failed_prompt_outcome_survives_a_successful_background_loop() {
    assert_failed_prompt_outcome_at_terminal(true);
}

fn assert_failed_prompt_outcome_at_terminal(background_loop: bool) {
    use crate::{agent_execution::ProviderEvent, notifications::Kind};
    let (mut adapter, run, message) = captured_legacy_run(true, "stop");
    let request = adapter.execution.meta().unwrap().request.clone();
    let paused = adapter
        .receive(json!({"type":"agent_end","isTerminal":false,"yielded":true,"messages":[message]}))
        .unwrap();
    assert!(paused.events.contains(&Event::Execution {
        run,
        event: ProviderEvent::Settled,
    }));
    assert!(!paused.events.iter().any(|event| matches!(
        event,
        Event::Execution {
            event: ProviderEvent::Finished { .. },
            ..
        } | Event::TurnSettled
            | Event::TurnFinished { .. }
    )));
    if background_loop {
        adapter.receive(json!({"type":"agent_start"})).unwrap();
    }
    let exact = adapter
        .receive(
            json!({"type":"prompt_result","id":request,"status":"error","agentInvoked":true,
            "sessionSettled":false,"error":{"message":"The request reached its cost cap."}}),
        )
        .unwrap();
    assert!(exact.events.contains(&Event::Execution {
        run,
        event: ProviderEvent::Finished {
            outcome: Kind::Failed
        },
    }));
    assert!(
        !exact
            .events
            .iter()
            .any(|event| matches!(event, Event::TurnSettled | Event::TurnFinished { .. }))
    );
    assert!(adapter.activity.is_busy());
    let last_message = if background_loop {
        let background = json!({"role":"assistant","timestamp":2,"stopReason":"stop",
            "content":[{"type":"text","text":"Background work completed."}]});
        adapter
            .receive(json!({"type":"message_end","message":background}))
            .unwrap();
        background
    } else {
        message
    };
    let ended = adapter
        .receive(json!({"type":"agent_end","isTerminal":true,"messages":[last_message]}))
        .unwrap();
    assert!(ended.events.contains(&Event::TurnSettled));
    assert!(ended.events.contains(&Event::TurnFinished {
        key: None,
        outcome: Kind::Failed,
    }));
    assert!(!adapter.activity.is_busy());

    adapter.receive(json!({"type":"agent_start"})).unwrap();
    adapter
        .receive(json!({"type":"message_end","message":last_message}))
        .unwrap();
    let next = adapter
        .receive(json!({"type":"agent_end","isTerminal":true}))
        .unwrap();
    assert!(next.events.contains(&Event::TurnFinished {
        key: None,
        outcome: Kind::Succeeded,
    }));
}

#[test]
fn failed_receipt_arriving_after_the_background_loop_finishes_announces_once() {
    use crate::{agent_execution::ProviderEvent, notifications::Kind};
    for (newer_parent, background_failed) in [(false, false), (true, false), (false, true)] {
        let (mut adapter, run, message) = captured_legacy_run(true, "stop");
        let request = adapter.execution.meta().unwrap().request.clone();
        for frame in [
            json!({"type":"agent_end","isTerminal":false,"yielded":true,"messages":[message]}),
            json!({"type":"agent_start"}),
            json!({"type":"message_end","message":{"role":"assistant","timestamp":2,
                "stopReason":if background_failed { "error" } else { "stop" },
                "errorMessage":"Background request failed.","content":[]}}),
        ] {
            let step = adapter.receive(frame).unwrap();
            assert!(
                !step
                    .events
                    .iter()
                    .any(|event| matches!(event, Event::TurnFinished { .. }))
            );
        }
        let ended = adapter
            .receive(json!({"type":"agent_end","isTerminal":true}))
            .unwrap();
        assert_eq!(
            ended.events.contains(&Event::TurnFinished {
                key: None,
                outcome: Kind::Failed
            }),
            background_failed
        );
        assert_eq!(
            ended.events.contains(&Event::Error {
                message: "Background request failed.".into(),
                fatal: false
            }),
            background_failed
        );
        if newer_parent {
            adapter.receive(json!({"type":"agent_start"})).unwrap();
        }
        let receipt = json!({"type":"prompt_result","id":request,"status":"error",
            "agentInvoked":true,"sessionSettled":!newer_parent,"error":{"message":"Cost cap reached."}});
        let exact = adapter.receive(receipt.clone()).unwrap();
        assert!(exact.events.contains(&Event::Execution {
            run,
            event: ProviderEvent::Finished {
                outcome: Kind::Failed
            },
        }));
        assert_eq!(
            exact.suppress_current_notification,
            newer_parent || background_failed
        );
        assert_eq!(adapter.activity.is_busy(), newer_parent);
        assert_eq!(
            exact.events.contains(&Event::TurnFinished {
                key: Some(format!("omp-request:{request}")),
                outcome: Kind::Failed,
            }),
            !background_failed
        );
        assert_eq!(exact.detached_turn_content.is_some(), newer_parent);
        assert!(adapter.receive(receipt).unwrap().events.is_empty());
        if newer_parent {
            adapter
                .receive(json!({"type":"message_end","message":{"role":"assistant",
                    "timestamp":3,"stopReason":"stop","content":[]}}))
                .unwrap();
            let terminal = adapter
                .receive(json!({"type":"agent_end","isTerminal":true}))
                .unwrap();
            assert!(terminal.events.contains(&Event::TurnFinished {
                key: None,
                outcome: Kind::Succeeded,
            }));
        }
    }
}

fn managed_test_prompt() -> (Omp, RunId, Step) {
    let mut adapter = Omp {
        ready: true,
        started: true,
        session_id: Some("original".into()),
        ..Omp::default()
    };
    let run = RunId::new();
    let prompt = adapter
        .command_for_run(
            run,
            Command::Prompt {
                text: "Review the original work".into(),
                attachments: vec![],
                mode: PromptMode::Send,
            },
        )
        .unwrap();
    (adapter, run, prompt)
}

#[test]
fn interrupted_yielded_receipt_cannot_change_the_new_conversations_success() {
    use crate::{agent_execution::ProviderEvent, notifications::Kind};
    let (mut adapter, run, message) = captured_legacy_run(true, "stop");
    let request = adapter.execution.meta().unwrap().request.clone();
    adapter
        .receive(json!({"type":"agent_end","isTerminal":false,"yielded":true,"messages":[message]}))
        .unwrap();
    let state = adapter.request("get_state");
    let switched = adapter.receive(state_reply(&state, "new")).unwrap();
    assert!(switched.events.contains(&Event::Execution {
        run,
        event: ProviderEvent::Finished {
            outcome: Kind::Interrupted,
        },
    }));
    let page = switched
        .writes
        .iter()
        .find(|frame| frame["type"] == "get_messages_page")
        .unwrap();
    adapter
        .receive(page_reply(page, "New history", None))
        .unwrap();
    adapter.receive(json!({"type":"agent_start"})).unwrap();

    let failure = json!({"type":"prompt_result","id":request,"status":"error",
        "error":{"message":"Cost cap reached."}});
    let late = adapter.receive(failure.clone()).unwrap();
    assert!(late.suppress_current_notification);
    assert_eq!(
        late.detached_turn_content.map(|content| content.preview),
        Some("An earlier chat in this pane failed: Cost cap reached.".into())
    );
    assert_eq!(
        late.events,
        [Event::TurnFinished {
            key: Some(format!("omp-request:{request}")),
            outcome: Kind::Failed,
        }]
    );
    for old_result in [
        failure,
        json!({"type":"prompt_result","id":request,"status":"completed","agentInvoked":false}),
    ] {
        let exact = adapter.receive(old_result).unwrap();
        assert!(exact.events.is_empty());
        assert!(exact.writes.is_empty());
        assert!(adapter.activity.is_busy());
    }

    adapter
        .receive(
            json!({"type":"message_end","message":{"role":"assistant","timestamp":2,
            "stopReason":"stop","content":[]}}),
        )
        .unwrap();
    let terminal = adapter
        .receive(json!({"type":"agent_end","isTerminal":true}))
        .unwrap();
    assert!(terminal.events.contains(&Event::TurnFinished {
        key: None,
        outcome: Kind::Succeeded,
    }));
}

#[test]
fn late_failed_receipt_notifies_without_finishing_the_new_conversation() {
    use crate::notifications::Kind;
    for (start_before_receipt, finish_before_receipt, finish_after_receipt) in [
        (false, false, true),
        (true, false, true),
        (true, false, false),
        (true, true, false),
    ] {
        let (mut adapter, run, prompt) = managed_test_prompt();
        let request = prompt.writes[0]["id"].as_str().unwrap();
        let terminal = json!({"type":"agent_end","isTerminal":true});
        let mut steps: Vec<_> = [
            json!({"type":"response","id":request,"command":"prompt","success":true}),
            json!({"type":"agent_start"}),
            json!({"type":"agent_end","isTerminal":false,"yielded":true}),
            terminal.clone(),
        ]
        .into_iter()
        .map(|frame| adapter.receive(frame).unwrap())
        .collect();
        let state = steps
            .last()
            .unwrap()
            .writes
            .iter()
            .find(|frame| frame["type"] == "get_state")
            .unwrap();
        let mut switched = state_reply(state, "new");
        switched["data"]["sessionName"] = "New conversation".into();
        steps.push(adapter.receive(switched).unwrap());
        if start_before_receipt {
            steps.push(adapter.receive(json!({"type":"agent_start"})).unwrap());
        }
        let new_answer = json!({"type":"message_end","message":{"role":"assistant",
            "timestamp":2,"stopReason":"stop","content":[{"type":"text","text":"New answer."}]}});
        if finish_before_receipt {
            steps.push(adapter.receive(new_answer.clone()).unwrap());
            steps.push(adapter.receive(terminal.clone()).unwrap());
        }

        let failed = json!({"type":"prompt_result","id":request,"status":"error",
            "error":{"message":"Cost cap reached."}});
        let exact = adapter.receive(failed.clone()).unwrap();
        let key = format!("omp-request:{request}");
        assert!(exact.events.contains(&Event::TurnFinished {
            key: Some(key.clone()),
            outcome: Kind::Failed,
        }));
        assert!(!exact.events.contains(&Event::TurnSettled));
        steps.push(exact);
        steps.push(adapter.receive(failed).unwrap());

        if !start_before_receipt {
            steps.push(adapter.receive(json!({"type":"agent_start"})).unwrap());
        }
        if finish_after_receipt {
            steps.push(adapter.receive(new_answer).unwrap());
            steps.push(adapter.receive(terminal).unwrap());
        }
        let replay = replay_managed_steps(prompt, steps);
        let finish_new_turn = finish_before_receipt || finish_after_receipt;
        assert_eq!(replay.runs.len(), 1);
        assert_eq!(
            (replay.runs[0].0, replay.runs[0].1),
            (run, State::Interrupted)
        );
        assert_eq!(replay.notices.len(), 1 + usize::from(finish_new_turn));
        let (evidence, content) = &replay.notices[usize::from(finish_before_receipt)];
        assert_eq!((&evidence.key, evidence.kind), (&key, Kind::Failed));
        assert_eq!(
            content.preview,
            "An earlier chat in this pane failed: Cost cap reached."
        );
        assert!(content.conversation.is_empty());
        assert_eq!(replay.snapshot.session_id.as_deref(), Some("new"));
        assert_eq!(replay.snapshot.error, None);
        assert_eq!(replay.snapshot.parent_turn_active, !finish_new_turn);
        if finish_new_turn {
            let (evidence, content) = &replay.notices[usize::from(finish_after_receipt)];
            assert_eq!(evidence.kind, Kind::Succeeded);
            assert_eq!(content.preview, "New answer.");
        }
    }
}

/// Work that finished or was stopped in a conversation the pane has left asks
/// nothing of the reader, so it raises no notice; its late failure does.
#[test]
fn only_a_late_failure_of_a_left_conversation_notifies() {
    for (status, told) in [("completed", 0), ("aborted", 0), ("error", 1)] {
        let (mut adapter, _, prompt) = managed_test_prompt();
        adapter.session_title = Some("Fix the parser".into());
        let request = text(&prompt.writes[0], "id").to_owned();
        let mut steps: Vec<_> = [
            json!({"type":"response","id":request,"command":"prompt","success":true}),
            json!({"type":"agent_start"}),
            json!({"type":"agent_end","isTerminal":false,"yielded":true}),
            json!({"type":"agent_end","isTerminal":true}),
        ]
        .into_iter()
        .map(|frame| adapter.receive(frame).unwrap())
        .collect();
        let state = steps
            .last()
            .unwrap()
            .writes
            .iter()
            .find(|frame| frame["type"] == "get_state")
            .unwrap();
        steps.push(adapter.receive(state_reply(state, "new")).unwrap());
        steps.push(
            adapter
                .receive(json!({"type":"prompt_result","id":request,"status":status,
                    "agentInvoked":true}))
                .unwrap(),
        );
        let replay = replay_managed_steps(prompt, steps);
        assert_eq!(replay.notices.len(), told, "{status}");
        // The notice opens the pane's new chat, so it says which one failed.
        for (_, content) in &replay.notices {
            assert_eq!(
                content.preview,
                "“Fix the parser”, an earlier chat in this pane, failed: Oh My Pi did not report why the prompt failed."
            );
        }
        assert_eq!(replay.snapshot.session_id.as_deref(), Some("new"));
    }
}

#[test]
fn carried_prompt_failure_notifies_with_its_reason_after_a_successful_loop() {
    use crate::notifications::Kind;
    let (mut adapter, _, prompt) = managed_test_prompt();
    let request = &prompt.writes[0]["id"];
    let terminal = json!({"type":"agent_end","isTerminal":true});
    let frames = [
        json!({"type":"response","id":request,"command":"prompt","success":true}),
        json!({"type":"agent_start"}),
        json!({"type":"agent_end","isTerminal":false,"yielded":true}),
        json!({"type":"agent_start"}),
        json!({"type":"message_end","message":{"role":"assistant","timestamp":2,
            "stopReason":"stop","content":[{"type":"text","text":"New answer."}]}}),
        json!({"type":"prompt_result","id":request,"status":"error",
            "error":{"message":"Cost cap reached."}}),
        terminal.clone(),
        terminal,
    ];
    let replay = replay_managed_frames(&mut adapter, prompt, frames);
    let [(evidence, content)] = replay.notices.as_slice() else {
        panic!("expected one failure notice, got {:?}", replay.notices);
    };
    assert_eq!(evidence.kind, Kind::Failed);
    assert_eq!(content.preview, "Cost cap reached.");
    assert!(adapter.failed_prompt.is_none());
    assert!(adapter.loop_end.is_none());
}

/// A prompt that failed while its parent turn still ran, and the steps so far.
fn failed_prompt_in_a_running_turn() -> (Omp, Step, Vec<Step>, String) {
    let (mut adapter, _, prompt) = managed_test_prompt();
    let request = text(&prompt.writes[0], "id").to_owned();
    let steps = [
        json!({"type":"response","id":request,"command":"prompt","success":true}),
        json!({"type":"agent_start"}),
        json!({"type":"agent_end","isTerminal":false,"yielded":true}),
        json!({"type":"prompt_result","id":request,"status":"error",
            "error":{"message":"Cost cap reached."}}),
    ]
    .map(|frame| adapter.receive(frame).unwrap());
    assert!(adapter.failed_prompt.is_some());
    (adapter, prompt, steps.into(), request)
}

#[test]
fn stopping_the_turn_still_announces_its_failed_prompt() {
    use crate::notifications::Kind;
    let (mut adapter, prompt, mut steps, _) = failed_prompt_in_a_running_turn();
    steps.push(stop_legacy_pause(&mut adapter));
    assert!(!adapter.activity.is_busy());
    assert!(adapter.failed_prompt.is_none());

    let replay = replay_managed_steps(prompt, steps);
    let [(evidence, content)] = replay.notices.as_slice() else {
        panic!("expected one failure notice, got {:?}", replay.notices);
    };
    assert_eq!(evidence.kind, Kind::Failed);
    assert_eq!(content.preview, "Cost cap reached.");
    assert!(!replay.snapshot.parent_turn_active);
}

#[test]
fn changing_conversations_still_announces_the_failed_prompt() {
    use crate::notifications::Kind;
    let (mut adapter, prompt, mut steps, request) = failed_prompt_in_a_running_turn();
    let state = adapter.request("get_state");
    steps.push(adapter.receive(state_reply(&state, "new")).unwrap());
    assert!(adapter.failed_prompt.is_none());

    let replay = replay_managed_steps(prompt, steps);
    let [(evidence, content)] = replay.notices.as_slice() else {
        panic!("expected one failure notice, got {:?}", replay.notices);
    };
    assert_eq!(evidence.kind, Kind::Failed);
    assert_eq!(evidence.key, format!("omp-request:{request}"));
    assert_eq!(content.preview, "Cost cap reached.");
    // The failure stays with the conversation it happened in.
    assert_eq!(replay.snapshot.session_id.as_deref(), Some("new"));
    assert_eq!(replay.snapshot.error, None);
    assert!(!replay.snapshot.parent_turn_active);
}

#[test]
fn terminal_without_an_observed_start_retires_a_legacy_pause() {
    use crate::notifications::Kind;
    let mut adapter = Omp::default();
    adapter
        .receive(json!({"type":"message_end","message":{"role":"assistant",
        "timestamp":1,"stopReason":"stop","content":[]}}))
        .unwrap();
    adapter
        .receive(json!({"type":"agent_end","isTerminal":false}))
        .unwrap();
    assert!(adapter.legacy_pause);
    let end = adapter
        .receive(json!({"type":"agent_end","isTerminal":true}))
        .unwrap();
    assert!(!adapter.legacy_pause);
    assert!(matches!(
        adapter.loop_end,
        Some(LoopEnd::Finished(Kind::Succeeded))
    ));
    assert!(!adapter.activity.is_busy());
    assert!(
        !end.events
            .iter()
            .any(|event| matches!(event, Event::TurnSettled | Event::TurnFinished { .. }))
    );
}

#[test]
fn a_late_prompt_refusal_leaves_the_newer_turns_error_unchanged_until_it_ends() {
    let (mut adapter, run, prompt) = managed_test_prompt();
    let request = &prompt.writes[0]["id"];
    let frames = [
        json!({"type":"agent_start"}),
        json!({"type":"agent_end","isTerminal":true}),
        json!({"type":"agent_start"}),
        json!({"type":"response","command":"prompt","id":request,"success":false,
            "error":"The request was refused."}),
    ];
    let replay = replay_managed_frames(&mut adapter, prompt, frames);
    let [(finished, State::Failed, result)] = replay.runs.as_slice() else {
        panic!("expected one failed run, got {:?}", replay.runs);
    };
    assert_eq!(*finished, run);
    assert_eq!(
        result.diagnostic.as_deref(),
        Some("The request was refused.")
    );
    assert!(replay.snapshot.busy && replay.snapshot.parent_turn_active);
    assert_eq!(replay.snapshot.error, None);
    assert!(replay.notices.is_empty());
}

#[test]
fn a_managed_prompt_refusal_cannot_claim_the_independent_turns_error_or_usage() {
    let (mut adapter, run, prompt) = managed_test_prompt();
    let request = &prompt.writes[0]["id"];
    let refusal = json!({"type":"response","command":"prompt","id":request,"success":false,
        "error":"The request was refused."});
    let frames = [
        json!({"type":"agent_start"}),
        json!({"type":"response","command":"get_session_stats","success":true,
            "data":{"tokens":{"input":97,"output":61}}}),
        json!({"type":"response","command":"get_available_models","success":false,
            "error":"Could not load available models."}),
        refusal.clone(),
        refusal,
    ];
    let replay = replay_managed_frames(&mut adapter, prompt, frames);
    let [(finished, State::Failed, result)] = replay.runs.as_slice() else {
        panic!("expected one failed run, got {:?}", replay.runs);
    };
    assert_eq!(*finished, run);
    assert_eq!(
        result.diagnostic.as_deref(),
        Some("The request was refused.")
    );
    assert_eq!(result.usage, chat::Usage::default());
    assert_eq!(replay.snapshot.usage.output_tokens, 61);
    assert_eq!(
        replay.snapshot.error.as_deref(),
        Some("Could not load available models.")
    );
    assert!(replay.snapshot.busy && replay.snapshot.parent_turn_active);
    assert!(replay.notices.is_empty());
}

#[test]
fn an_old_managed_failure_cannot_replace_a_new_submission_waiting_for_admission() {
    let (mut adapter, run, prompt) = managed_test_prompt();
    let request = &prompt.writes[0]["id"];
    let mut steps = vec![
        adapter
            .receive(json!({"type":"response","command":"prompt","id":request,"success":true}))
            .unwrap(),
        adapter.receive(json!({"type":"agent_start"})).unwrap(),
        adapter
            .receive(json!({"type":"agent_end","isTerminal":true}))
            .unwrap(),
        adapter
            .command(Command::Prompt {
                text: "Send the follow-up".into(),
                attachments: vec![],
                mode: PromptMode::Send,
            })
            .unwrap(),
    ];
    steps.push(
        adapter
            .receive(json!({"type":"response","command":"prompt","id":request,
        "success":false,"error":"The earlier prompt failed."}))
            .unwrap(),
    );
    let replay = replay_managed_steps(prompt, steps);
    let [(finished, State::Failed, result)] = replay.runs.as_slice() else {
        panic!("expected one failed run, got {:?}", replay.runs);
    };
    assert_eq!(*finished, run);
    assert_eq!(
        result.diagnostic.as_deref(),
        Some("The earlier prompt failed.")
    );
    assert!(replay.snapshot.busy);
    assert_eq!(replay.snapshot.error, None);
}

#[test]
fn a_composer_prompt_refusal_is_visible_once_and_keeps_the_extension_turn_working() {
    let long_reason = "雪".repeat(22_000);
    for (reason, heading, body) in [
        (
            "Another turn is already running.\r\nWait for it to finish.",
            "Your prompt was not sent. Another turn is already running.".to_owned(),
            "Wait for it to finish.",
        ),
        (
            long_reason.as_str(),
            format!("Your prompt was not sent. {}…", "雪".repeat(53)),
            long_reason.as_str(),
        ),
    ] {
        let mut adapter = Omp {
            ready: true,
            started: true,
            ..Omp::default()
        };
        let send = Command::Prompt {
            text: "Review this attachment".into(),
            attachments: vec![],
            mode: PromptMode::Send,
        };
        let prompt = adapter.command(send.clone()).unwrap();
        let request = &prompt.writes[0]["id"];
        let refusal = json!({"type":"response","command":"prompt","id":request,"success":false,
            "error":reason});
        let frames = [
            json!({"type":"agent_start"}),
            json!({"type":"response","command":"get_available_models","success":false,
                "error":"Could not load available models."}),
            json!({"type":"response","command":"prompt","id":request,"error":"Unconfirmed"}),
            refusal.clone(),
            json!({"type":"response","command":"prompt","id":request,"success":true}),
            json!({"type":"prompt_result","id":request,"status":"error","agentInvoked":false,
                "error":{"message":reason}}),
            refusal,
        ];
        let (replay, outcome) = replay_prompt_steps(
            send,
            prompt,
            frames.map(|frame| adapter.receive(frame).unwrap()),
        );
        assert!(
            matches!(outcome, Err(crate::chat::runtime::Rejection::Refused(error))
            if error.starts_with(crate::chat::failure::OMP_PROMPT_REFUSED))
        );
        assert!(replay.runs.is_empty());
        assert!(replay.notices.is_empty());
        assert_eq!(
            replay.snapshot.error.as_deref(),
            Some("Could not load available models.")
        );
        assert_eq!(replay.snapshot.detail, "Working");
        assert!(replay.snapshot.busy && replay.snapshot.parent_turn_active);
        let [notice] = replay.snapshot.items.as_slice() else {
            panic!(
                "expected one refusal notice, got {:?}",
                replay.snapshot.items
            );
        };
        assert_eq!(notice.role, Role::System);
        assert!(matches!(
            &notice.content,
            ItemContent::Delivery { kind: chat::DeliveryKind::Notice, summary, body: details, .. }
                if summary == &heading && details == body
        ));
    }
}

#[test]
fn only_an_uninvoked_failed_prompt_result_reports_an_acknowledged_prompt_failure() {
    for invoked in [false, true] {
        let mut adapter = Omp {
            ready: true,
            started: true,
            ..Omp::default()
        };
        let prompt = adapter
            .command(Command::Prompt {
                text: "Run the check".into(),
                attachments: vec![],
                mode: PromptMode::Send,
            })
            .unwrap();
        let request = &prompt.writes[0]["id"];
        adapter
            .receive(json!({"type":"response","command":"prompt","id":request,"success":true}))
            .unwrap();
        adapter.receive(json!({"type":"agent_start"})).unwrap();
        assert!(adapter.direct_prompt.is_none());

        let failure = adapter
            .receive(json!({"type":"prompt_result","id":request,"status":"error",
        "agentInvoked":invoked,"error":{"message":"The model connection failed."}}))
            .unwrap();
        if invoked {
            assert!(failure.events.is_empty());
        } else {
            assert!(matches!(failure.events.as_slice(),
                [Event::Item(Item { content: ItemContent::Delivery { summary, .. }, .. })]
                    if summary == "Oh My Pi reported a prompt failure. The model connection failed."
            ));
        }
        let duplicate = adapter
            .receive(json!({"type":"response","command":"prompt","id":request,
        "success":false,"error":"The model connection failed."}))
            .unwrap();
        assert!(duplicate.events.is_empty());
        assert!(adapter.activity.turn_started());
    }
}

#[test]
fn terminal_before_capture_prevents_a_late_ack_from_claiming_background_output() {
    for ack_before_terminal in [false, true] {
        let (mut adapter, run, prompt) = managed_test_prompt();
        let request = &prompt.writes[0]["id"];
        let mut frames = vec![json!({"type":"agent_start"})];
        let ack = json!({"type":"response","id":request,"command":"prompt","success":true});
        let terminal = json!({"type":"agent_end","isTerminal":true});
        if ack_before_terminal {
            frames.extend([ack, terminal]);
        } else {
            frames.extend([terminal, ack]);
        }
        frames.extend([
            json!({"type":"agent_start"}),
            json!({"type":"message_end","message":{"role":"assistant","timestamp":2,
                "stopReason":"stop","content":[{"type":"text","text":"Background reply."}]}}),
            json!({"type":"response","command":"get_session_stats","success":true,
                "data":{"tokens":{"input":97,"output":61}}}),
            json!({"type":"prompt_result","id":request,"status":"completed"}),
        ]);
        let replay = replay_managed_frames(&mut adapter, prompt, frames);
        let [(finished, state, result)] = replay.runs.as_slice() else {
            panic!("expected one run, got {:?}", replay.runs);
        };
        assert_eq!((*finished, *state), (run, State::Succeeded));
        assert!(result.text.is_empty());
        assert_eq!(result.usage, chat::Usage::default());
        assert_eq!(replay.snapshot.usage.output_tokens, 61);
        assert!(replay.snapshot.busy && replay.snapshot.parent_turn_active);
        assert!(
            replay
                .snapshot
                .items
                .iter()
                .any(|item| matches!(&item.content,
            ItemContent::Text { text, .. } if text == "Background reply."))
        );
        assert!(replay.notices.is_empty());
    }
}

#[test]
fn settled_prompt_receipt_checks_current_session_activity_without_a_terminal_frame() {
    use crate::{agent_execution::ProviderEvent, notifications::Kind};
    for (receipt_settled, newer_loop, provider_settled) in [
        (true, false, true),
        (true, true, true),
        (true, false, false),
        (false, false, true),
    ] {
        let (mut adapter, run, message) = captured_legacy_run(true, "stop");
        let request = adapter.execution.meta().unwrap().request.clone();
        adapter
            .receive(
                json!({"type":"agent_end","isTerminal":false,"yielded":true,"messages":[message]}),
            )
            .unwrap();
        let exact = adapter
            .receive(
                json!({"type":"prompt_result","id":request,"status":"completed",
                "agentInvoked":true,"sessionSettled":receipt_settled}),
            )
            .unwrap();
        assert!(exact.events.contains(&Event::Execution {
            run,
            event: ProviderEvent::Finished {
                outcome: Kind::Succeeded
            },
        }));
        assert!(adapter.activity.is_busy());
        let probe_step = if receipt_settled {
            exact
        } else {
            assert!(exact.writes.is_empty());
            adapter.receive(json!({"type":"session_settled"})).unwrap()
        };
        let probe = probe_step
            .writes
            .iter()
            .find(|frame| frame["type"] == "get_state")
            .unwrap();
        let mut reply = state_reply(probe, adapter.session_id.as_deref().unwrap());
        reply["data"]["isSettled"] = provider_settled.into();
        if newer_loop {
            adapter.receive(json!({"type":"agent_start"})).unwrap();
        }
        let state = adapter.receive(reply).unwrap();
        let settled = provider_settled && !newer_loop;
        assert_eq!(adapter.activity.is_busy(), !settled);
        assert!(state.events.contains(&Event::Status {
            busy: !settled,
            detail: if settled { "Ready" } else { "Working" }.into(),
        }));
        assert_eq!(state.events.contains(&Event::TurnSettled), settled);
        assert_eq!(
            state.events.contains(&Event::TurnFinished {
                key: None,
                outcome: Kind::Succeeded,
            }),
            settled
        );
        if settled {
            let late = adapter
                .receive(json!({"type":"agent_end","isTerminal":true}))
                .unwrap();
            assert!(
                !late
                    .events
                    .iter()
                    .any(|event| matches!(event, Event::TurnSettled | Event::TurnFinished { .. }))
            );
        }
    }
}

#[test]
fn maintenance_pause_can_settle_without_a_second_agent_end() {
    use crate::{agent_execution::ProviderEvent, notifications::Kind};
    for (receipt_first, receipt_settled, resume) in [
        (false, true, false),
        (true, true, false),
        (false, false, false),
        (true, false, true),
    ] {
        let (mut adapter, run, message) = captured_legacy_run(true, "stop");
        let request = adapter.execution.meta().unwrap().request.clone();
        let receipt = json!({"type":"prompt_result","id":request,"status":"completed",
            "agentInvoked":true,"sessionSettled":receipt_settled});
        let pause = json!({"type":"agent_end","isTerminal":false,"yielded":false,
            "messages":[message]});
        let (first, second) = if receipt_first {
            (receipt.clone(), pause)
        } else if receipt_settled {
            (pause, receipt.clone())
        } else {
            (pause, json!({"type":"session_settled"}))
        };
        let first = adapter.receive(first).unwrap();
        assert!(first.writes.is_empty());
        let second = adapter.receive(second).unwrap();
        let probe = if receipt_first && !receipt_settled {
            assert!(second.writes.is_empty());
            adapter.receive(json!({"type":"session_settled"})).unwrap()
        } else {
            second
        };
        let only_capture_scope = |event: &Event| {
            matches!(event, Event::Execution {
                run: scoped,
                event: ProviderEvent::Scope,
            } if *scoped == run)
        };
        assert!(probe.events.iter().all(|event| {
            only_capture_scope(event) || matches!(event, Event::Status { busy: true, .. })
        }));
        assert!(adapter.activity.is_busy());
        let [state_request] = probe.writes.as_slice() else {
            panic!("expected one exact state probe, got {:?}", probe.writes);
        };
        assert_eq!(state_request["type"], "get_state");
        let mut reply = state_reply(state_request, adapter.session_id.as_deref().unwrap());
        reply["data"]["isSettled"] = true.into();
        if resume {
            adapter.receive(json!({"type":"agent_start"})).unwrap();
        }
        let state = adapter.receive(reply).unwrap();
        assert_eq!(adapter.activity.is_busy(), resume);
        assert_eq!(state.events.contains(&Event::TurnSettled), !resume);
        let finished = Event::Execution {
            run,
            event: ProviderEvent::Finished {
                outcome: Kind::Succeeded,
            },
        };
        let deferred = receipt_first || receipt_settled;
        assert_eq!(state.events.contains(&finished), deferred && !resume);
        if !deferred {
            let result = adapter.receive(receipt.clone()).unwrap();
            assert!(result.events.contains(&finished));
        }
        let duplicate = adapter.receive(receipt).unwrap();
        assert!(duplicate.writes.is_empty());
        assert!(duplicate.events.iter().all(only_capture_scope));
    }
}

#[test]
fn a_loop_started_before_the_prompt_ack_does_not_own_the_receipt() {
    use crate::agent_execution::State;
    let mut adapter = Omp {
        ready: true,
        started: true,
        ..Omp::default()
    };
    let run = crate::model::RunId::new();
    let prompt = adapter
        .command_for_run(
            run,
            Command::Prompt {
                text: "Check the requested work".into(),
                attachments: vec![],
                mode: PromptMode::Send,
            },
        )
        .unwrap();
    let request = &prompt.writes[0]["id"];
    let background = json!({"role":"assistant","timestamp":1,"stopReason":"stop",
        "content":[{"type":"text","text":"Earlier background work."}],"usage":{"input":97,"output":61}});
    let answer = json!({"role":"assistant","timestamp":2,"stopReason":"stop",
        "content":[{"type":"text","text":"Requested answer."}],"usage":{"input":11,"output":3}});
    let frames = [
        json!({"type":"agent_start"}),
        json!({"type":"response","id":request,"command":"prompt","success":true}),
        json!({"type":"message_end","message":background}),
        json!({"type":"agent_end","isTerminal":false,"yielded":true,"messages":[background]}),
        json!({"type":"agent_start"}),
        json!({"type":"message_end","message":answer}),
        json!({"type":"agent_end","isTerminal":false,"yielded":true,"messages":[answer]}),
        json!({"type":"prompt_result","id":request,"status":"completed","agentInvoked":true,"sessionSettled":false}),
    ];
    let ManagedReplay {
        snapshot,
        runs: updates,
        ..
    } = replay_managed_frames(&mut adapter, prompt, frames);
    let [(finished_run, state, result)] = updates.as_slice() else {
        panic!("expected one finished run, got {updates:?}");
    };
    assert_eq!((*finished_run, *state), (run, State::Succeeded));
    assert_eq!(result.text, "Requested answer.");
    assert_eq!(result.usage.input_tokens, 11);
    assert_eq!(result.usage.output_tokens, 3);
    assert!(snapshot.busy && snapshot.parent_turn_active);
    assert!(snapshot.items.iter().any(|item| matches!(&item.content,
        ItemContent::Text { text, .. } if text == "Earlier background work.")));
}

#[test]
fn legacy_managed_custom_and_mcp_prompts_are_refused_before_dispatch() {
    for (source, name, message) in [
        ("custom", "review", "/review files"),
        ("mcp_prompt", "fetch", "/fetch"),
    ] {
        let mut adapter = Omp {
            ready: true,
            started: true,
            ..Omp::default()
        };
        adapter
            .receive(
                json!({"type":"response","command":"get_available_commands","success":true,
                "data":{"commands":[{"name":name,"source":source}]}}),
            )
            .unwrap();
        let command = || Command::Prompt {
            text: message.into(),
            attachments: Vec::new(),
            mode: PromptMode::Send,
        };

        let Err(error) = adapter.command_for_run(RunId::new(), command()) else {
            panic!("A legacy provider could run {message} and return an independent turn's reply");
        };
        assert!(error.contains("Upgrade Oh My Pi"), "{error}");
        assert!(
            error.contains(message.split(' ').next().unwrap()),
            "{error}"
        );
        assert!(adapter.execution.is_empty());
        assert_eq!(
            adapter.command(command()).unwrap().writes[0]["message"],
            message
        );
    }
}

#[test]
fn legacy_managed_slash_dispatch_uses_the_latest_catalog() {
    let mut adapter = Omp {
        ready: true,
        started: true,
        ..Omp::default()
    };
    let command = || Command::Prompt {
        text: "/review files".into(),
        attachments: Vec::new(),
        mode: PromptMode::Send,
    };
    let run = RunId::new();
    let Err(error) = adapter.command_for_run(run, command()) else {
        panic!("A legacy slash command was dispatched without a catalog");
    };
    assert!(error.contains("command list loads"), "{error}");

    for source in ["custom", "file"] {
        adapter
            .receive(json!({"type":"available_commands_update",
                "commands":[{"name":"review","source":source}]}))
            .unwrap();
        let result = adapter.command_for_run(run, command());
        assert_eq!(result.is_ok(), source == "file");
    }
}

#[test]
fn legacy_skill_can_use_a_model_turn_acknowledged_before_start() {
    let mut adapter = Omp {
        ready: true,
        started: true,
        session_id: Some("session".into()),
        ..Omp::default()
    };
    adapter
        .receive(json!({"type":"available_commands_update", "commands":[
            {"name":"skill:review", "source":"skill"}
        ]}))
        .unwrap();
    let run = RunId::new();
    let prompt = adapter
        .command_for_run(
            run,
            Command::Prompt {
                text: "/skill:review".into(),
                attachments: vec![],
                mode: PromptMode::Send,
            },
        )
        .unwrap();
    let request = &prompt.writes[0]["id"];
    let confirmation = adapter
        .receive(json!({"type":"response","id":request,"command":"prompt",
            "success":true,"data":{"agentInvoked":true}}))
        .unwrap();
    assert!(
        matches!(confirmation.execution_capture, Some(ExecutionCapture::Confirm(id)) if id == run)
    );
    adapter.receive(json!({"type":"agent_start"})).unwrap();
    assert!(adapter.execution.meta().is_some_and(Execution::capturing));
}

#[test]
fn legacy_managed_prompt_starting_with_a_path_is_not_a_slash_command() {
    assert_eq!(slash_name("/tmp/log.txt summarize this"), None);
    assert_eq!(
        slash_name("/github:pr/review now"),
        Some("github:pr/review")
    );
    assert_eq!(slash_name("/review files"), Some("review"));

    // Before the catalog loads, a path prompt is admitted and its bare
    // ACK leaves the turn attributable; a command name is still pending.
    for (text, pending) in [("/tmp/log.txt summarize this", false), ("/fetch", true)] {
        let mut adapter = Omp {
            ready: true,
            started: true,
            session_id: Some("session".into()),
            ..Omp::default()
        };
        if pending {
            adapter
                .receive(json!({"type":"available_commands_update","commands":[]}))
                .unwrap();
        }
        let prompt = adapter
            .command_for_run(
                RunId::new(),
                Command::Prompt {
                    text: text.into(),
                    attachments: vec![],
                    mode: PromptMode::Send,
                },
            )
            .unwrap();
        assert_eq!(
            matches!(
                prompt.execution_capture,
                Some(ExecutionCapture::Provisional)
            ),
            pending,
            "{text}"
        );
        assert_eq!(
            adapter.execution.meta().unwrap().slash_receipt_pending,
            pending,
            "{text}"
        );
    }
}

#[test]
fn stale_legacy_catalog_cannot_attach_an_independent_reply_to_a_run() {
    for commands in [json!([]), json!([{"name":"fetch", "source":"file"}])] {
        for ack_before_turn in [true, false] {
            let mut adapter = Omp {
                ready: true,
                started: true,
                session_id: Some("session".into()),
                ..Omp::default()
            };
            adapter
                .receive(json!({"type":"available_commands_update", "commands":commands}))
                .unwrap();
            let run = RunId::new();
            let prompt = adapter
                .command_for_run(
                    run,
                    Command::Prompt {
                        text: "/fetch".into(),
                        attachments: vec![],
                        mode: PromptMode::Send,
                    },
                )
                .unwrap();
            let request = prompt.writes[0]["id"].clone();
            let mut ack = json!({"type":"response","id":request,"command":"prompt","success":true});
            if !ack_before_turn {
                // Even an explicit acknowledgement cannot identify a turn
                // that already ended before this request was admitted.
                ack["data"] = json!({"agentInvoked":true});
            }
            let answer = json!({"role":"assistant","timestamp":1,"stopReason":"stop",
                "content":[{"type":"text","text":"Independent reply"}],"usage":{"input":31,"output":17}});
            let mut frames = vec![
                json!({"type":"agent_start"}),
                json!({"type":"message_end","message":answer}),
                json!({"type":"agent_end","isTerminal":true,"messages":[answer]}),
            ];
            if ack_before_turn {
                frames.insert(0, ack);
            } else {
                frames.push(ack);
            }
            // The delayed catalog update reveals the handler was already active.
            frames.push(json!({"type":"available_commands_update", "commands":[
                {"name":"fetch", "source":"mcp_prompt"}
            ]}));
            frames.push(
                json!({"type":"response","command":"get_session_stats","success":true,
                "data":{"tokens":{"input":31,"output":17}}}),
            );
            let steps = frames
                .into_iter()
                .map(|frame| adapter.receive(frame).unwrap())
                .collect::<Vec<_>>();
            let probe = steps
                .iter()
                .rev()
                .flat_map(|step| &step.writes)
                .find(|request| request["type"] == "get_state")
                .unwrap();
            let idle = adapter.receive(state_reply(probe, "session")).unwrap();
            let ManagedReplay { snapshot, runs, .. } =
                replay_managed_steps(prompt, steps.into_iter().chain([idle]));
            let [(actual_run, state, result)] = runs.as_slice() else {
                panic!("expected one completed receipt, got {runs:?}");
            };
            assert_eq!((*actual_run, *state), (run, State::Interrupted));
            assert!(result.text.is_empty());
            assert_eq!(result.usage, chat::Usage::default());
            assert!(snapshot.items.iter().any(|item| matches!(&item.content,
                ItemContent::Text { text, .. } if text == "Independent reply")));
            assert_eq!(snapshot.usage.input_tokens, 31);
            assert_eq!(
                result.diagnostic.as_deref(),
                Some(UNCONFIRMED_SLASH_COMMAND)
            );
            let follow_up = || Command::Prompt {
                text: "Follow up".into(),
                attachments: vec![],
                mode: PromptMode::Send,
            };
            assert!(adapter.command_for_run(RunId::new(), follow_up()).is_err());
            adapter
                .receive(json!({"type":"prompt_result","id":request,"agentInvoked":false}))
                .unwrap();
            assert!(adapter.command_for_run(RunId::new(), follow_up()).is_ok());
        }
    }
}

#[test]
fn modern_managed_mcp_prompt_waits_for_its_result() {
    let mut adapter = Omp {
        ready: true,
        started: true,
        ..Omp::default()
    };
    let probe = adapter.request("get_state");
    let mut state = state_reply(&probe, "session");
    // The presence of the flag identifies the protocol capability.
    state["data"]["isSettled"] = json!(false);
    adapter.receive(state).unwrap();
    adapter
        .receive(json!({"type":"available_commands_update",
            "commands":[{"name":"fetch","source":"mcp_prompt"}]}))
        .unwrap();
    let run = RunId::new();
    let prompt = adapter
        .command_for_run(
            run,
            Command::Prompt {
                text: "/fetch".into(),
                attachments: Vec::new(),
                mode: PromptMode::Send,
            },
        )
        .unwrap();
    let request = &prompt.writes[0]["id"];
    let answer = json!({"role":"assistant","timestamp":1,"stopReason":"stop",
        "content":[{"type":"text","text":"Fetched prompt reply"}],"usage":{"input":11,"output":3}});
    for frame in [
        json!({"type":"response","id":request,"command":"prompt","success":true}),
        json!({"type":"agent_start"}),
        json!({"type":"message_end","message":answer}),
    ] {
        adapter.receive(frame).unwrap();
    }
    let terminal = adapter
        .receive(json!({"type":"agent_end","isTerminal":true,"messages":[answer]}))
        .unwrap();
    let probe = terminal
        .writes
        .iter()
        .find(|frame| frame["type"] == "get_state")
        .unwrap();
    // An incomplete follow-up snapshot cannot turn legacy settlement back on.
    adapter.receive(state_reply(probe, "session")).unwrap();
    assert!(adapter.execution.is_active());

    let result = adapter
        .receive(
            json!({"type":"prompt_result","id":request,"status":"completed","agentInvoked":true}),
        )
        .unwrap();
    assert!(result.events.iter().any(|event| matches!(event, Event::Execution {
        run: finished,
        event: crate::agent_execution::ProviderEvent::Finished { outcome: crate::notifications::Kind::Succeeded },
    } if *finished == run)));
    assert!(adapter.execution.is_empty());
}

#[test]
fn modern_mcp_does_not_capture_a_turn_that_ended_before_acknowledgement() {
    let mut adapter = Omp {
        ready: true,
        started: true,
        session_id: Some("session".into()),
        ..Omp::default()
    };
    let probe = adapter.request("get_state");
    let mut state = state_reply(&probe, "session");
    state["data"]["isSettled"] = json!(true);
    adapter.receive(state).unwrap();
    adapter
        .receive(json!({"type":"available_commands_update", "commands":[
            {"name":"fetch", "source":"mcp_prompt"}
        ]}))
        .unwrap();
    let run = RunId::new();
    let prompt = adapter
        .command_for_run(
            run,
            Command::Prompt {
                text: "/fetch".into(),
                attachments: vec![],
                mode: PromptMode::Send,
            },
        )
        .unwrap();
    let request = &prompt.writes[0]["id"];
    let answer = json!({"role":"assistant","timestamp":1,"stopReason":"stop",
        "content":[{"type":"text","text":"Independent reply"}],"usage":{"input":31,"output":17}});
    let frames = [
        json!({"type":"agent_start"}),
        json!({"type":"message_end","message":answer}),
        json!({"type":"agent_end","messages":[answer]}),
        json!({"type":"response","id":request,"command":"prompt","success":true}),
        json!({"type":"prompt_result","id":request,"status":"completed","agentInvoked":true}),
    ];
    let ManagedReplay { snapshot, runs, .. } = replay_managed_frames(&mut adapter, prompt, frames);
    assert_eq!(runs, [(run, State::Succeeded, ResultSummary::default())]);
    assert!(snapshot.items.iter().any(|item| matches!(&item.content,
        ItemContent::Text { text, .. } if text == "Independent reply")));
}

#[test]
fn modern_direct_prompt_waits_for_its_result_when_idle_precedes_acceptance() {
    let mut adapter = Omp {
        ready: true,
        started: true,
        session_id: Some("session".into()),
        ..Omp::default()
    };
    let initial = adapter.request("get_state");
    let mut state = state_reply(&initial, "session");
    state["data"]["isSettled"] = json!(true);
    adapter.receive(state).unwrap();
    let run = RunId::new();
    let prompt = adapter
        .command_for_run(
            run,
            Command::Prompt {
                text: "/fetch".into(),
                attachments: vec![],
                mode: PromptMode::Send,
            },
        )
        .unwrap();
    let request = &prompt.writes[0]["id"];
    adapter.receive(json!({"type":"agent_start"})).unwrap();
    adapter.receive(json!({"type":"agent_end"})).unwrap();
    let accepted = adapter
        .receive(json!({"type":"response","id":request,
        "command":"prompt","success":true}))
        .unwrap();
    adapter
        .receive(state_reply(&accepted.writes[0], "session"))
        .unwrap();
    assert!(adapter.direct_prompt.is_some());
    assert!(adapter.execution.is_active());

    let result = adapter
        .receive(json!({"type":"prompt_result","id":request,
        "status":"completed","agentInvoked":false}))
        .unwrap();
    assert!(result.events.contains(&Event::Execution {
        run,
        event: crate::agent_execution::ProviderEvent::Finished {
            outcome: crate::notifications::Kind::Succeeded,
        },
    }));
    assert!(adapter.direct_prompt.is_none());
    assert!(adapter.execution.is_empty());
}

#[test]
fn late_prompt_failure_reaches_the_frozen_run_without_changing_the_newer_turn() {
    assert_late_prompt_failure(true, None);
}

#[test]
fn a_yielded_failure_keeps_the_original_assistant_diagnostic() {
    assert_late_prompt_failure(false, Some("The original model request failed."));
}

fn assert_late_prompt_failure(is_terminal: bool, assistant_error: Option<&str>) {
    let mut adapter = Omp {
        ready: true,
        started: true,
        ..Omp::default()
    };
    let run = RunId::new();
    let prompt = adapter
        .command_for_run(
            run,
            Command::Prompt {
                text: "Check the old work".into(),
                attachments: vec![],
                mode: PromptMode::Send,
            },
        )
        .unwrap();
    let request = prompt.writes[0]["id"].clone();
    let mut old_message = json!({"role":"assistant","timestamp":1,"stopReason":"stop",
        "content":[{"type":"text","text":"Old answer."}],"usage":{"input":11,"output":3}});
    if let Some(reason) = assistant_error {
        old_message["stopReason"] = "error".into();
        old_message["errorMessage"] = reason.into();
    }
    let newer_message = json!({"role":"assistant","timestamp":2,"stopReason":"stop",
        "content":[{"type":"text","text":"Newer answer."}],"usage":{"input":97,"output":61}});
    let reason = format!(
        "Cost cap reached at the next model request. {}",
        "雪".repeat(6000)
    );
    let receipt = json!({"type":"prompt_result","id":request,"status":"error",
        "agentInvoked":true,"error":{"code":"cost_cap","message":reason}});
    let frames = [
        json!({"type":"response","id":request,"command":"prompt","success":true}),
        json!({"type":"agent_start"}),
        json!({"type":"message_end","message":old_message}),
        json!({"type":"agent_end","isTerminal":is_terminal,"yielded":true,"messages":[old_message]}),
        json!({"type":"agent_start"}),
        json!({"type":"message_end","message":newer_message}),
        json!({"type":"prompt_result","id":"different","status":"error",
            "error":{"message":"Foreign failure"}}),
        receipt.clone(),
        receipt,
    ];
    let ManagedReplay {
        snapshot,
        runs: updates,
        ..
    } = replay_managed_frames(&mut adapter, prompt, frames);
    let [(finished_run, state, result)] = updates.as_slice() else {
        panic!("expected one finished run, got {updates:?}");
    };
    assert_eq!(*finished_run, run);
    assert_eq!(*state, State::Failed);
    assert_eq!(result.text, "Old answer.");
    assert_eq!(result.usage.input_tokens, 11);
    assert_eq!(result.usage.output_tokens, 3);
    assert_eq!(
        result.diagnostic.as_deref(),
        Some(
            assistant_error.unwrap_or(&reason[..reason.floor_char_boundary(MAX_DIAGNOSTIC_BYTES)])
        )
    );
    assert!(snapshot.busy && snapshot.parent_turn_active);
    assert_eq!(snapshot.error, None);
    assert!(snapshot.items.iter().any(|item| matches!(&item.content,
        ItemContent::Text { text, .. } if text == "Newer answer."
    )));
}

#[test]
fn prompt_failures_before_agent_start_keep_the_exact_bounded_reason() {
    for from_receipt in [false, true] {
        let mut adapter = Omp {
            ready: true,
            started: true,
            ..Omp::default()
        };
        let run = RunId::new();
        let prompt = adapter
            .command_for_run(
                run,
                Command::Prompt {
                    text: "Check the release checklist".into(),
                    attachments: vec![],
                    mode: PromptMode::Send,
                },
            )
            .unwrap();
        let request = prompt.writes[0]["id"].clone();
        let reason = format!("Prompt could not start. {}", "雪".repeat(6000));
        let mut frames = vec![
            json!({"type":"response","id":"different","command":"prompt","success":false,
                "error":"Unrelated command failure"}),
            json!({"type":"prompt_result","id":"different","status":"error","agentInvoked":true,
                "sessionSettled":true,"error":{"message":"Unrelated receipt failure"}}),
        ];
        let failure = if from_receipt {
            frames.push(json!({"type":"response","id":request,"command":"prompt","success":true}));
            json!({"type":"prompt_result","id":request,"status":"error","agentInvoked":true,
                "sessionSettled":true,"error":{"code":"cost_cap","message":reason,"retryable":false}})
        } else {
            json!({"type":"response","id":request,"command":"prompt","success":false,"error":reason})
        };
        frames.extend([failure.clone(), failure]);
        let ManagedReplay {
            snapshot,
            runs: updates,
            ..
        } = replay_managed_frames(&mut adapter, prompt, frames);
        let [(finished_run, state, result)] = updates.as_slice() else {
            panic!("expected one finished run, got {updates:?}");
        };
        assert_eq!(*finished_run, run);
        assert_eq!(*state, State::Failed);
        assert!(result.text.is_empty());
        assert_eq!(result.usage, chat::Usage::default());
        assert_eq!(
            result.diagnostic.as_deref(),
            Some(&reason[..reason.floor_char_boundary(MAX_DIAGNOSTIC_BYTES)])
        );
        assert_eq!(snapshot.error.as_deref(), Some(reason.as_str()));
        assert!(!snapshot.parent_turn_active);
    }
}

#[test]
fn correlated_error_record_stays_with_its_turn_after_a_newer_start() {
    let (mut adapter, _, _) = captured_legacy_run(true, "error");
    let request = adapter.execution.meta().unwrap().request.clone();
    let mut events = adapter.receive(json!({"type":"message_end","message":{
        "role":"assistant","content":[],"stopReason":"error","errorMessage":"Original provider reason"
    }})).unwrap().events;
    events.extend(
        adapter
            .receive(json!({"type":"agent_end","isTerminal":true}))
            .unwrap()
            .events,
    );
    events.extend(
        adapter
            .receive(json!({"type":"agent_start"}))
            .unwrap()
            .events,
    );
    events.extend(adapter.receive(json!({"type":"message_end","message":{
        "role":"assistant","content":[],"stopReason":"error","errorMessage":"New turn provider reason"
    }})).unwrap().events);
    let old_result = adapter
        .receive(json!({
            "type":"prompt_result","id":request,"status":"error",
            "error":{"message":"Different prompt result reason"}
        }))
        .unwrap();
    assert!(old_result.suppress_current_notification);
    assert!(!old_result.events.iter().any(|event| matches!(
        event,
        Event::Error { .. }
            | Event::Execution {
                event: crate::agent_execution::ProviderEvent::Scope,
                ..
            }
    )));
    events.extend(old_result.events);
    events.extend(
        adapter
            .receive(json!({"type":"agent_end","isTerminal":true}))
            .unwrap()
            .events,
    );
    let errors = events
        .iter()
        .filter_map(|event| match event {
            Event::Error { message, .. } => Some(message.as_str()),
            _ => None,
        })
        .collect::<Vec<_>>();
    assert_eq!(
        errors,
        vec!["Original provider reason", "New turn provider reason"]
    );
    let mut snapshot = chat::Snapshot {
        ready: true,
        ..Default::default()
    };
    chat::runtime::project_events_for_test(&mut snapshot, events);
    assert_eq!(snapshot.error.as_deref(), Some("New turn provider reason"));

    // A local-only result can complete a later correlated prompt without
    // agent_start, so submission must reset the active report record too.
    let prompt = adapter
        .command_for_run(
            crate::model::RunId::new(),
            Command::Prompt {
                text: "Hello".into(),
                attachments: vec![],
                mode: PromptMode::Send,
            },
        )
        .unwrap();
    let result = adapter
        .receive(json!({
            "type":"prompt_result","id":prompt.writes[0]["id"],"status":"error",
            "error":{"message":"Local prompt result reason"}
        }))
        .unwrap();
    let errors = result
        .events
        .iter()
        .filter_map(|event| match event {
            Event::Error { message, .. } => Some(message.as_str()),
            _ => None,
        })
        .collect::<Vec<_>>();
    assert_eq!(errors, vec!["Local prompt result reason"]);
}

#[test]
fn terminal_error_uses_only_the_last_assistant_failure_reason() {
    use crate::notifications::Kind;
    for (stop_reason, reason, outcome, expected) in [
        ("stop", json!("stale reason"), Kind::Succeeded, None),
        ("aborted", json!("stale reason"), Kind::Cancelled, None),
        (
            "error",
            json!("Replacement reason"),
            Kind::Failed,
            Some("Replacement reason"),
        ),
        ("error", Value::Null, Kind::Failed, None),
        ("error", json!(""), Kind::Failed, None),
        ("error", json!(" \n "), Kind::Failed, None),
    ] {
        let mut adapter = Omp::default();
        adapter.receive(json!({"type":"agent_start"})).unwrap();
        let failed = adapter.receive(json!({"type":"message_end","message":{
            "role":"assistant","content":[],"stopReason":"error","errorMessage":"API quota exhausted"
        }})).unwrap();
        let intermediate = adapter
            .receive(json!({"type":"agent_end","isTerminal":false}))
            .unwrap();
        assert!(
            !failed
                .events
                .iter()
                .chain(&intermediate.events)
                .any(|event| matches!(event, Event::Error { .. } | Event::TurnFinished { .. }))
        );
        let reply = adapter
            .receive(json!({"type":"message_end","message":{
                "role":"assistant","content":[],"stopReason":stop_reason,"errorMessage":reason
            }}))
            .unwrap();
        assert!(
            !reply
                .events
                .iter()
                .any(|event| matches!(event, Event::Error { .. }))
        );
        let terminal = adapter
            .receive(json!({"type":"agent_end","isTerminal":true}))
            .unwrap();
        assert!(terminal.events.iter().any(|event| matches!(event,
            Event::TurnFinished { outcome: actual, .. } if *actual == outcome)));
        let errors = terminal
            .events
            .iter()
            .filter_map(|event| match event {
                Event::Error {
                    message,
                    fatal: false,
                } => Some(message.as_str()),
                _ => None,
            })
            .collect::<Vec<_>>();
        assert_eq!(errors, expected.into_iter().collect::<Vec<_>>());
    }
}

#[test]
fn history_restores_only_the_latest_assistant_error_after_all_pages() {
    for (later, expected) in [
        (json!({"role":"user","content":"retry"}), None),
        (
            json!({"role":"assistant","content":[],"stopReason":"stop"}),
            None,
        ),
        (
            json!({"role":"assistant","content":[],"stopReason":"error","errorMessage":"Replacement reason"}),
            Some("Replacement reason"),
        ),
    ] {
        let mut adapter = Omp::default();
        let request = adapter.history_page(None);
        let first = adapter.receive(json!({
            "type":"response","command":"get_messages_page","id":request["id"],"success":true,
            "data":{"messages":[{"role":"assistant","content":[],"stopReason":"error","errorMessage":"API quota exhausted"}],"nextCursor":"next"}
        })).unwrap();
        assert!(
            !first
                .events
                .iter()
                .any(|event| matches!(event, Event::Error { .. }))
        );
        let last = adapter.receive(json!({
            "type":"response","command":"get_messages_page","id":first.writes[0]["id"],"success":true,
            "data":{"messages":[later]}
        })).unwrap();
        let mut snapshot = chat::Snapshot::default();
        chat::runtime::project_events_for_test(&mut snapshot, last.events);
        assert_eq!(snapshot.error.as_deref(), expected);
        assert!(snapshot.ready);
        assert!(!snapshot.busy);
    }
}

#[test]
fn a_reopened_conversation_shows_what_its_ended_process_left_running_as_stopped() {
    use crate::chat::runtime::history_test::HistoryHarness;

    let call = |id: &str| {
        json!({"role":"assistant","timestamp":1,"content":[
            {"type":"toolCall","id":id,"name":"bash","arguments":{"command":format!("make {id}")}},
            {"type":"toolCall","id":format!("{id}-look"),"name":"look","arguments":{"at":id}}]})
    };
    let result = |id: &str| {
        json!({"role":"toolResult","timestamp":2,"toolCallId":id,"toolName":"bash",
            "content":[{"type":"text","text":"Built"}]})
    };
    let status = |shown: &HistoryHarness, id: &str| {
        shown
            .items
            .iter()
            .find(|item| item.id == format!("tool:{id}"))
            .and_then(|item| item.content.status())
    };
    for turn_began in [false, true] {
        let mut adapter = Omp::default();
        let mut shown = HistoryHarness::default();
        let request = adapter.history_page(None);
        let first = adapter
            .receive(
                json!({"type":"response","command":"get_messages_page","id":request["id"],
                "success":true,"data":{"messages":[call("done")],"nextCursor":"next"}}),
            )
            .unwrap();
        let request = first.writes[0].clone();
        shown.apply_step(first);
        // Its result may be on the next page.
        assert_eq!(status(&shown, "done"), Some(ToolStatus::Running));
        if turn_began {
            shown.apply_step(adapter.receive(json!({"type":"agent_start"})).unwrap());
        }
        shown.apply_step(
            adapter
                .receive(
                    json!({"type":"response","command":"get_messages_page","id":request["id"],
                    "success":true,"data":{"messages":[
                        result("done"), result("done-look"), call("cut"),
                    ],"nextCursor":null}}),
                )
                .unwrap(),
        );
        assert_eq!(status(&shown, "done"), Some(ToolStatus::Succeeded));
        assert_eq!(status(&shown, "done-look"), Some(ToolStatus::Succeeded));
        // The last calls can be those of a turn that began meanwhile.
        let left = if turn_began {
            ToolStatus::Running
        } else {
            ToolStatus::Stopped
        };
        assert_eq!(status(&shown, "cut"), Some(left));
        assert_eq!(status(&shown, "cut-look"), Some(left));
        // Nobody here saw them begin, or how long they took.
        for item in &shown.items {
            assert_eq!(item.started_at, None, "{item:?}");
            assert!(item.at.is_some_and(|at| at <= 2), "{item:?}");
        }

        // What runs from now on isn't the history's.
        shown.apply_step(
            adapter
                .receive(
                    json!({"type":"tool_execution_start","toolCallId":"new","toolName":"bash",
                    "args":{"command":"make new"}}),
                )
                .unwrap(),
        );
        assert_eq!(status(&shown, "new"), Some(ToolStatus::Running));
    }
}

/// A restored message came when OMP says, not when it was read back.
#[test]
fn a_reopened_conversation_keeps_when_its_messages_came() {
    use crate::chat::runtime::history_test::HistoryHarness;

    let mut adapter = Omp::default();
    let request = adapter.history_page(None);
    let step = adapter
        .receive(json!({
            "type":"response","command":"get_messages_page","id":request["id"],"success":true,
            "data":{"messages":[
                {"role":"user","content":"Tidy the shed","timestamp":1_797_757_200_000_u64},
                {"role":"assistant","content":[{"type":"text","text":"Tidy now"}],
                    "timestamp":1_797_757_201_000_u64,"completedAt":1_797_757_500_000_u64},
            ],"nextCursor":null}
        }))
        .unwrap();
    let mut shown = HistoryHarness::default();
    shown.apply_step(step);
    assert_eq!(
        shown.items.iter().map(|item| item.at).collect::<Vec<_>>(),
        [Some(1_797_757_200_000), Some(1_797_757_500_000)]
    );
    assert_eq!(shown.finished_at, None);
}

/// A subagent's restored messages came when OMP says too.
#[test]
fn a_reopened_subagent_keeps_when_its_messages_came() {
    use crate::chat::runtime::history_test::HistoryHarness;

    let mut adapter = Omp::default();
    let mut shown = HistoryHarness::default();
    let listed = adapter
        .receive(json!({"type":"subagent_progress","payload":{
            "progress":{"id":"child","status":"aborted"}}}))
        .unwrap();
    let request = listed.writes[0]["id"].clone();
    shown.apply_step(listed);
    let step = adapter
        .receive(json!({
            "type":"response","id":request,"command":"get_subagent_messages","success":true,
            "data":{"messages":[
                {"role":"user","content":"Tidy the shed","timestamp":1},
                {"role":"assistant","timestamp":2,"completedAt":3,"content":[
                    {"type":"toolCall","id":"cut","name":"bash","arguments":{"command":"sweep"}}]},
                {"role":"user","content":"Go on"},
                child_reply(4, "error", "Refused"),
            ]}
        }))
        .unwrap();
    shown.apply_step(step);
    shown.exit();
    let times: Vec<_> = shown.subagents[0]
        .items
        .iter()
        .map(|item| (item.at, item.started_at))
        .collect();
    assert_eq!(
        times,
        [
            (Some(1), None),
            (Some(3), None),
            (None, None),
            (Some(4), None)
        ],
        "{:?}",
        shown.subagents[0].items
    );
}

#[test]
fn live_turn_invalidates_the_error_in_pending_history_pages() {
    let mut adapter = Omp::default();
    let request = adapter.history_page(None);
    let first = adapter.receive(json!({
        "type":"response","command":"get_messages_page","id":request["id"],"success":true,
        "data":{"messages":[{"role":"assistant","content":[],"stopReason":"error","errorMessage":"Old reason"}],"nextCursor":"next"}
    })).unwrap();
    adapter.receive(json!({"type":"agent_start"})).unwrap();
    adapter
        .receive(json!({"type":"message_end","message":{
            "role":"assistant","content":[],"stopReason":"stop"
        }}))
        .unwrap();
    adapter
        .receive(json!({"type":"agent_end","isTerminal":true}))
        .unwrap();
    let last = adapter.receive(json!({
        "type":"response","command":"get_messages_page","id":first.writes[0]["id"],"success":true,
        "data":{"messages":[{"role":"assistant","content":[],"stopReason":"error","errorMessage":"Old reason"}]}
    })).unwrap();
    assert!(
        !last
            .events
            .iter()
            .any(|event| matches!(event, Event::Error { .. }))
    );
}

#[test]
fn attention_waits_for_agent_end_and_ignores_compaction_and_tools() {
    use crate::notifications::Kind;
    for (reason, expected) in [
        ("stop", Some(Kind::Succeeded)),
        ("error", Some(Kind::Failed)),
        ("aborted", Some(Kind::Cancelled)),
        ("toolUse", None),
    ] {
        let mut adapter = Omp::default();
        adapter.receive(json!({"type":"agent_start"})).unwrap();
        let message = adapter.receive(json!({"type":"message_end","message":{"role":"assistant","stopReason":reason,"content":[]}})).unwrap();
        assert!(
            !message
                .events
                .iter()
                .any(|event| matches!(event, Event::TurnFinished { .. }))
        );
        let compact = adapter
            .receive(json!({"type":"auto_compaction_end"}))
            .unwrap();
        assert!(
            !compact
                .events
                .iter()
                .any(|event| matches!(event, Event::TurnFinished { .. }))
        );
        let ended = adapter.receive(json!({"type":"agent_end"})).unwrap();
        assert_eq!(
            ended.events.iter().find_map(|event| match event {
                Event::TurnFinished { outcome, .. } => Some(*outcome),
                _ => None,
            }),
            expected
        );
        let duplicate = adapter.receive(json!({"type":"agent_end"})).unwrap();
        assert!(
            !duplicate
                .events
                .iter()
                .any(|event| matches!(event, Event::TurnFinished { .. }))
        );
    }
}

#[test]
fn ending_auto_compaction_keeps_a_continuing_turn_busy() {
    let mut adapter = Omp {
        ready: true,
        session_id: Some("session".into()),
        ..Omp::default()
    };
    let prompt = || Command::Prompt {
        text: "Another prompt".into(),
        attachments: Vec::new(),
        mode: PromptMode::Send,
    };

    adapter.receive(json!({"type":"agent_start"})).unwrap();
    adapter
        .receive(json!({"type":"agent_end","isTerminal":false,"yielded":false}))
        .unwrap();
    adapter
        .receive(json!({"type":"auto_compaction_start","reason":"overflow"}))
        .unwrap();
    let compacted = adapter
        .receive(json!({"type":"auto_compaction_end","aborted":false,"willRetry":true}))
        .unwrap();
    assert!(compacted.events.contains(&Event::Status {
        busy: true,
        detail: "Working".into(),
    }));
    assert!(adapter.command(prompt()).is_err());
    assert!(
        !compacted
            .events
            .iter()
            .any(|event| matches!(event, Event::TurnSettled | Event::TurnFinished { .. }))
    );
    let request = compacted
        .writes
        .iter()
        .find(|frame| frame["type"] == "get_state")
        .unwrap();
    // The provider may have no active stream until it starts the retry.
    let snapshot = adapter.receive(state_reply(request, "session")).unwrap();
    assert!(snapshot.events.contains(&Event::Status {
        busy: true,
        detail: "Working".into(),
    }));
    assert!(adapter.command(prompt()).is_err());

    adapter.receive(json!({"type":"agent_start"})).unwrap();
    let finished = adapter
        .receive(json!({"type":"agent_end","isTerminal":true,"yielded":true}))
        .unwrap();
    assert!(finished.events.contains(&Event::TurnSettled));
    assert!(finished.events.contains(&Event::Status {
        busy: false,
        detail: "Ready".into(),
    }));
    assert!(adapter.command(prompt()).is_ok());
}

#[test]
fn an_old_abort_recovers_after_a_paused_turn_stops_without_a_terminal_event() {
    let mut adapter = Omp {
        ready: true,
        session_id: Some("session".into()),
        ..Omp::default()
    };
    adapter.receive(json!({"type":"agent_start"})).unwrap();
    adapter
        .receive(json!({"type":"agent_end","isTerminal":false}))
        .unwrap();

    let interrupt = adapter.command(Command::Interrupt).unwrap();
    let abort = &interrupt.writes[0];
    adapter
        .receive(json!({"type":"auto_compaction_start","reason":"overflow"}))
        .unwrap();
    let maintenance = adapter
        .receive(json!({"type":"auto_compaction_end","aborted":true,"willRetry":false}))
        .unwrap();
    let old_state = maintenance
        .writes
        .iter()
        .find(|frame| frame["type"] == "get_state")
        .unwrap();
    adapter.receive(state_reply(old_state, "session")).unwrap();
    assert!(adapter.activity.is_busy());

    let wrong_abort = json!({"id":"different-abort"});
    assert!(
        adapter
            .receive(abort_reply(&wrong_abort))
            .unwrap()
            .writes
            .is_empty()
    );
    let acknowledged = adapter.receive(abort_reply(abort)).unwrap();
    let probe = &acknowledged.writes[0];
    assert_eq!(probe["type"], "get_state");
    assert!(adapter.activity.is_busy());

    let stopped = adapter.receive(state_reply(probe, "session")).unwrap();
    assert!(stopped.events.contains(&Event::Status {
        busy: false,
        detail: "Ready".into(),
    }));
    assert!(stopped.events.contains(&Event::TurnSettled));
    assert!(
        !stopped
            .events
            .iter()
            .any(|event| matches!(event, Event::Execution { .. }))
    );
    // With no run to answer for it, the turn itself still says that its
    // outcome is unknown, once.
    assert_eq!(
        stopped
            .events
            .iter()
            .filter_map(|event| match event {
                Event::TurnFinished { key: None, outcome } => Some(*outcome),
                Event::TurnFinished { .. } => unreachable!(),
                _ => None,
            })
            .collect::<Vec<_>>(),
        [crate::notifications::Kind::Interrupted]
    );
    assert!(
        adapter
            .command(Command::Prompt {
                text: "A new prompt".into(),
                attachments: Vec::new(),
                mode: PromptMode::Send,
            })
            .is_ok()
    );
    assert!(
        adapter
            .receive(abort_reply(abort))
            .unwrap()
            .writes
            .is_empty()
    );
}

#[test]
fn an_old_abort_reply_or_idle_probe_cannot_retire_a_newer_turn() {
    for acknowledge_before_start in [false, true] {
        let mut adapter = Omp {
            ready: true,
            session_id: Some("session".into()),
            ..Omp::default()
        };
        adapter.receive(json!({"type":"agent_start"})).unwrap();
        adapter
            .receive(json!({"type":"agent_end","isTerminal":false}))
            .unwrap();
        let interrupt = adapter.command(Command::Interrupt).unwrap();
        let abort = &interrupt.writes[0];
        let probe = acknowledge_before_start.then(|| {
            adapter
                .receive(abort_reply(abort))
                .unwrap()
                .writes
                .remove(0)
        });

        adapter.receive(json!({"type":"agent_start"})).unwrap();
        let stale = if let Some(probe) = probe {
            adapter.receive(state_reply(&probe, "session")).unwrap()
        } else {
            adapter.receive(abort_reply(abort)).unwrap()
        };
        assert!(stale.writes.is_empty());
        assert!(!stale.events.iter().any(|event| matches!(
            event,
            Event::Status { busy: false, .. } | Event::TurnSettled | Event::TurnFinished { .. }
        )));
        assert!(adapter.activity.is_busy());
        let finished = adapter
            .receive(json!({"type":"agent_end","isTerminal":true}))
            .unwrap();
        assert!(finished.events.contains(&Event::TurnSettled));
        assert!(!adapter.activity.is_busy());
    }
}

#[test]
fn an_abort_ack_preserves_the_exact_outcome_on_modern_omp() {
    use crate::{agent_execution::ProviderEvent, notifications::Kind};
    let (mut adapter, run, _) = captured_legacy_run(true, "stop");
    let prompt = adapter.execution.meta().unwrap().request.clone();
    adapter
        .receive(json!({"type":"agent_end","isTerminal":false}))
        .unwrap();
    let interrupt = adapter.command(Command::Interrupt).unwrap();
    let acknowledged = adapter.receive(abort_reply(&interrupt.writes[0])).unwrap();
    let mut state = state_reply(
        &acknowledged.writes[0],
        adapter.session_id.as_deref().unwrap(),
    );
    state["data"]["isSettled"] = true.into();
    let idle = adapter.receive(state).unwrap();
    assert!(adapter.activity.is_busy());
    assert!(!idle.events.iter().any(|event| matches!(
        event,
        Event::Execution { .. } | Event::TurnSettled | Event::TurnFinished { .. }
    )));
    // Main defers an observing run's exact result to its terminal frame.
    let mut result = adapter
        .receive(json!({"type":"prompt_result","id":prompt,"status":"completed"}))
        .unwrap();
    result.events.extend(
        adapter
            .receive(json!({"type":"agent_end","isTerminal":true}))
            .unwrap()
            .events,
    );
    assert!(result.events.contains(&Event::Execution {
        run,
        event: ProviderEvent::Finished {
            outcome: Kind::Succeeded
        },
    }));
}

fn stop_legacy_pause(adapter: &mut Omp) -> Step {
    stop_legacy_pause_as(adapter, false)
}

fn stop_legacy_pause_as(adapter: &mut Omp, reader: bool) -> Step {
    adapter
        .receive(json!({"type":"agent_end","isTerminal":false}))
        .unwrap();
    let interrupt = if reader {
        adapter.interrupt_by_reader().unwrap()
    } else {
        adapter.command(Command::Interrupt).unwrap()
    };
    let mut acknowledged = adapter.receive(abort_reply(&interrupt.writes[0])).unwrap();
    let session = adapter.session_id.clone().unwrap();
    let mut idle = adapter
        .receive(state_reply(&acknowledged.writes[0], &session))
        .unwrap();
    acknowledged.events.append(&mut idle.events);
    idle.events = acknowledged.events;
    idle
}

#[test]
fn a_reader_stop_follows_a_submitted_prompt_that_starts_during_abort() {
    use crate::chat::runtime::history_test::HistoryHarness;

    for (acknowledged, abort_reply_first) in
        [(false, true), (true, true), (false, false), (true, false)]
    {
        let (mut adapter, _, prompt) = managed_test_prompt();
        let mut live = HistoryHarness::default();
        let request = prompt.writes[0]["id"].clone();
        live.apply_step(prompt);
        let ack = json!({"type":"response","command":"prompt", "id":request,"success":true});
        if acknowledged {
            live.apply_step(adapter.receive(ack.clone()).unwrap());
        }
        assert!(live.busy && !live.parent_turn_active);

        // Each press sends an unscoped abort immediately, even before
        // the prompt acknowledgement and while replies are outstanding.
        let mut attempts = Vec::new();
        for _ in 0..3 {
            let stop = adapter.interrupt_by_reader().unwrap();
            assert_eq!(stop.writes.len(), 1);
            assert_eq!(stop.writes[0]["type"], "abort");
            attempts.push(stop.writes[0].clone());
        }
        live.apply_step(adapter.receive(json!({"type":"agent_start"})).unwrap());
        if !acknowledged {
            live.apply_step(adapter.receive(ack).unwrap());
        }
        let terminal = json!({"type":"agent_end","isTerminal":true});
        let ended = if abort_reply_first {
            None
        } else {
            let ended = adapter.receive(terminal.clone()).unwrap();
            let probe = write(&ended, "get_state");
            live.apply_step(ended);
            Some(probe)
        };
        let accepted = adapter.receive(abort_reply(&attempts[0])).unwrap();
        assert!(
            accepted.writes.is_empty(),
            "startup attribution does not probe"
        );
        assert!(accepted.events.contains(&Event::ReaderStopAccepted));
        live.apply_step(accepted);
        live.apply_step(
            adapter
                .receive(json!({"type":"response","command":"abort",
                    "id":attempts[1]["id"],"success":false,"error":"Already stopped"
                }))
                .unwrap(),
        );

        let probe = ended.unwrap_or_else(|| {
            let ended = adapter.receive(terminal).unwrap();
            let probe = write(&ended, "get_state");
            live.apply_step(ended);
            probe
        });
        let idle = adapter.receive(state_reply(&probe, "original")).unwrap();
        live.apply_step(idle);
        assert_eq!(live.turn_generation, 1);
        assert_eq!(live.detail, chat::TURN_OUTCOME_UNKNOWN);
        assert!(live.unknown_turn_stopped_by_reader);
    }
}

#[test]
fn a_refused_reader_stop_does_not_reclassify_the_omp_tool_use_ending() {
    use crate::chat::runtime::history_test::HistoryHarness;

    for before_start in [false, true] {
        let (mut adapter, _, prompt) = managed_test_prompt();
        let mut live = HistoryHarness::default();
        let request = prompt.writes[0]["id"].clone();
        live.apply_step(prompt);
        live.apply_step(
            adapter
                .receive(json!({"type":"response","command":"prompt",
            "id":request,"success":true}))
                .unwrap(),
        );

        let start = json!({"type":"agent_start"});
        if !before_start {
            live.apply_step(adapter.receive(start.clone()).unwrap());
        }
        let stop = adapter.interrupt_by_reader().unwrap();
        let abort = &stop.writes[0];
        if before_start {
            live.apply_step(adapter.receive(start).unwrap());
        }
        live.apply_step(
            adapter
                .receive(json!({"type":"response","command":"abort",
            "id":abort["id"],"success":false,"error":"Abort rejected"}))
                .unwrap(),
        );
        live.apply_step(
            adapter
                .receive(json!({"type":"message_end","message":{
                    "role":"assistant","timestamp":1,"stopReason":"toolUse","content":[]
                }}))
                .unwrap(),
        );
        let ended = adapter
            .receive(json!({"type":"agent_end","isTerminal":true}))
            .unwrap();
        let probe = ended
            .writes
            .iter()
            .find(|frame| frame["type"] == "get_state")
            .unwrap()
            .clone();
        live.apply_step(ended);
        live.apply_step(adapter.receive(state_reply(&probe, "original")).unwrap());
        assert_eq!(live.detail, chat::TURN_OUTCOME_UNKNOWN);
        assert!(!live.unknown_turn_stopped_by_reader);
    }
}

#[test]
fn a_reader_stop_during_idle_compaction_does_not_follow_a_pending_prompt() {
    let (mut adapter, _, prompt) = managed_test_prompt();
    adapter
        .receive(json!({"type":"response","command":"prompt",
                "id":prompt.writes[0]["id"],"success":true}))
        .unwrap();
    adapter
        .receive(json!({"type":"auto_compaction_start","reason":"idle"}))
        .unwrap();
    let stop = adapter.interrupt_by_reader().unwrap();
    assert_eq!(stop.writes[0]["type"], "abort");
    adapter
        .receive(json!({"type":"auto_compaction_end","aborted":true,"willRetry":false}))
        .unwrap();
    let started = adapter.receive(json!({"type":"agent_start"})).unwrap();
    assert!(started.events.contains(&Event::TurnStarted));
    let accepted = adapter.receive(abort_reply(&stop.writes[0])).unwrap();
    assert!(!accepted.events.contains(&Event::ReaderStopAccepted));
}

#[test]
fn an_unknown_turn_is_restored_only_for_the_same_saved_omp_exchange() {
    use crate::chat::runtime::history_test::HistoryHarness;
    const SESSION: &str = "aaaaaaaa-aaaa-4aaa-8aaa-aaaaaaaaaaaa";
    let directory = crate::test_fixture::tempdir().unwrap();
    let root = directory.path().join("outcomes");
    let mut old = Omp {
        ready: true,
        started: true,
        session_id: Some(SESSION.into()),
        saved_outcome: Some(saved_outcome::SavedOutcome::new(root.clone(), false)),
        ..Omp::default()
    };
    let prompt = json!({"role":"user","timestamp":5,"content":"Inspect the repository"});
    let reply =
        json!({"role":"assistant","timestamp":6,"content":[{"type":"text","text":"Partial work"}]});
    let mut live = HistoryHarness::default();
    live.apply_step(
        old.receive(json!({"type":"message_start","message":prompt}))
            .unwrap(),
    );
    live.apply_step(old.receive(json!({"type":"agent_start"})).unwrap());
    live.apply_step(
        old.receive(json!({"type":"message_end","message":reply}))
            .unwrap(),
    );
    live.apply_step(stop_legacy_pause_as(&mut old, true));
    assert_eq!(live.detail, chat::TURN_OUTCOME_UNKNOWN);
    assert!(live.unknown_turn_stopped_by_reader);
    old.receive(json!({"type":"message_start","message":{
        "role":"user","timestamp":7,"content":"A later prompt before its start"
    }}))
    .unwrap();
    old.maintain_turn_outcome(Some(chat::UnknownTurnOutcome {
        finished_at: 42,
        stopped_by_reader: live.unknown_turn_stopped_by_reader,
    }));
    drop(old);

    let reopen =
        |messages: Vec<Value>| {
            let mut adapter = Omp {
                expected_session: Some(SESSION.into()),
                saved_outcome: Some(saved_outcome::SavedOutcome::new(root.clone(), true)),
                ..Omp::default()
            };
            let mut live = HistoryHarness::default();
            let state = adapter.request("get_state");
            let attached = adapter.receive(state_reply(&state, SESSION)).unwrap();
            let page = write(&attached, "get_messages_page");
            live.apply_step(attached);
            live.apply_step(adapter.receive(json!({"type":"response","command":"get_messages_page",
            "id":page["id"],"success":true,"data":{"messages":messages,"nextCursor":null}
        })).unwrap());
            (adapter, live)
        };
    let mut edited = reply.clone();
    edited["content"][0]["text"] = "Later work".into();
    let (mut mismatched, mismatch) = reopen(vec![prompt.clone(), edited]);
    assert_eq!(mismatch.finished_at, None);
    assert_ne!(mismatch.detail, chat::TURN_OUTCOME_UNKNOWN);
    assert!(!mismatch.unknown_turn_stopped_by_reader);
    let (mut reopened, restored) = reopen(vec![prompt.clone(), reply.clone()]);
    assert_eq!(restored.finished_at, Some(42));
    assert_eq!(restored.detail, chat::TURN_OUTCOME_UNKNOWN);
    assert!(restored.unknown_turn_stopped_by_reader);
    assert!(
        restored.completions.is_empty(),
        "restoring history must not notify again"
    );

    let active_receipt = crate::instance::owned_lock(
        &root.join(format!("{SESSION}.json")),
        libc::LOCK_EX | libc::LOCK_NB,
    )
    .unwrap();
    let refusal = reopened
        .command(Command::Prompt {
            text: "A later prompt".into(),
            attachments: vec![],
            mode: PromptMode::Send,
        })
        .unwrap_err();
    assert!(refusal.contains("Could not save the previous Oh My Pi turn state"));
    drop(active_receipt);

    // Previously another conversation could hold this shared lock while
    // the start queued an unlink that died with the actor. Returning via
    // /tree makes the old projected exchange match again.
    let _other_conversation = crate::instance::owned_lock(
        &directory.path().join("receipts.lock"),
        libc::LOCK_EX | libc::LOCK_NB,
    )
    .unwrap();
    mismatched.receive(json!({"type":"agent_start"})).unwrap();
    drop(mismatched);
    let (_, after_mismatch_start) = reopen(vec![prompt.clone(), reply.clone()]);
    assert_eq!(after_mismatch_start.finished_at, None);

    let mut restored = restored;
    restored.apply_step(reopened.receive(json!({"type":"agent_start"})).unwrap());
    assert_eq!(restored.turn_generation, live.turn_generation);
    assert!(!restored.unknown_turn_stopped_by_reader);
    // An unconfirmed stop from outside the reader's chat closes the
    // replacement process's first turn, with the same generation.
    restored.apply_step(stop_legacy_pause(&mut reopened));
    assert_eq!(restored.detail, chat::TURN_OUTCOME_UNKNOWN);
    assert!(!restored.unknown_turn_stopped_by_reader);
    reopened.maintain_turn_outcome(Some(chat::UnknownTurnOutcome {
        finished_at: 43,
        stopped_by_reader: restored.unknown_turn_stopped_by_reader,
    }));
    let (_, after_new_start) = reopen(vec![prompt, reply]);
    assert_eq!(after_new_start.finished_at, None);
}

#[test]
fn a_legacy_stop_between_loops_interrupts_the_paused_managed_run() {
    use crate::{agent_execution::ProviderEvent, notifications::Kind};
    let (mut adapter, run, _) = captured_legacy_run(true, "stop");
    let idle = stop_legacy_pause(&mut adapter);
    assert!(!adapter.activity.is_busy());
    assert!(adapter.execution.is_empty());
    assert!(idle.events.contains(&Event::Execution {
        run,
        event: ProviderEvent::Finished {
            outcome: Kind::Interrupted
        },
    }));
    // The original prompt may have succeeded before OMP rewrote its end,
    // so the conversation is told its outcome is unknown: neither a
    // success nor a cancellation, and not left to read as a finish.
    let outcomes: Vec<_> = idle
        .events
        .iter()
        .filter_map(|event| match event {
            Event::TurnFinished { outcome, .. } => Some(*outcome),
            _ => None,
        })
        .collect();
    assert_eq!(outcomes, [Kind::Interrupted]);
    assert_eq!(idle.execution_without_usage, Some(run));
    assert!(
        adapter
            .command_for_run(
                crate::model::RunId::new(),
                Command::Prompt {
                    text: "Next".into(),
                    attachments: vec![],
                    mode: PromptMode::Send,
                },
            )
            .is_ok()
    );
}

#[test]
fn a_legacy_stop_between_loops_holds_sends_for_a_pending_slash_receipt() {
    use crate::{agent_execution::ProviderEvent, notifications::Kind};
    let mut adapter = Omp {
        ready: true,
        started: true,
        session_id: Some("session".into()),
        async_slash_commands: Some(HashMap::from([(
            "slow-extension".to_owned(),
            AsyncSlashCommand::Extension,
        )])),
        ..Omp::default()
    };
    let prompt = |text: &str| Command::Prompt {
        text: text.into(),
        attachments: vec![],
        mode: PromptMode::Send,
    };
    let run = RunId::new();
    let send = adapter
        .command_for_run(run, prompt("/slow-extension"))
        .unwrap();
    let id = &send.writes[0]["id"];
    adapter
        .receive(json!({"type":"response","command":"prompt","id":id,"success":true}))
        .unwrap();
    adapter.receive(json!({"type":"agent_start"})).unwrap();
    assert!(adapter.execution.meta().unwrap().slash_receipt_pending);

    let idle = stop_legacy_pause(&mut adapter);
    assert!(idle.events.contains(&Event::Execution {
        run,
        event: ProviderEvent::Finished {
            outcome: Kind::Interrupted
        },
    }));
    assert!(matches!(
        &idle.execution_capture,
        Some(ExecutionCapture::Discard { run: actual, .. }) if *actual == run
    ));
    assert!(
        !idle
            .events
            .iter()
            .any(|event| matches!(event, Event::TurnFinished { key: Some(_), .. }))
    );
    assert!(!adapter.activity.is_busy());
    assert!(
        adapter
            .command_for_run(RunId::new(), prompt("Next"))
            .is_err()
    );
    adapter
        .receive(json!({"type":"prompt_result","id":id,"agentInvoked":false}))
        .unwrap();
    assert!(
        adapter
            .command_for_run(RunId::new(), prompt("Next"))
            .is_ok()
    );
}

#[test]
fn stale_legacy_abort_proof_cannot_settle_a_resumed_managed_turn() {
    use crate::{agent_execution::ProviderEvent, notifications::Kind};
    for acknowledge_before_resume in [false, true] {
        let (mut adapter, run, _) = captured_legacy_run(true, "stop");
        let prompt = adapter.execution.meta().unwrap().request.clone();
        let interrupt = adapter.command(Command::Interrupt).unwrap();
        adapter
            .receive(json!({"type":"agent_end","isTerminal":false}))
            .unwrap();
        let ack = abort_reply(&interrupt.writes[0]);
        let probe = acknowledge_before_resume.then(|| {
            let step = adapter.receive(ack.clone()).unwrap();
            state_reply(&step.writes[0], adapter.session_id.as_deref().unwrap())
        });

        adapter.receive(json!({"type":"agent_start"})).unwrap();
        adapter
            .receive(json!({"type":"agent_end","isTerminal":false}))
            .unwrap();
        let stale = adapter.receive(probe.unwrap_or(ack)).unwrap();
        assert!(stale.writes.is_empty());
        assert!(!stale.events.iter().any(|event| matches!(
            event,
            Event::Execution { .. } | Event::TurnSettled | Event::TurnFinished { .. }
        )));
        assert!(adapter.activity.is_busy());
        let mut result = adapter
            .receive(json!({"type":"prompt_result","id":prompt,"status":"completed"}))
            .unwrap();
        result.events.extend(
            adapter
                .receive(json!({"type":"agent_end","isTerminal":true}))
                .unwrap()
                .events,
        );
        assert!(result.events.contains(&Event::Execution {
            run,
            event: ProviderEvent::Finished {
                outcome: Kind::Succeeded
            },
        }));
    }
}

#[test]
fn a_legacy_abort_does_not_settle_an_unaccepted_managed_prompt() {
    let (mut adapter, _, _) = captured_legacy_run(false, "stop");
    let prompt = adapter.execution.meta().unwrap().request.clone();
    adapter
        .receive(json!({"type":"agent_end","isTerminal":false}))
        .unwrap();
    let interrupt = adapter.command(Command::Interrupt).unwrap();
    let acknowledged = adapter.receive(abort_reply(&interrupt.writes[0])).unwrap();
    assert!(acknowledged.writes.is_empty());
    assert!(adapter.activity.is_busy());
    assert_eq!(
        adapter
            .execution
            .meta()
            .map(|execution| execution.request.as_str()),
        Some(prompt.as_str()),
    );
}

#[test]
fn an_idle_compaction_returns_to_ready_without_settling_a_turn() {
    let mut adapter = Omp {
        ready: true,
        ..Omp::default()
    };

    let compacting = adapter
        .receive(json!({"type":"auto_compaction_start","reason":"idle"}))
        .unwrap();
    assert!(compacting.events.contains(&Event::Status {
        busy: true,
        detail: "Compacting".into(),
    }));
    let compacted = adapter
        .receive(json!({"type":"auto_compaction_end","aborted":false,"willRetry":false}))
        .unwrap();
    assert!(compacted.events.contains(&Event::Status {
        busy: false,
        detail: "Ready".into(),
    }));
    assert!(
        !compacted
            .events
            .iter()
            .any(|event| matches!(event, Event::TurnSettled | Event::TurnFinished { .. }))
    );
}

#[test]
fn a_state_reply_from_before_a_turn_keeps_its_activity_and_updates_metadata() {
    let mut adapter = Omp {
        ready: true,
        session_id: Some("session".into()),
        ..Omp::default()
    };
    let request = adapter.request("get_state");
    adapter.receive(json!({"type":"agent_start"})).unwrap();

    let mut reply = state_reply(&request, "session");
    reply["data"]["sessionName"] = "Updated session name".into();
    reply["data"]["interruptMode"] = "wait".into();
    let step = adapter.receive(reply).unwrap();

    assert!(step.events.contains(&Event::Status {
        busy: true,
        detail: "Working".into(),
    }));
    assert!(step.events.contains(&Event::Session {
        id: "session".into(),
        title: Some("Updated session name".into()),
    }));
    assert!(step.events.contains(&Event::InterruptMode("wait".into())));
}

#[test]
fn switching_sessions_rechecks_unscoped_activity_before_loading_history() {
    for turn_in_new_session in [false, true] {
        let mut adapter = Omp {
            ready: true,
            session_id: Some("old".into()),
            ..Omp::default()
        };
        let request = adapter.request("get_state");
        adapter.receive(json!({"type":"agent_start"})).unwrap();

        let switched = adapter.receive(state_reply(&request, "new")).unwrap();
        assert_eq!(adapter.session_id.as_deref(), Some("new"));
        assert!(switched.events.contains(&Event::Ready(false)));
        assert!(switched.events.contains(&Event::Status {
            busy: true,
            detail: "Loading conversation".into(),
        }));
        assert_eq!(switched.writes.len(), 1);
        assert_eq!(switched.writes[0]["type"], "get_state");
        assert_ne!(switched.writes[0]["id"], request["id"]);

        if turn_in_new_session {
            // The start arrived after the new session was confirmed.
            let started = adapter.receive(json!({"type":"agent_start"})).unwrap();
            assert!(started.events.contains(&Event::TurnStartConfirmed));
        }
        let mut loaded = adapter
            .receive(state_reply(&switched.writes[0], "new"))
            .unwrap();
        if turn_in_new_session {
            assert!(loaded.writes.is_empty());
            assert!(adapter.activity.is_busy());
            let ended = adapter
                .receive(json!({"type":"agent_end","isTerminal":true}))
                .unwrap();
            assert!(ended.events.contains(&Event::TurnSettled));
            let request = ended
                .writes
                .iter()
                .find(|frame| frame["type"] == "get_state")
                .unwrap();
            loaded = adapter.receive(state_reply(request, "new")).unwrap();
        }
        assert_eq!(loaded.writes.len(), 1);
        assert_eq!(loaded.writes[0]["type"], "get_messages_page");
        assert!(!adapter.activity.is_busy());
        let history = adapter
            .receive(page_reply(&loaded.writes[0], "New history", None))
            .unwrap();
        assert!(history.events.contains(&Event::Ready(true)));
    }
}

#[test]
fn a_turn_found_in_a_switched_session_can_be_stopped_before_its_history_loads() {
    let mut adapter = Omp {
        started: true,
        ready: true,
        session_id: Some("old".into()),
        ..Omp::default()
    };
    let request = adapter.request("get_state");
    let mut running = state_reply(&request, "new");
    running["data"]["isStreaming"] = true.into();
    let switched = adapter.receive(running).unwrap();
    assert!(switched.events.contains(&Event::Ready(false)));
    assert!(adapter.activity.turn_is_busy());

    let stop = adapter.interrupt_by_reader().unwrap();
    assert_eq!(stop.writes.len(), 1);
    assert_eq!(stop.writes[0]["type"], "abort");
    // Only Stop goes ahead of the history.
    assert!(adapter.command(Command::Compact).is_err());

    adapter.receive(abort_reply(&stop.writes[0])).unwrap();
    let ended = adapter
        .receive(json!({"type":"agent_end","isTerminal":true}))
        .unwrap();
    assert!(!adapter.activity.turn_is_busy());
    let loading = adapter
        .receive(state_reply(&write(&ended, "get_state"), "new"))
        .unwrap();
    write(&loading, "get_messages_page");
}

#[test]
fn intermediate_agent_end_does_not_announce_or_settle_the_run() {
    let mut adapter = Omp::default();
    adapter.receive(json!({"type":"agent_start"})).unwrap();
    adapter.receive(json!({"type":"message_end","message":{"role":"assistant","stopReason":"stop","content":[]}})).unwrap();
    let intermediate = adapter
        .receive(json!({"type":"agent_end","isTerminal":false}))
        .unwrap();
    assert!(
        !intermediate
            .events
            .iter()
            .any(|event| matches!(event, Event::TurnFinished { .. } | Event::TurnSettled))
    );
    assert!(adapter.activity.is_busy());
    let terminal = adapter
        .receive(json!({"type":"agent_end","isTerminal":true}))
        .unwrap();
    assert!(terminal.events.iter().any(|event| matches!(
        event,
        Event::TurnFinished {
            outcome: crate::notifications::Kind::Succeeded,
            ..
        }
    )));
    assert!(
        terminal
            .events
            .iter()
            .any(|event| matches!(event, Event::TurnSettled))
    );
}

#[test]
fn an_omp_resume_requires_a_new_reply_to_prove_the_parent_outcome() {
    for yielded in [None, Some(true)] {
        let mut adapter = Omp::default();
        let start = json!({"type":"agent_start"});
        adapter.receive(start.clone()).unwrap();
        adapter
            .receive(json!({"type":"message_end","message":{
                "role":"assistant","stopReason":"stop","content":[]
            }}))
            .unwrap();
        let mut pause = json!({"type":"agent_end","isTerminal":false});
        if let Some(yielded) = yielded {
            pause["yielded"] = yielded.into();
        }
        adapter.receive(pause).unwrap();
        let resumed = adapter.receive(start).unwrap();
        assert!(adapter.activity.is_busy());
        assert!(!resumed.events.contains(&Event::TurnStarted));
        assert!(!resumed.events.contains(&Event::TurnStartConfirmed));
        let terminal = adapter.receive(json!({"type":"agent_end"})).unwrap();
        assert!(terminal.events.contains(&Event::TurnSettled));
        assert!(
            !terminal
                .events
                .iter()
                .any(|event| matches!(event, Event::TurnFinished { .. }))
        );
    }
}

/// oh-my-pi lists a skill as the command `skill:name`, which it runs from
/// anywhere in a message, and loads only the first a message names.
#[test]
fn skills_are_listed_apart_from_commands_and_load_first_only() {
    let events = commands(&json!({"commands":[
        {"name":"compact","description":"Compact","source":"builtin"},
        {"name":"skill:review","description":"Review","source":"skill"},
        {"name":"skill:odd","description":"Not a skill","source":"prompt"},
    ]}));
    assert!(matches!(&events[0], Event::Commands(commands)
        if commands.iter().map(|c| c.name.as_str()).eq(["compact", "skill:odd"])));
    assert!(matches!(&events[1], Event::Skills(skills)
        if skills.len() == 1 && skills[0].name == "review" && skills[0].invocation == "/skill:review"));
}

#[test]
fn usage_refresh_keeps_context_and_cumulative_totals_together() {
    let mut adapter = Omp::default();
    adapter.receive(json!({"type":"response","command":"get_session_stats","success":true,"data":{"tokens":{"input":100,"output":17},"cost":0.01}})).unwrap();
    let request = adapter.request("get_state");
    let step = adapter.receive(json!({"type":"response","id":request["id"],"command":"get_state","success":true,"data":{"sessionId":"session","contextUsage":{"tokens":400,"contextWindow":1000}}})).unwrap();
    assert!(
        step.events
            .iter()
            .any(|event| matches!(event, Event::Usage(usage)
        if usage.input_tokens == 100 && usage.output_tokens == 17 && usage.context_tokens == 400))
    );
    let step = adapter.receive(json!({"type":"response","command":"get_session_stats","success":true,"data":{"tokens":{"input":120,"output":23},"cost":0.02}})).unwrap();
    assert!(step.events.iter().any(|event| matches!(event, Event::Usage(usage)
        if usage.output_tokens == 23 && usage.context_tokens == 400 && usage.context_limit == 1000)));
}

/// The heading the surface draws over a conversation is the conversation's
/// own name. A reader saw `irc` there, because the harness had labelled
/// the session with the kind of event it was carrying.
#[test]
fn a_session_label_that_is_an_event_kind_is_not_a_heading() {
    let titled = |name: Value| {
        let mut adapter = Omp::default();
        let request = adapter.request("get_state");
        let step = adapter
            .receive(
                json!({"type":"response","id":request["id"],"command":"get_state","success":true,
                "data":{"sessionId":"session","sessionName":name}}),
            )
            .unwrap();
        step.events.iter().find_map(|event| match event {
            Event::Session { title, .. } => Some(title.clone()),
            _ => None,
        })
    };

    for label in ["irc", "system_notice", "#general", "notify:3", ""] {
        assert_eq!(
            titled(json!(label)),
            Some(None),
            "{label:?} is an internal label, not the name of a conversation"
        );
    }
    assert_eq!(
        titled(json!("Rework the status line")),
        Some(Some("Rework the status line".into())),
        "a conversation the reader named keeps its heading"
    );
    assert_eq!(titled(Value::Null), Some(None));
}

#[test]
fn a_completed_turn_refreshes_the_provider_session_name() {
    let mut adapter = Omp::default();
    let state = |request: &Value, name: &str| {
        json!({"type":"response", "id":request["id"], "command":"get_state", "success":true,
            "data":{"sessionId":"session", "sessionName":name}})
    };
    let title = |title: &str| Event::Session {
        id: "session".into(),
        title: Some(title.into()),
    };
    let request = adapter.request("get_state");
    let initial = adapter
        .receive(state(&request, "Original session name"))
        .unwrap();
    assert!(initial.events.contains(&title("Original session name")));

    let ended = adapter
        .receive(json!({"type":"agent_end", "isTerminal":true}))
        .unwrap();
    let request = ended
        .writes
        .iter()
        .find(|frame| frame["type"] == "get_state")
        .unwrap();
    let refreshed = adapter.receive(state(request, "Renamed session")).unwrap();
    assert!(refreshed.events.contains(&title("Renamed session")));
}

/// Compaction's only visible effect is the context figure, so the reply
/// to one has to ask for the session's state again. The surface draws
/// that figure as a ring beside the composer's compact control, and a
/// control whose effect never arrives reads as a control that does
/// nothing.
#[test]
fn a_compaction_reply_asks_for_the_session_state_again() {
    let mut adapter = Omp {
        ready: true,
        ..Omp::default()
    };
    let requested = adapter.command(Command::Compact).unwrap();
    assert_eq!(requested.writes[0]["type"], "compact");
    assert!(adapter.compaction_pending());
    assert!(
        !adapter.compacting(),
        "submission does not confirm compaction"
    );
    let stale = adapter
        .receive(json!({
            "type":"response","id":"another","command":"compact","success":true,
        }))
        .unwrap();
    assert!(stale.writes.is_empty());
    assert!(adapter.compaction_pending());
    let step = adapter
        .receive(json!({"type":"response","id":requested.writes[0]["id"],"command":"compact","success":true,"data":{}}))
        .unwrap();
    assert!(!adapter.compaction_pending());
    assert!(step.compaction.is_none());
    let kinds = step
        .writes
        .iter()
        .map(|frame| frame["type"].as_str().unwrap_or_default().to_owned())
        .collect::<Vec<_>>();
    for expected in ["get_state", "get_session_stats"] {
        assert!(
            kinds.contains(&expected.to_owned()),
            "the compacted session's {expected} is never asked for: {kinds:?}"
        );
    }
    let state = step
        .writes
        .iter()
        .find(|frame| frame["type"] == "get_state")
        .unwrap();
    let refreshed = adapter
        .receive(json!({
            "type":"response","id":state["id"],"command":"get_state","success":true,
            "data":{"sessionId":"session","isStreaming":false,"isCompacting":false}
        }))
        .unwrap();
    assert!(
        refreshed
            .writes
            .iter()
            .all(|frame| frame["type"] != "get_messages_page")
    );
}

#[test]
fn tracked_compaction_settles_only_on_its_matching_omp_reply() {
    let mut adapter = Omp {
        ready: true,
        ..Omp::default()
    };
    for (success, expected) in [
        (json!(true), CompactionOutcome::Completed),
        (
            json!(false),
            CompactionOutcome::Failed("Conversation is already compacted".into()),
        ),
        (
            Value::Null,
            CompactionOutcome::Unconfirmed(
                "OMP did not report whether compaction succeeded".into(),
            ),
        ),
    ] {
        let request = adapter.tracked_compaction().unwrap();
        assert!(request.compaction.is_none());
        let id = request.writes[0]["id"].as_str().unwrap();
        let reply = |id: &str| {
            json!({
                "type": "response", "id": id, "command": "compact",
                "success": success, "error": "Conversation is already compacted",
            })
        };

        let stale = adapter.receive(reply("previous-request")).unwrap();
        assert!(stale.compaction.is_none());
        assert!(stale.writes.is_empty());
        assert!(adapter.compaction_pending());

        let settled = adapter.receive(reply(id)).unwrap();
        assert_eq!(settled.compaction, Some(expected));
        assert!(!adapter.compaction_pending());
        assert!(adapter.receive(reply(id)).unwrap().compaction.is_none());
    }
}

/// OMP answers every `compact` request by its ID, so a conversation
/// switch while one runs leaves it to that reply rather than wedging it.
#[test]
fn a_compaction_outlasting_a_conversation_switch_settles_on_its_reply() {
    let mut adapter = Omp {
        ready: true,
        session_id: Some("old".into()),
        ..Omp::default()
    };
    let request = adapter.tracked_compaction().unwrap();
    let id = request.writes[0]["id"].as_str().unwrap().to_owned();
    let state = adapter.request("get_state");
    let switched = adapter.receive(state_reply(&state, "new")).unwrap();
    assert!(matches!(&switched.events[0], Event::Reset { .. }));
    assert!(adapter.compaction_pending());
    let settled = adapter
        .receive(json!({"type":"response","id":id,"command":"compact","success":true}))
        .unwrap();
    assert_eq!(settled.compaction, Some(CompactionOutcome::Completed));
    assert!(!adapter.compaction_pending());
}

#[test]
fn exact_resume_refuses_a_different_conversation() {
    let mut adapter = Omp {
        expected_session: Some("expected".into()),
        ..Default::default()
    };
    let request = adapter.request("get_state");
    assert!(adapter.receive(json!({"type":"response","id":request["id"],"command":"get_state","success":true,"data":{"sessionId":"other"}})).is_err());
    assert!(!adapter.ready);
}

#[test]
fn notification_questions_preserve_omp_messages_without_prefill_values() {
    for method in ["select", "input", "editor", "confirm"] {
        let question = |message: &str, prefill: &str| {
            json!({
                "type":"extension_ui_request", "id":"migration", "method":method,
                "title":"Migration strategy", "message":message,
                "placeholder":"Choose a strategy", "prefill":prefill,
                "options":["Keep", "Replace"]
            })
        };
        let receipts = crate::chat::runtime::notification_frames_for_test(
            Box::new(Omp {
                ready: true,
                ..Default::default()
            }),
            vec![
                question(
                    "Which migration strategy should be used?",
                    "PRIVATE_PREFILL",
                ),
                question("Updated question: keep config_file.rs?", "PRIVATE_PREFILL"),
                question(
                    "Updated question: keep config_file.rs?",
                    "EDITED_PRIVATE_PREFILL",
                ),
            ],
            false,
        );
        assert_eq!(
            receipts.len(),
            2,
            "prefill changes must not notify: {method}"
        );
        for (index, expected) in [
            "Which migration strategy should be used?",
            "Updated question: keep config_file.rs?",
        ]
        .into_iter()
        .enumerate()
        {
            let (evidence, content) = &receipts[index];
            assert_eq!(evidence.kind, crate::notifications::Kind::Waiting);
            assert_eq!(
                content.request,
                Some(crate::notifications::RequestType::Question)
            );
            assert!(
                content.preview.starts_with(expected),
                "{method}: {}",
                content.preview
            );
            assert!(!content.preview.contains("PRIVATE_PREFILL"));
        }
        assert_ne!(receipts[0].0.key, receipts[1].0.key);
    }
}

#[test]
fn extension_questions_include_fieldless_confirmation_without_tool_approval() {
    let mut adapter = Omp {
        ready: true,
        ..Default::default()
    };
    for method in ["select", "input", "editor", "confirm"] {
        let requested = adapter.receive(json!({"type":"extension_ui_request","id":method,"method":method,"title":"Question","message":"Continue?","options":["One","Two"]})).unwrap();
        assert!(
            matches!(&requested.events[0], Event::Request(request) if request.kind == crate::chat::RequestKind::Question && request.fields.is_empty() == (method == "confirm"))
        );
        let response = adapter
            .command(Command::Answer {
                request_id: method.into(),
                action: "submit".into(),
                answers: vec![Answer {
                    field: "value".into(),
                    values: vec!["One".into()],
                }],
            })
            .unwrap();
        let expected = if method == "confirm" {
            json!({"type":"extension_ui_response","id":method,"confirmed":true})
        } else {
            json!({"type":"extension_ui_response","id":method,"value":"One"})
        };
        assert_eq!(response.writes, vec![expected]);
    }
}

#[test]
fn cancelled_interaction_cannot_be_answered_or_approved_late() {
    let mut adapter = Omp {
        ready: true,
        ..Default::default()
    };
    let request = adapter.receive(json!({"type":"extension_ui_request","id":"permission","method":"confirm","title":"Allow write?","message":"src/main.rs"})).unwrap();
    assert!(request.writes.is_empty());
    assert!(
        matches!(&request.events[0], Event::Request(request) if request.actions.iter().any(|choice|choice.id=="cancel"))
    );
    assert_eq!(adapter.answer_lasts("permission", "submit"), Some(false));
    assert_eq!(adapter.answer_lasts("permission", "another-action"), None);
    adapter.receive(json!({"type":"extension_ui_request","id":"cancel-notice","method":"cancel","targetId":"permission"})).unwrap();
    assert_eq!(adapter.answer_lasts("permission", "submit"), None);
    assert!(
        adapter
            .command(Command::Answer {
                request_id: "permission".into(),
                action: "submit".into(),
                answers: Vec::new()
            })
            .is_err()
    );
}

#[test]
fn paired_live_and_saved_history_preserves_command_and_answer_through_store() {
    use crate::chat::runtime::history_test::HistoryHarness;

    let user = json!({"role":"user","timestamp":1,"content":"Print hello"});
    let call = json!({"role":"assistant","timestamp":2,"content":[{
        "type":"toolCall","id":"paired-command","name":"bash",
        "arguments":{"command":"printf hello"}}]});
    let result = json!({"role":"toolResult","timestamp":3,
        "toolCallId":"paired-command","toolName":"bash","isError":false,
        "content":[{"type":"text","text":"hello"}],"details":{"exitCode":0}});
    let answer = json!({"role":"assistant","timestamp":4,"stopReason":"stop",
        "content":[{"type":"text","text":"Hello"}]});
    let mut live_adapter = Omp::default();
    let mut live = HistoryHarness::default();
    for frame in [
        json!({"type":"message_start","message":user.clone()}),
        json!({"type":"agent_start"}),
        json!({"type":"tool_execution_start","toolCallId":"paired-command",
            "toolName":"bash","args":{"command":"printf hello"}}),
        json!({"type":"tool_execution_end","toolCallId":"paired-command",
            "toolName":"bash","isError":false,"result":{
                "content":[{"type":"text","text":"hello"}],"details":{"exitCode":0}}}),
        json!({"type":"message_update","message":{"role":"assistant","timestamp":4},
            "assistantMessageEvent":{"type":"text_delta","contentIndex":0,"delta":"Hel"}}),
        json!({"type":"message_update","message":{"role":"assistant","timestamp":4},
            "assistantMessageEvent":{"type":"text_delta","contentIndex":0,"delta":"lo"}}),
        json!({"type":"message_end","message":answer.clone()}),
        json!({"type":"agent_end","isTerminal":true,"messages":[answer.clone()]}),
    ] {
        live.apply(live_adapter.receive(frame).unwrap().events);
    }

    let mut saved_adapter = Omp::default();
    let page = saved_adapter.history_page(None);
    let mut saved = HistoryHarness::default();
    saved.apply(
        saved_adapter
            .receive(json!({"type":"response","id":page["id"],
                "command":"get_messages_page","success":true,"data":{
                    "messages":[user,call,result,answer],"nextCursor":null,"totalMessages":4}}))
            .unwrap()
            .events,
    );

    // Saved calls and results are separate messages, but restore the same
    // command row; reading them must not announce a fresh completion.
    assert!(matches!(
        live.completions.as_slice(),
        [Event::TurnFinished {
            outcome: crate::notifications::Kind::Succeeded,
            ..
        }]
    ));
    live.assert_matches(&mut saved);
    assert_eq!(live.snapshot.items.len(), 3);
    assert_eq!(live.snapshot.items[0].id, "user:1:0");
    assert_eq!(live.snapshot.items[0].role, Role::User);
    assert!(
        matches!(&live.snapshot.items[0].content, ItemContent::Text {
        text, thinking: false, phase: Phase::Final,
    } if text == "Print hello")
    );
    assert_eq!(live.snapshot.items[1].id, "tool:paired-command");
    assert_eq!(live.snapshot.items[1].role, Role::Assistant);
    assert!(
        matches!(&live.snapshot.items[1].content, ItemContent::Command {
        command, action: CommandAction::Run, status: ToolStatus::Succeeded,
        output, exit_code: Some(0), ..
    } if command == "printf hello" && output == "hello")
    );
    assert_eq!(live.snapshot.items[2].id, "assistant:4:0");
    assert_eq!(live.snapshot.items[2].role, Role::Assistant);
    assert!(
        matches!(&live.snapshot.items[2].content, ItemContent::Text {
        text, thinking: false, phase: Phase::Final,
    } if text == "Hello")
    );
}

#[test]
fn same_timestamp_messages_survive_live_and_paged_reopen() {
    use crate::chat::runtime::history_test::HistoryHarness;

    let first = json!({"role":"user","timestamp":123,"content":"First queued prompt"});
    let second = json!({"role":"user","timestamp":123,"content":"Second queued prompt"});
    let third = json!({"role":"user","timestamp":123,"content":"Second queued prompt"});
    let intervening = json!({"role":"assistant","timestamp":124,"content":"Intervening reply"});
    let mut live_adapter = Omp::default();
    let mut live = HistoryHarness::default();
    for message in [&first, &intervening, &second, &third] {
        for kind in ["message_start", "message_end"] {
            live.apply_step(
                live_adapter
                    .receive(json!({"type":kind,"message":message}))
                    .unwrap(),
            );
        }
    }
    let items = live.items();
    let prompts: Vec<_> = items
        .iter()
        .filter_map(|item| match &item.content {
            ItemContent::Text { text, .. } if item.role == Role::User => Some(text.as_str()),
            _ => None,
        })
        .collect();
    assert_eq!(
        prompts,
        [
            "First queued prompt",
            "Second queued prompt",
            "Second queued prompt"
        ]
    );

    let mut reopened = Omp::default();
    let mut saved = HistoryHarness::default();
    let first_page = reopened.history_page(None);
    let page = |request: &Value, messages: Value, cursor: Option<&str>| {
        json!({"type":"response","id":request["id"],"command":"get_messages_page",
            "success":true,"data":{"messages":messages,"nextCursor":cursor,"totalMessages":4}})
    };
    let step = reopened
        .receive(page(&first_page, json!([first, intervening]), Some("next")))
        .unwrap();
    let next = step.writes[0].clone();
    saved.apply_step(step);
    saved.apply_step(
        reopened
            .receive(page(&next, json!([second, third]), None))
            .unwrap(),
    );
    live.assert_matches(&mut saved);

    // A resumed turn can emit another message at that same timestamp.
    saved.apply_step(
        reopened
            .receive(json!({"type":"message_end","message":{
                "role":"user","timestamp":123,"content":"Queued after reopening"
            }}))
            .unwrap(),
    );
    assert_eq!(saved.items().len(), 5);
}

#[test]
fn same_timestamp_assistant_messages_stream_in_their_own_rows() {
    use crate::chat::runtime::history_test::HistoryHarness;

    let mut adapter = Omp::default();
    let mut live = HistoryHarness::default();
    for (index, prefix) in ["First", "Second"].into_iter().enumerate() {
        let message = json!({"role":"assistant","timestamp":123});
        let apply = |adapter: &mut Omp, live: &mut HistoryHarness, frame: Value| {
            live.apply_step(adapter.receive(frame).unwrap());
        };
        apply(
            &mut adapter,
            &mut live,
            json!({"type":"message_start","message":message}),
        );
        for delta in [prefix, " reply"] {
            apply(
                &mut adapter,
                &mut live,
                json!({
                    "type":"message_update","message":message,
                    "assistantMessageEvent":{"type":"text_delta","contentIndex":0,"delta":delta}
                }),
            );
        }
        let partial = live.items();
        assert_eq!(partial.len(), index + 1);
        let text = format!("{prefix} reply");
        assert!(
            matches!(&partial[index].content, ItemContent::Text { text: body, .. } if body == &text)
        );
        apply(
            &mut adapter,
            &mut live,
            json!({"type":"message_end","message":{
                "role":"assistant","timestamp":123,"content":[{"type":"text","text":text}]
            }}),
        );
        let completed = live.items();
        assert_eq!(completed.len(), index + 1);
        assert_eq!(completed[index].id, partial[index].id);
        assert!(
            matches!(&completed[index].content, ItemContent::Text { text: body, .. } if body == &text)
        );
    }
}

#[test]
fn late_response_ids_and_live_rpc_ids_share_saved_occurrence_keys() {
    use crate::chat::runtime::history_test::HistoryHarness;

    let mut adapter = Omp::default();
    let mut live = HistoryHarness::default();
    let first = json!({"role":"assistant","timestamp":123,"provider":"anthropic",
        "responseId":"reply-one","content":[{"type":"text","text":"First reply"}]});
    let second = json!({"role":"assistant","timestamp":123,
        "content":[{"type":"text","text":"Second reply"}]});
    for frame in [
        json!({"type":"message_start","message":{"role":"assistant","timestamp":123,
            "provider":"anthropic","content":[]}}),
        json!({"type":"message_update","message":{"role":"assistant","timestamp":123},
            "assistantMessageEvent":{"type":"text_delta","contentIndex":0,"delta":"First reply"}}),
        json!({"type":"message_end","message":first}),
        json!({"type":"message_start","messageId":"reply-two","message":{"role":"assistant","timestamp":123}}),
        json!({"type":"message_end","messageId":"reply-two","message":second}),
    ] {
        live.apply_step(adapter.receive(frame).unwrap());
    }
    let live_items = live.items();
    assert_eq!(
        live_items
            .iter()
            .map(|item| item.id.as_str())
            .collect::<Vec<_>>(),
        ["assistant:123:0", "assistant:123:occurrence:2:0"]
    );

    let mut reopened = Omp::default();
    let request = reopened.history_page(None);
    let mut saved = HistoryHarness::default();
    saved.apply_step(
        reopened
            .receive(json!({"type":"response","id":request["id"],
        "command":"get_messages_page","success":true,
        "data":{"messages":[first,second],"nextCursor":null}}))
            .unwrap(),
    );
    live.assert_matches(&mut saved);
}

#[test]
fn streamed_and_completed_text_share_identity_and_commands_are_visible() {
    let mut adapter = Omp::default();
    let delta = adapter.receive(json!({"type":"message_update","message":{"role":"assistant","timestamp":123},"assistantMessageEvent":{"type":"text_delta","contentIndex":0,"delta":"hello"}})).unwrap();
    let end = adapter.receive(json!({"type":"message_end","message":{"role":"assistant","timestamp":123,"content":[{"type":"text","text":"hello"}]}})).unwrap();
    let Event::TextDelta { id, .. } = &delta.events[0] else {
        panic!("delta")
    };
    assert!(matches!(&end.events[0],Event::Item(item) if &item.id==id));
    let command = adapter
        .receive(json!({"type":"command_output","text":"Current model: example"}))
        .unwrap();
    assert!(
        matches!(&command.events[0],Event::Item(Item{content:ItemContent::Text{text,..},..}) if text=="Current model: example")
    );
}

#[test]
fn state_queue_contents_preserve_duplicates_and_older_providers_use_local_queueing() {
    for contents in [None, Some(json!(["next", "next", ""]))] {
        let mut adapter = Omp {
            ready: true,
            started: true,
            ..Omp::default()
        };
        let request = adapter.request("get_state");
        let mut data = json!({"sessionId":"session", "isStreaming":true});
        if let Some(contents) = &contents {
            data["queuedMessages"] = json!({"followUp":contents});
        }
        let response = adapter.receive(json!({"type":"response", "command":"get_state", "id":request["id"], "success":true,"data":data})).unwrap();
        assert!(response.events.iter().any(|event| matches!(
            event,
            Event::Capabilities(caps)
                if caps.queue
                    && caps.queue_remove
                    && caps.queue_start
                    && caps.queue_holds
                    && !caps.send_queued_now
        )));
        assert!(response.events.iter().any(|event| matches!(event, Event::Capabilities(caps) if !caps.stop_subagent && !caps.interrupt_stops_background)));
        if contents.is_some() {
            assert!(response.events.iter().any(|event| matches!(
                event,
                Event::QueueChanged(messages)
                    if messages.len() == 3
                        && messages[0].text == messages[1].text
                        && messages[2].text.is_empty()
                        && messages.iter().enumerate().all(|(index, message)| {
                            message.id == format!("omp-followup-{index}")
                                && !message.editable
                                && message.delivery == chat::QueueDelivery::WithAgent
                        })
            )));
        }
    }
}

#[test]
fn queue_ack_and_live_user_echo_refresh_authoritative_state() {
    let mut adapter = Omp {
        ready: true,
        started: true,
        ..Omp::default()
    };
    let ack = adapter
        .receive(json!({"type":"response","command":"follow_up","id":"queue-1","success":true}))
        .unwrap();
    assert_eq!(ack.writes[0]["type"], "get_state");
    let echo = adapter.receive(json!({"type":"message_start","message":{"role":"user","timestamp":123,"content":"next"}})).unwrap();
    assert_eq!(echo.writes[0]["type"], "get_state");
}

fn state_reply(request: &Value, id: &str) -> Value {
    json!({"type":"response","id":request["id"],"command":"get_state","success":true,"data":{"sessionId":id,"isStreaming":false,"isCompacting":false}})
}

fn abort_reply(request: &Value) -> Value {
    json!({"type":"response","id":request["id"],"command":"abort","success":true})
}

fn page_reply(request: &Value, message: &str, cursor: Option<&str>) -> Value {
    json!({"type":"response","id":request["id"],"command":"get_messages_page","success":true,"data":{"messages":[{"role":"user","timestamp":1,"content":message}],"nextCursor":cursor,"totalMessages":if cursor.is_some(){2}else{1}}})
}

fn page_failure(request: &Value, code: &str) -> Value {
    json!({"type":"response","id":request["id"],"command":"get_messages_page","success":false,"code":code,"error":"History unavailable"})
}

fn write(step: &Step, kind: &str) -> Value {
    step.writes
        .iter()
        .find(|frame| frame["type"] == kind)
        .unwrap_or_else(|| panic!("missing {kind} in {:?}", step.writes))
        .clone()
}

#[test]
fn history_recovery_loads_the_active_snapshot_before_enabling_commands() {
    use crate::chat::runtime::history_test::HistoryHarness;

    for branched in [false, true] {
        for published_prefix in [false, true] {
            for code in ["session_busy", "stale_cursor"] {
                let mut adapter = Omp::default();
                let mut stored = HistoryHarness::default();
                let hello = adapter.receive(json!({"type":"ready"})).unwrap();
                let refresh = adapter.receive(json!({"type":"response","id":hello.writes[0]["id"],"command":"negotiate_protocol","success":true})).unwrap();
                let state = write(&refresh, "get_state");
                let mut loaded = adapter.receive(state_reply(&state, "original")).unwrap();
                let mut page = write(&loaded, "get_messages_page");
                stored.apply_step(loaded);
                let session = if branched {
                    stored.apply_step(
                        adapter
                            .receive(page_reply(&page, "Original history", None))
                            .unwrap(),
                    );
                    let branch = adapter
                        .command(Command::Branch {
                            id: Some("entry".into()),
                        })
                        .unwrap();
                    let switched = adapter.receive(json!({"type":"response","id":branch.writes[0]["id"],"command":"branch","success":true,"data":{"text":"Selected prompt"}})).unwrap();
                    let state = write(&switched, "get_state");
                    stored.apply_step(switched);
                    loaded = adapter.receive(state_reply(&state, "branched")).unwrap();
                    page = write(&loaded, "get_messages_page");
                    stored.apply_step(loaded);
                    "branched"
                } else {
                    "original"
                };
                if published_prefix {
                    let partial = adapter
                        .receive(page_reply(&page, "Earlier page", Some("next")))
                        .unwrap();
                    page = write(&partial, "get_messages_page");
                    stored.apply_step(partial);
                    assert_eq!(stored.items().len(), 1);
                }

                let refused = adapter.receive(page_failure(&page, code)).unwrap();
                assert!(
                    refused.events.is_empty(),
                    "branched={branched} published_prefix={published_prefix} code={code}"
                );
                assert!(adapter.command(Command::ListBranches).is_err());
                assert_eq!(adapter.initialization_pending(), !branched);
                let probe = if code == "session_busy" {
                    assert!(refused.writes.is_empty());
                    let at = adapter.metadata_wake().unwrap().at;
                    assert!(
                        adapter
                            .history_wake(at - Duration::from_millis(1))
                            .is_none()
                    );
                    let first_probe = adapter.history_wake(at).unwrap();
                    let mut still_busy = state_reply(&first_probe.writes[0], session);
                    still_busy["data"]["isCompacting"] = true.into();
                    let waiting = adapter.receive(still_busy).unwrap();
                    assert!(waiting.writes.is_empty());
                    assert!(!stored.ready);
                    let at = adapter.metadata_wake().unwrap().at;
                    write(&adapter.history_wake(at).unwrap(), "get_state")
                } else {
                    write(&refused, "get_state")
                };
                let resumed = adapter.receive(state_reply(&probe, session)).unwrap();
                let retry = write(&resumed, "get_messages_page");
                let kept_prefix = published_prefix && code == "session_busy";
                assert_eq!(retry["cursor"].as_str(), kept_prefix.then_some("next"));
                stored.apply_step(resumed);
                assert_eq!(stored.items().len(), usize::from(kept_prefix));

                // Even a duplicate error for the abandoned request must
                // leave the replacement page and its deadline intact.
                let late = adapter
                    .receive(page_failure(&page, "stale_cursor"))
                    .unwrap();
                assert!(late.events.is_empty() && late.writes.is_empty());
                let mut completed = page_reply(&retry, "Current history", None);
                completed["data"]["messages"][0]["timestamp"] = 2.into();
                stored.apply_step(adapter.receive(completed).unwrap());

                let texts = stored
                    .items()
                    .into_iter()
                    .map(|item| match item.content {
                        ItemContent::Text { text, .. } => text,
                        other => panic!("unexpected item: {other:?}"),
                    })
                    .collect::<Vec<_>>();
                assert_eq!(
                    texts,
                    if kept_prefix {
                        vec!["Earlier page", "Current history"]
                    } else {
                        vec!["Current history"]
                    }
                );
                assert_eq!(stored.session_id.as_deref(), Some(session));
                if branched {
                    assert_eq!(stored.composer.as_deref(), Some("Selected prompt"));
                }
                assert!(stored.ready);
                assert!(!adapter.initialization_pending());
                assert!(adapter.metadata_wake().is_none());
                assert_eq!(
                    write(
                        &adapter
                            .command(Command::Prompt {
                                text: "Continue the conversation".into(),
                                attachments: Vec::new(),
                                mode: PromptMode::Send,
                            })
                            .unwrap(),
                        "prompt"
                    )["message"],
                    "Continue the conversation"
                );
            }
        }
    }
}

#[test]
fn history_recovery_timeout_closes_first_attach_and_allows_refresh_after_branch() {
    for started in [false, true] {
        let mut adapter = Omp {
            started,
            session_id: Some("current".into()),
            ..Default::default()
        };
        let page = adapter.history_page(None);
        adapter
            .receive(page_failure(&page, "session_busy"))
            .unwrap();
        let at = adapter.metadata_wake().unwrap().at;
        let probe = write(&adapter.history_wake(at).unwrap(), "get_state");
        let deadline = adapter.metadata_wake().unwrap().at;
        let timeout = adapter.history_wake(deadline).unwrap();
        assert!(adapter.metadata_wake().is_none());
        assert!(timeout.writes.is_empty());
        if started {
            assert!(matches!(&timeout.events[..], [Event::HistoryError(_)]));
            let late = adapter.receive(state_reply(&probe, "current")).unwrap();
            assert!(late.writes.is_empty());
            let refresh = adapter.command(Command::Refresh).unwrap();
            let state = write(&refresh, "get_state");
            let resumed = adapter.receive(state_reply(&state, "current")).unwrap();
            let page = write(&resumed, "get_messages_page");
            let loaded = adapter
                .receive(page_reply(&page, "Restored", None))
                .unwrap();
            assert!(loaded.events.contains(&Event::HistoryRecovered));
            assert!(loaded.events.contains(&Event::Ready(true)));
        } else {
            assert!(matches!(
                &timeout.events[..],
                [Event::Error { fatal: true, .. }]
            ));
            assert!(adapter.command(Command::Refresh).is_err());
        }
    }
}

#[test]
fn history_restart_keeps_the_active_sessions_extension_request() {
    use crate::chat::runtime::history_test::HistoryHarness;

    let mut adapter = Omp {
        session_id: Some("branch".into()),
        started: true,
        ..Default::default()
    };
    let mut stored = HistoryHarness::default();
    let first = adapter.history_page(None);
    let partial = adapter
        .receive(page_reply(&first, "Obsolete", Some("next")))
        .unwrap();
    let page = write(&partial, "get_messages_page");
    stored.apply_step(partial);
    stored.apply_step(adapter.receive(json!({"type":"extension_ui_request","id":"confirm","method":"confirm","title":"Continue?"})).unwrap());

    let stale = adapter
        .receive(page_failure(&page, "stale_cursor"))
        .unwrap();
    let state = write(&stale, "get_state");
    let restarted = adapter.receive(state_reply(&state, "branch")).unwrap();
    stored.apply_step(restarted);
    assert!(stored.items().is_empty());
    assert!(
        stored
            .requests
            .iter()
            .any(|request| request.id == "confirm")
    );
    let answer = adapter
        .command(Command::Answer {
            request_id: "confirm".into(),
            action: "submit".into(),
            answers: Vec::new(),
        })
        .unwrap();
    assert_eq!(
        answer.writes,
        [json!({"type":"extension_ui_response","id":"confirm","confirmed":true})]
    );
}

#[test]
fn empty_history_confirms_the_opening_only_after_valid_pages() {
    for (messages, expected) in [(json!([]), true), (Value::Null, false)] {
        let mut adapter = Omp::default();
        let first = adapter.history_page(None);
        let partial = adapter
            .receive(json!({
                "type":"response","id":first["id"],"command":"get_messages_page","success":true,
                "data":{"messages":messages,"nextCursor":"next"}
            }))
            .unwrap();
        assert!(!partial.events.contains(&Event::OpeningHistoryComplete));
        let finished = adapter
            .receive(json!({
                "type":"response","id":partial.writes[0]["id"],"command":"get_messages_page","success":true,
                "data":{"messages":[]}
            }))
            .unwrap();
        assert_eq!(
            finished.events.contains(&Event::OpeningHistoryComplete),
            expected
        );
        assert!(
            !finished
                .events
                .iter()
                .any(|event| matches!(event, Event::OpeningTitle(_)))
        );
    }
}

#[test]
fn asynchronous_local_session_switch_reloads_history_and_rejects_old_pages() {
    let mut adapter = Omp {
        session_id: Some("old".into()),
        ..Default::default()
    };
    let initial = adapter.request("get_state");
    let initial = adapter.receive(state_reply(&initial, "old")).unwrap();
    let first_page = initial
        .writes
        .iter()
        .find(|request| request["type"] == "get_messages_page")
        .unwrap();
    let old = adapter
        .receive(page_reply(
            first_page,
            "Old conversation",
            Some("old-cursor"),
        ))
        .unwrap();
    let stale_page = &old.writes[0];
    assert_eq!(stale_page["cursor"], "old-cursor");
    adapter.receive(json!({"type":"extension_ui_request","id":"old-permission","method":"confirm","title":"Allow?"})).unwrap();
    let acknowledged = adapter
        .receive(json!({"type":"response","id":"slash","command":"prompt","success":true}))
        .unwrap();
    assert!(acknowledged.writes.is_empty());
    let completed = adapter
        .receive(json!({"type":"prompt_result","id":"slash","agentInvoked":false}))
        .unwrap();
    let state = completed
        .writes
        .iter()
        .find(|request| request["type"] == "get_state")
        .unwrap();
    let switched = adapter.receive(state_reply(state, "new")).unwrap();
    assert!(matches!(&switched.events[0], Event::Reset { .. }));
    assert!(
        switched
            .events
            .iter()
            .any(|event| matches!(event,Event::Session {id,..} if id=="new"))
    );
    assert_eq!(adapter.session_id.as_deref(), Some("new"));
    let page = switched
        .writes
        .iter()
        .find(|request| request["type"] == "get_messages_page")
        .unwrap();
    assert!(page.get("cursor").is_none());
    let stale = adapter
        .receive(page_reply(
            stale_page,
            "Stale conversation",
            Some("stale-next"),
        ))
        .unwrap();
    assert!(stale.events.is_empty());
    assert!(stale.writes.is_empty());
    let stale_failure = adapter
        .receive(page_failure(stale_page, "session_busy"))
        .unwrap();
    assert!(stale_failure.events.is_empty() && stale_failure.writes.is_empty());
    assert!(adapter.metadata_wake().is_none());
    assert!(!adapter.ready);
    let loaded = adapter
        .receive(page_reply(page, "New conversation", Some("new-cursor")))
        .unwrap();
    assert!(loaded.events.iter().any(|event|matches!(event,Event::Item(Item {content:ItemContent::Text {text,..},..}) if text=="New conversation")));
    assert!(!loaded.events.iter().any(|event| matches!(
        event,
        Event::OpeningTitle(_) | Event::OpeningHistoryComplete
    )));
    assert_eq!(loaded.writes[0]["cursor"], "new-cursor");
    let finished = adapter
        .receive(page_reply(&loaded.writes[0], "Second page", None))
        .unwrap();
    let naming_events = finished
        .events
        .iter()
        .filter(|event| {
            matches!(
                event,
                Event::OpeningTitle(_) | Event::OpeningHistoryComplete
            )
        })
        .collect::<Vec<_>>();
    assert_eq!(
        naming_events,
        [
            &Event::OpeningTitle(chat::OpeningTitle::Prompt("New conversation".into())),
            &Event::OpeningHistoryComplete,
        ]
    );
    assert!(
        finished
            .events
            .iter()
            .any(|event| matches!(event, Event::Status { busy: false, .. }))
    );
    assert!(adapter.ready);
    // A sender waits for this rather than for a refusal.
    assert!(finished.events.contains(&Event::Ready(true)));
    assert!(
        adapter
            .command(Command::Answer {
                request_id: "old-permission".into(),
                action: "submit".into(),
                answers: Vec::new()
            })
            .is_err()
    );
}

#[test]
fn stale_state_reply_cannot_restore_old_cli_identity() {
    let mut adapter = Omp {
        ready: true,
        session_id: Some("old".into()),
        ..Default::default()
    };
    let previous = adapter.request("get_state");
    let completion = adapter
        .receive(json!({"type":"prompt_result","id":"slash","agentInvoked":false}))
        .unwrap();
    let current = completion
        .writes
        .iter()
        .find(|request| request["type"] == "get_state")
        .unwrap();
    adapter.receive(state_reply(current, "new")).unwrap();
    let stale = adapter.receive(state_reply(&previous, "old")).unwrap();
    assert!(stale.events.is_empty());
    assert!(stale.writes.is_empty());
    assert_eq!(adapter.session_id.as_deref(), Some("new"));
}

#[test]
fn local_command_preserves_same_session_history_and_pending_permission() {
    let mut adapter = Omp {
        ready: true,
        session_id: Some("same".into()),
        ..Default::default()
    };
    adapter.receive(json!({"type":"extension_ui_request","id":"permission","method":"confirm","title":"Allow?"})).unwrap();
    let completion = adapter
        .receive(json!({"type":"prompt_result","id":"slash","agentInvoked":false}))
        .unwrap();
    let state = completion
        .writes
        .iter()
        .find(|request| request["type"] == "get_state")
        .unwrap();
    let unchanged = adapter.receive(state_reply(state, "same")).unwrap();
    assert!(
        !unchanged
            .events
            .iter()
            .any(|event| matches!(event, Event::Reset { .. }))
    );
    assert!(
        !unchanged
            .writes
            .iter()
            .any(|request| request["type"] == "get_messages_page")
    );
    let answer = adapter
        .command(Command::Answer {
            request_id: "permission".into(),
            action: "submit".into(),
            answers: Vec::new(),
        })
        .unwrap();
    assert_eq!(
        answer.writes,
        vec![json!({"type":"extension_ui_response","id":"permission","confirmed":true})]
    );
    let slash = adapter
        .command(Command::Slash {
            command: "/check".into(),
        })
        .unwrap();
    let failure = adapter.receive(json!({"type":"response","id":slash.writes[0]["id"],"command":"prompt","success":false,"error":"Extension failed"})).unwrap();
    assert!(
        matches!(&failure.events[0],Event::Error {message,fatal:false} if message=="Extension failed")
    );
    assert!(failure.events.contains(&Event::Status {
        busy: false,
        detail: "Ready".into()
    }));
}

/// A reply the conversation needs before it takes commands that fails
/// ends it, since it could never be ready; once ready, the same failure
/// is only reported.
#[test]
fn a_failed_start_ends_the_conversation() {
    // Once started, a conversation loading another session is not ready
    // but is still not ended.
    for started in [false, true] {
        let mut adapter = Omp {
            started,
            ..Default::default()
        };
        assert_eq!(adapter.initialization_pending(), !started);
        let state = adapter.request("get_state");
        let failure = adapter
            .receive(json!({"type":"response","id":state["id"],"command":"get_state","success":false,"error":"No session"}))
            .unwrap();
        assert!(
            matches!(&failure.events[0], Event::Error { message, fatal } if message == "No session" && *fatal != started),
            "{:?}",
            failure.events
        );
    }
}

#[test]
fn a_shell_tool_keeps_the_command_it_ran_once_only_its_result_is_left() {
    let mut adapter = Omp::default();
    let started = adapter.receive(json!({"type":"tool_execution_start","toolCallId":"call","toolName":"bash","args":{"command":"cargo check","cwd":"/repo"},"intent":"Checking the crate"})).unwrap();
    assert!(matches!(&started.events[0],
        Event::Item(Item { content: ItemContent::Command { command, working_directory, action: CommandAction::Run, status: ToolStatus::Running, output, .. }, .. })
        if command == "cargo check" && working_directory == "/repo" && output.is_empty()));
    let finished = adapter.receive(json!({"type":"tool_execution_end","toolCallId":"call","toolName":"bash","isError":true,"result":{"content":[{"type":"text","text":"error[E0425]"}],"details":{"exitCode":101,"wallTimeMs":1520.5}}})).unwrap();
    let Event::Item(item) = &finished.events[0] else {
        panic!("item")
    };
    assert_eq!(item.id, "tool:call");
    assert!(matches!(&item.content,
        ItemContent::Command { label, command, working_directory, action: CommandAction::Run, status: ToolStatus::Failed, exit_code: Some(101), duration_ms: Some(1521), output }
        if label.is_empty() && command == "cargo check" && working_directory == "/repo" && output == "error[E0425]"));
    // The same completion arrives again as the tool-result message, which
    // must not degrade the step it already produced.
    let repeated = adapter.receive(json!({"type":"message_end","message":{"role":"toolResult","toolCallId":"call","toolName":"bash","content":[{"type":"text","text":"error[E0425]"}],"isError":true,"details":{"exitCode":101,"wallTimeMs":1520.5}}})).unwrap();
    assert!(matches!(&repeated.events[0],
        Event::Item(Item { content: ItemContent::Command { command, .. }, .. }) if command == "cargo check"));
}

#[test]
fn an_argument_free_update_cannot_erase_the_command_a_call_started_with() {
    let mut adapter = Omp::default();
    adapter.receive(json!({"type":"tool_execution_start","toolCallId":"call","toolName":"bash","args":{"command":"cargo check","cwd":"/repo"}})).unwrap();
    let progressed = adapter.receive(json!({"type":"tool_execution_update","toolCallId":"call","toolName":"bash","partialResult":{"content":[{"type":"text","text":"Checking cagents"}]}})).unwrap();
    assert!(matches!(&progressed.events[0],
        Event::Item(Item { content: ItemContent::Command { command, working_directory, status: ToolStatus::Running, output, .. }, .. })
        if command == "cargo check" && working_directory == "/repo" && output == "Checking cagents"));
    let finished = adapter.receive(json!({"type":"tool_execution_end","toolCallId":"call","toolName":"bash","result":{"content":[{"type":"text","text":"Finished"}],"details":{"exitCode":0}}})).unwrap();
    assert!(matches!(&finished.events[0],
        Event::Item(Item { content: ItemContent::Command { command, working_directory, status: ToolStatus::Succeeded, .. }, .. })
        if command == "cargo check" && working_directory == "/repo"));
}

/// A shell command's output is shown without the escapes it wrote for a
/// terminal, while it runs and when it ends; a file that was read is not
/// a terminal's output and is shown as it is.
#[test]
fn shell_output_loses_its_terminal_escapes_and_a_read_file_does_not() {
    let mut adapter = Omp::default();
    let output = |step: &Step| match &step.events[0] {
        Event::Item(Item {
            content: ItemContent::Command { output, .. },
            ..
        }) => output.clone(),
        other => panic!("{other:?}"),
    };
    adapter.receive(json!({"type":"tool_execution_start","toolCallId":"call","toolName":"bash","args":{"command":"cargo check","cwd":"/repo"}})).unwrap();
    let progressed = adapter.receive(json!({"type":"tool_execution_update","toolCallId":"call","toolName":"bash","partialResult":{"content":[{"type":"text","text":"\u{1b}[32m    Checking\u{1b}[0m a\n 1/2\r 2/2"}]}})).unwrap();
    assert_eq!(output(&progressed), "    Checking a\n 2/2");
    let finished = adapter.receive(json!({"type":"tool_execution_end","toolCallId":"call","toolName":"bash","result":{"content":[{"type":"text","text":"\u{1b}[1;31merror\u{1b}[0m: failed\n"}],"details":{"exitCode":101}}})).unwrap();
    assert_eq!(output(&finished), "error: failed\n");
    adapter.receive(json!({"type":"tool_execution_start","toolCallId":"read","toolName":"read","args":{"path":"palette.txt"}})).unwrap();
    let read = adapter.receive(json!({"type":"tool_execution_end","toolCallId":"read","toolName":"read","result":{"content":[{"type":"text","text":"red = \u{1b}[31m\n"}]}})).unwrap();
    assert_eq!(output(&read), "red = \u{1b}[31m\n");
}

#[test]
fn a_long_session_stops_carrying_the_commands_of_its_oldest_calls() {
    let mut adapter = Omp::default();
    for index in 0..=MAX_CALLS {
        adapter.receive(json!({"type":"tool_execution_start","toolCallId":format!("call-{index}"),"toolName":"bash","args":{"command":format!("echo {index}"),"cwd":"/repo"}})).unwrap();
    }
    let evicted = adapter.receive(json!({"type":"tool_execution_end","toolCallId":"call-0","toolName":"bash","result":{"content":[{"type":"text","text":"0"}],"details":{"exitCode":0}}})).unwrap();
    assert!(matches!(&evicted.events[0],
        Event::Item(Item { content: ItemContent::Tool { name, .. }, .. }) if name == "bash"));
    let newest = adapter.receive(json!({"type":"tool_execution_end","toolCallId":format!("call-{MAX_CALLS}"),"toolName":"bash","result":{"content":[{"type":"text","text":"done"}],"details":{"exitCode":0}}})).unwrap();
    assert!(matches!(&newest.events[0],
        Event::Item(Item { content: ItemContent::Command { command, .. }, .. })
        if command == &format!("echo {MAX_CALLS}")));
}

#[test]
fn a_moved_file_reports_the_path_it_came_from_rather_than_an_edit() {
    let adapter = Omp::default();
    let content = adapter.result(
        "call",
        "edit",
        "Renamed src/old.rs".into(),
        &json!({"path":"src/new.rs","sourcePath":"src/old.rs","op":"update","diff":"@@ -1 +1 @@\n-old\n+new"}),
        ToolStatus::Succeeded,
    );
    let ItemContent::Changes { changes, .. } = content else {
        panic!("changes")
    };
    assert_eq!(changes.len(), 1);
    assert_eq!(changes[0].path, "src/new.rs");
    assert_eq!(
        changes[0].kind,
        ChangeKind::Renamed {
            from: "src/old.rs".into()
        }
    );
    assert_eq!(changes[0].diff, "@@ -1 +1 @@\n-old\n+new");
}

/// An `omp` whose settings name `mode`, as `omp config get` reports
/// them, or none at all when `mode` is empty; its `OMP_PROFILE` names
/// the mode its profile's settings give.
fn omp_with_settings(directory: &std::path::Path, mode: &str) -> String {
    let omp = directory.join(format!("omp-{mode}"));
    let script = format!(
        "#!/bin/sh\n\
             [ \"$*\" = 'config get tools.approvalMode --json' ] || exit 2\n\
             [ -n '{mode}' ] || exit 1\n\
             printf '{{\"key\":\"tools.approvalMode\",\"value\":\"%s\"}}' \"${{OMP_PROFILE:-{mode}}}\"\n"
    );
    if !omp.exists() {
        crate::test_fixture::write_script(&omp, &script).unwrap();
    }
    omp.to_string_lossy().into_owned()
}

fn omp_launch(program: String, arguments: &[&str], session_id: Option<&str>) -> Launch {
    use crate::{agent::Provider, model::LaunchRecipe};
    Launch {
        provider: Provider::Omp,
        recipe: LaunchRecipe {
            unset_environment: ["OMP_PROFILE".to_owned()].into(),
            program,
            arguments: arguments.iter().map(|&argument| argument.into()).collect(),
            working_directory: "/".into(),
            environment: Default::default(),
        },
        session_id: session_id.map(str::to_owned),
        draft_model: None,
    }
}

/// A helper makes the adapter again from what the daemon prepared. By then the
/// settings may name another mode, or answer where they didn't before.
#[test]
fn a_helper_keeps_the_approval_mode_that_was_prepared() {
    use crate::chat::protocol::{Prepared, create_prepared};

    let directory = tempfile::tempdir().unwrap();
    let program = directory.path().join("omp");
    let settle_on = |mode: &str| {
        std::fs::rename(omp_with_settings(directory.path(), mode), &program).unwrap();
    };
    let made_again = |launch: &Launch, changed_to: &str| {
        let (spec, adapter) = create(launch).unwrap();
        let prepared = Prepared::of(launch, adapter.as_ref()).unwrap();
        settle_on(changed_to);
        let (made, mut adapter) = create_prepared(prepared).unwrap();
        let mode = adapter
            .initialize()
            .unwrap()
            .events
            .into_iter()
            .find_map(|event| match event {
                Event::PermissionMode(mode) => Some(mode),
                _ => None,
            })
            .flatten();
        assert_eq!(made.arguments, spec.arguments);
        mode
    };
    settle_on("write");
    let name = program.to_string_lossy().into_owned();
    let launch = omp_launch(name, &["--model", "fixture/model"], None);
    assert_eq!(made_again(&launch, "yolo").as_deref(), Some("write"));

    std::fs::remove_file(&program).unwrap();
    assert_eq!(made_again(&launch, "yolo"), None);
}

/// The exact launch a live installation persisted for a native OMP card:
/// a session directory, no other options, and a UUIDv7 conversation. The
/// rebuild has to carry that conversation into the resumed argv, because a
/// restore after a daemon restart has nothing else to put the card back on
/// the transcript it was showing. It names the approval mode its settings
/// give it, too.
#[test]
fn the_persisted_native_recipe_rebuilds_into_an_exact_resume() {
    const CONVERSATION: &str = "01a0ab66-21d6-7065-9fe5-95f302b669e1";
    let directory = tempfile::tempdir().unwrap();
    let launch = omp_launch(
        omp_with_settings(directory.path(), "write"),
        &["--session-dir", "/home/user/.omp/agent/sessions/native"],
        Some(CONVERSATION),
    );
    let (spec, _) = create(&launch).expect("the persisted native recipe is resumable");
    assert_eq!(
        spec.arguments,
        [
            "--session-dir",
            "/home/user/.omp/agent/sessions/native",
            "--approval-mode",
            "write",
            "--mode",
            "rpc-ui",
            "--resume",
            CONVERSATION,
        ]
    );
}

/// A native conversation works in the approval mode its command line
/// names, or else the one its settings give it when it starts, which it
/// then names for the session; so its ceiling is its own, and editing
/// the settings while it runs changes neither.
#[test]
fn a_native_session_confirms_the_approval_mode_it_holds() {
    let directory = tempfile::tempdir().unwrap();
    let confirmed = |settings: &str, arguments: &[&str]| {
        let program = omp_with_settings(directory.path(), settings);
        let (spec, mut adapter) = create(&omp_launch(program, arguments, None)).unwrap();
        let mode = adapter
            .initialize()
            .unwrap()
            .events
            .into_iter()
            .find_map(|event| match event {
                Event::PermissionMode(mode) => Some(mode),
                _ => None,
            })
            .flatten();
        (mode, spec.arguments)
    };
    let named = |settings: &str, arguments: &[&str]| confirmed(settings, arguments).0;
    assert_eq!(
        named("yolo", &["--approval-mode", "write"]).as_deref(),
        Some("write")
    );
    assert_eq!(
        named(
            "yolo",
            &["--approval-mode=yolo", "--approval-mode", "always-ask"]
        )
        .as_deref(),
        Some("always-ask")
    );
    // It approves every tool, whatever the mode says.
    assert_eq!(
        named(
            "always-ask",
            &["--approval-mode", "always-ask", "--auto-approve"]
        )
        .as_deref(),
        Some("yolo")
    );
    // A value that names no mode of Oh My Pi's confirms none.
    assert_eq!(named("yolo", &["--approval-mode", "--model"]), None);
    // Without one, the settings' mode is named for the session.
    let (mode, arguments) = confirmed("yolo", &["--model", "fixture/model"]);
    assert_eq!(mode.as_deref(), Some("yolo"));
    assert_eq!(
        arguments,
        [
            "--model",
            "fixture/model",
            "--approval-mode",
            "yolo",
            "--mode",
            "rpc-ui"
        ]
    );
    // A flag's value is not a flag.
    assert_eq!(
        named("always-ask", &["--append-system-prompt", "--auto-approve"]).as_deref(),
        Some("always-ask")
    );
    // The settings of the profile it names.
    assert_eq!(
        named("always-ask", &["--profile", "write"]).as_deref(),
        Some("write")
    );
    // Unreadable settings name nothing, and it confirms nothing.
    let (mode, arguments) = confirmed("", &[]);
    assert_eq!(mode, None);
    assert_eq!(arguments, ["--mode", "rpc-ui"]);
}

/// A steered message stays inside the running turn, while a queued message
/// is buffered by the adapter and begins its own turn after `agent_end`.
#[test]
fn omp_places_a_queued_message_it_takes_into_the_run_as_beginning_an_exchange() {
    let mut adapter = Omp {
        ready: true,
        session_id: Some("session".into()),
        ..Default::default()
    };
    let mut turn = crate::chat::turn_work::TurnWork::default();
    let mut placed = Vec::new();
    let mut feed = |step: Step| placed.extend(turn.place_step(&mut { step }));
    let user = |text: &str| json!({"role":"user","timestamp":1,"content":text});
    let said = |text: &str| {
        json!({"type":"message_update","message":{"role":"assistant","timestamp":2},
            "assistantMessageEvent":{"type":"text_delta","contentIndex":0,"delta":text}})
    };
    feed(
        adapter
            .receive(json!({"type":"message_start","message":user("begin")}))
            .unwrap(),
    );
    feed(adapter.receive(json!({"type":"agent_start"})).unwrap());
    feed(adapter.receive(said("Looking.")).unwrap());
    for (text, mode) in [
        ("correct it", PromptMode::Steer),
        ("then this", PromptMode::Queue),
    ] {
        feed(
            adapter
                .command(Command::Prompt {
                    text: text.into(),
                    attachments: Vec::new(),
                    mode,
                })
                .unwrap(),
        );
    }
    for kind in ["message_start", "message_end"] {
        feed(
            adapter
                .receive(json!({"type":kind,"message":user("correct it")}))
                .unwrap(),
        );
    }
    feed(adapter.receive(said("On it.")).unwrap());
    feed(
        adapter
            .receive(json!({"type":"message_end","message":{"role":"assistant","timestamp":3,"content":[],"stopReason":"stop"}}))
            .unwrap(),
    );
    feed(
        adapter
            .receive(json!({"type":"agent_end","isTerminal":true}))
            .unwrap(),
    );
    assert!(adapter.queued_turn_pending());
    let next = adapter.prepare_queued_turn().unwrap();
    assert_eq!(next.writes[0]["type"], "prompt");
    assert_eq!(next.writes[0]["message"], "then this");
    feed(next);
    feed(adapter.receive(json!({"type":"agent_start"})).unwrap());
    for kind in ["message_start", "message_end"] {
        feed(
            adapter
                .receive(json!({"type":kind,"message":user("then this")}))
                .unwrap(),
        );
    }
    feed(adapter.receive(said("On it.")).unwrap());
    assert_eq!(
        placed,
        [
            ("begin", false),
            ("correct it", true),
            ("correct it", true),
            ("then this", false),
            ("then this", false),
        ]
        .map(|(text, steered)| (text.to_owned(), steered))
    );
}

/// A follow-up that interrupts aborts a turn no run started: adapter-buffered
/// queued messages do not block stopping, while steers or external OMP
/// follow-ups do because OMP could start them by itself.
#[test]
fn omp_stops_the_turn_for_a_follow_up_unless_the_person_queued_a_message() {
    let mut adapter = Omp {
        ready: true,
        session_id: Some("session".into()),
        ..Omp::default()
    };
    assert!(adapter.interrupt_interactive_turn().is_err());
    adapter.receive(json!({"type":"agent_start"})).unwrap();
    adapter
        .command(Command::Prompt {
            text: "buffered here".into(),
            attachments: Vec::new(),
            mode: PromptMode::Queue,
        })
        .unwrap();
    let stop = adapter.interrupt_interactive_turn().unwrap();
    assert_eq!(stop.writes[0]["type"], "abort");
    // An external follow-up reported by OMP blocks stopping.
    observe_queue(&mut adapter, queues(&[], &["external follow-up"]));
    assert_eq!(
        adapter.interrupt_interactive_turn().unwrap_err(),
        crate::chat::protocol::PERSON_QUEUED
    );
    observe_queue(&mut adapter, queues(&[], &[]));
    // One they steered with could be taken back by it.
    hand(&mut adapter, "and this", PromptMode::Steer);
    assert_eq!(
        adapter.interrupt_interactive_turn().unwrap_err(),
        crate::chat::protocol::PERSON_QUEUED
    );
    adapter.steers.clear();
    let stop = adapter.interrupt_interactive_turn().unwrap();
    assert_eq!(stop.writes[0]["type"], "abort");
}

/// Buffered queued prompts dispatch strictly FIFO one per turn, and
/// `StartQueued` during a turn promotes a later entry to go first next.
#[test]
fn omp_dispatches_buffered_queue_fifo_and_start_queued_promotes_an_entry() {
    let mut adapter = working_adapter();
    for text in ["first", "second"] {
        let step = adapter
            .command(Command::Prompt {
                text: text.into(),
                attachments: Vec::new(),
                mode: PromptMode::Queue,
            })
            .unwrap();
        assert!(step.writes.is_empty());
        assert!(step.prompt_queued);
    }
    let second_id = adapter.queue[1].input.preview.id.clone();
    let promoted = adapter
        .command(Command::StartQueued { id: second_id })
        .unwrap();
    assert!(promoted.writes.is_empty());
    assert!(promoted.events.iter().any(|event| matches!(
        event,
        Event::QueueChanged(messages)
            if messages.iter().map(|m| m.text.as_str()).collect::<Vec<_>>() == ["second", "first"]
    )));
    adapter
        .receive(json!({"type":"message_end","message":{"role":"assistant","timestamp":2,"content":[],"stopReason":"stop"}}))
        .unwrap();
    adapter
        .receive(json!({"type":"agent_end","isTerminal":true}))
        .unwrap();
    assert!(adapter.queued_turn_pending());
    let next = adapter.prepare_queued_turn().unwrap();
    assert_eq!(next.writes.len(), 1);
    assert_eq!(next.writes[0]["type"], "prompt");
    assert_eq!(next.writes[0]["message"], "second");
    assert_eq!(adapter.queue.len(), 1);
    assert_eq!(adapter.queue[0].input.preview.text, "first");
}

const SAVED_SESSION: &str = "00000000-0000-4000-8000-000000000001";

/// Oh My Pi's session file in a folder laid out as its own, each entry
/// following the last one added.
struct SavedSession {
    directory: tempfile::TempDir,
    leaf: Option<String>,
    entries: usize,
    /// Where the launch keeps OMP's data, when it says.
    data: Option<std::path::PathBuf>,
}

impl SavedSession {
    fn new() -> Self {
        let session = Self {
            directory: tempfile::tempdir().unwrap(),
            leaf: None,
            entries: 0,
            data: None,
        };
        std::fs::create_dir_all(session.path().parent().unwrap()).unwrap();
        std::fs::create_dir(session.blobs()).unwrap();
        session.write(&json!({"type":"title","title":"Made up"}));
        session.write(&json!({"type":"session","id":SAVED_SESSION,"cwd":"/made/up"}));
        session
    }

    fn path(&self) -> std::path::PathBuf {
        self.directory
            .path()
            .join("agent/sessions/project/saved.jsonl")
    }

    fn blobs(&self) -> std::path::PathBuf {
        self.directory.path().join("agent/blobs")
    }

    fn write(&self, line: &Value) {
        use std::io::Write as _;
        let mut file = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(self.path())
            .unwrap();
        writeln!(file, "{line}").unwrap();
    }

    fn entry(&mut self, at: i64, mut entry: Value) {
        self.entries += 1;
        let id = format!("entry-{}", self.entries);
        entry["parentId"] = self.leaf.clone().into();
        entry["id"] = id.clone().into();
        entry["timestamp"] = jiff::Timestamp::from_millisecond(at)
            .unwrap()
            .to_string()
            .into();
        self.write(&entry);
        self.leaf = Some(id);
    }

    fn message(&mut self, message: &Value) {
        let at = message["timestamp"].as_i64().unwrap();
        self.entry(at, json!({"type":"message","message":message}));
    }

    fn compaction(&mut self, at: i64) -> Value {
        self.compaction_with(at, json!({}))
    }

    /// A compaction that also says what is in `fields`.
    fn compaction_with(&mut self, at: i64, mut fields: Value) -> Value {
        let summary = format!("Summary at {at}");
        fields["type"] = "compaction".into();
        fields["summary"] = summary.clone().into();
        self.entry(at, fields);
        json!({"role":"compactionSummary","timestamp":at,"summary":summary})
    }

    /// The conversation reopened, with `messages` as all OMP pages of it.
    fn reopen(&self, messages: &[Value]) -> Reopened {
        let mut adapter = Omp {
            session_id: Some(SAVED_SESSION.into()),
            session_file: Some(self.path()),
            data_root: self.data.clone(),
            ..Default::default()
        };
        let request = adapter.history_page(None);
        let step = adapter
            .receive(
                json!({"type":"response","id":request["id"],"command":"get_messages_page",
                "success":true,"data":{"messages":messages,"nextCursor":null}}),
            )
            .unwrap();
        let mut reopened = Reopened {
            offered: step
                .events
                .iter()
                .any(|event| matches!(event, Event::History { .. })),
            adapter,
            stored: Default::default(),
        };
        reopened.stored.apply_step(step);
        reopened
    }
}

struct Reopened {
    adapter: Omp,
    stored: crate::chat::runtime::history_test::HistoryHarness,
    /// The reopened conversation said that more came before.
    offered: bool,
}

impl Reopened {
    /// Asks for an earlier page and reads until it is answered, with how many
    /// reads that took.
    fn answer(&mut self) -> (Step, usize) {
        let asked = self.adapter.command(Command::LoadEarlier).unwrap();
        assert_eq!(asked.events, [Event::HistoryLoading(true)]);
        for reads in 1..=100 {
            assert!(self.adapter.metadata_wake().unwrap().at <= Instant::now());
            if let Some(step) = self.adapter.refresh_metadata() {
                assert!(self.adapter.metadata_wake().is_none());
                return (step, reads);
            }
        }
        panic!("no answer after 100 reads");
    }

    /// The items of the next earlier page, and whether any come before it.
    fn earlier(&mut self) -> (Vec<Item>, bool) {
        let (step, _) = self.answer();
        let [
            Event::History {
                items, has_earlier, ..
            },
            Event::HistoryLoading(false),
        ] = step.events.as_slice()
        else {
            panic!("not a page: {:?}", step.events);
        };
        let page = (items.clone(), *has_earlier);
        self.stored.apply_step(step);
        page
    }

    fn earlier_error(&mut self) -> String {
        let (step, _) = self.answer();
        let [Event::HistoryLoading(false), Event::HistoryError(error)] = step.events.as_slice()
        else {
            panic!("not an error: {:?}", step.events);
        };
        error.clone()
    }

    fn shown(&mut self) -> Vec<String> {
        self.stored.items().iter().map(said).collect()
    }
}

fn said(item: &Item) -> String {
    match &item.content {
        ItemContent::Text { text, .. } => text.clone(),
        ItemContent::Delivery { summary, body, .. } => format!("{summary}: {body}"),
        other => panic!("not words: {other:?}"),
    }
}

fn numbered(number: i64) -> Value {
    let role = if number % 2 == 1 { "user" } else { "assistant" };
    json!({"role":role,"timestamp":number,
        "content":[{"type":"text","text":format!("Message {number}")}]})
}

fn words(numbers: impl IntoIterator<Item = i64>) -> Vec<String> {
    numbers
        .into_iter()
        .map(|number| format!("Message {number}"))
        .collect()
}

#[test]
fn a_compacted_conversation_pages_back_to_its_first_message() {
    let mut session = SavedSession::new();
    for number in 1..=250 {
        session.message(&numbered(number));
    }
    let mut context = vec![session.compaction_with(1000, json!({"firstKeptEntryId":"entry-241"}))];
    session.message(&numbered(1001));
    context.extend((241..=250).chain([1001]).map(numbered));

    let mut reopened = session.reopen(&context);
    assert!(reopened.offered);
    assert!(reopened.stored.snapshot.has_earlier);
    let mut pages = Vec::new();
    loop {
        let (items, has_earlier) = reopened.earlier();
        pages.push(items.len());
        if !has_earlier {
            break;
        }
    }
    assert_eq!(pages, [100, 100, 40]);

    let mut expected = words(1..=240);
    expected.push("Context compacted: Summary at 1000".into());
    expected.extend(words((241..=250).chain([1001])));
    assert_eq!(reopened.shown(), expected);
    assert!(reopened.adapter.command(Command::LoadEarlier).is_err());
}

#[test]
fn earlier_pages_follow_the_compactions_branch() {
    let mut session = SavedSession::new();
    session.message(&numbered(1));
    let fork = session.leaf.clone();
    session.message(&numbered(2));
    session.leaf = fork;
    session.message(&numbered(4));
    session.entry(5, json!({"type":"model_change","model":"made/up"}));
    session.entry(6, json!({"type":"reset_boundary"}));
    session.entry(
        7,
        json!({"type":"custom_message","customType":"mine","display":true,
            "content":"Message 7"}),
    );
    let summary = session.compaction(1000);

    let mut reopened = session.reopen(&[summary]);
    session.message(&numbered(1001));
    let (_, has_earlier) = reopened.earlier();
    assert!(!has_earlier);
    assert_eq!(
        reopened.shown(),
        [
            "Message 1",
            "Message 4",
            "Context cleared: ",
            "Message 7",
            "Context compacted: Summary at 1000"
        ]
    );
}

#[test]
fn earlier_pages_pass_older_compactions_and_repeat_nothing_kept() {
    let mut session = SavedSession::new();
    for number in 1..=20 {
        session.message(&numbered(number));
    }
    session.compaction(500);
    for number in 21..=180 {
        session.message(&numbered(number));
    }
    // OMP keeps the last messages, and repeats a prompt from before them.
    let mut context = vec![session.compaction(1000)];
    context.extend([29].into_iter().chain(61..=180).map(numbered));

    let mut reopened = session.reopen(&context);
    let kept: HashSet<String> = reopened
        .stored
        .items()
        .into_iter()
        .map(|item| item.id)
        .collect();
    let (items, has_earlier) = reopened.earlier();
    assert!(!has_earlier);
    let mut expected = words(1..=20);
    expected.push("Context compacted: Summary at 500".into());
    expected.extend(words((21..=60).filter(|number| *number != 29)));
    assert_eq!(items.iter().map(said).collect::<Vec<_>>(), expected);
    let ids: HashSet<_> = items.iter().map(|item| item.id.clone()).collect();
    assert_eq!(ids.len(), items.len());
    assert!(ids.is_disjoint(&kept));
}

#[test]
fn an_earlier_step_keeps_what_it_was_called_with() {
    let mut session = SavedSession::new();
    let calls = ["oranges", "lemons"].map(|query| {
        json!({"type":"toolCall","id":query,"name":"web_search","arguments":{"query":query}})
    });
    session.message(&json!({"role":"assistant","timestamp":1,"content":calls}));
    // Results come in the order the calls finished.
    for (at, id, failed) in [(2, "lemons", true), (3, "oranges", false)] {
        session.message(&json!({"role":"toolResult","timestamp":at,"toolCallId":id,
            "toolName":"web_search","isError":failed,
            "content":[{"type":"text","text":format!("About {id}")}]}));
    }
    let summary = session.compaction(1000);

    let mut reopened = session.reopen(&[summary]);
    reopened.earlier();
    let mut stored = reopened.stored.items();
    stored.pop();
    let shown: Vec<_> = stored.into_iter().map(|item| item.content).collect();
    let step = |query: &str, status| ItemContent::Tool {
        name: "web_search".into(),
        input: json!({"query":query}).to_string(),
        output: format!("About {query}"),
        status,
    };
    assert_eq!(
        shown,
        [
            step("oranges", ToolStatus::Succeeded),
            step("lemons", ToolStatus::Failed)
        ]
    );
}

#[test]
fn an_earlier_page_leaves_running_calls_alone() {
    let mut session = SavedSession::new();
    let called = |at: i64, id: &str, command: &str| {
        json!({"role":"assistant","timestamp":at,"content":[
            {"type":"toolCall","id":id,"name":"bash","arguments":{"command":command}}]})
    };
    let result = |at: i64, id: &str| {
        json!({"role":"toolResult","timestamp":at,"toolCallId":id,"toolName":"bash",
            "content":[{"type":"text","text":format!("Output of {id}")}]})
    };
    session.message(&called(1, "abandoned", "make old"));
    for number in 1..=140 {
        let id = format!("old-{number}");
        session.message(&called(number * 2, &id, &format!("make {number}")));
        session.message(&result(number * 2 + 1, &id));
    }
    // A kept call's result is in the conversation already, as it is.
    let kept = [called(900, "kept", "make kept"), result(901, "kept")];
    for message in &kept {
        session.message(message);
    }
    let mut context = vec![session.compaction(1000)];
    context.extend(kept);

    let mut reopened = session.reopen(&context);
    let started = reopened
        .adapter
        .receive(
            json!({"type":"tool_execution_start","toolCallId":"live","toolName":"bash",
            "args":{"command":"make live"}}),
        )
        .unwrap();
    reopened.stored.apply_step(started);
    let mut old = Vec::new();
    loop {
        let (mut items, has_earlier) = reopened.earlier();
        items.append(&mut old);
        old = items;
        if !has_earlier {
            break;
        }
    }
    assert_eq!(old.len(), 141, "one row for a call and its result");
    for (number, item) in old.iter().enumerate() {
        let ItemContent::Command {
            command,
            status,
            output,
            ..
        } = &item.content
        else {
            panic!("not a command: {item:?}");
        };
        if number == 0 {
            assert_eq!(command, "make old");
            assert_eq!(*status, ToolStatus::Stopped);
        } else {
            assert_eq!(*command, format!("make {number}"));
            assert_eq!(*output, format!("Output of old-{number}"));
            assert_eq!(*status, ToolStatus::Succeeded);
        }
    }

    let ended = reopened
        .adapter
        .receive(
            json!({"type":"tool_execution_end","toolCallId":"live","toolName":"bash",
            "result":{"content":[{"type":"text","text":"Built"}]}}),
        )
        .unwrap();
    reopened.stored.apply_step(ended);
    let items = reopened.stored.items();
    assert_eq!(items.len(), 144);
    let live = items.iter().find(|item| item.id == "tool:live").unwrap();
    assert!(matches!(&live.content, ItemContent::Command {
        command, output, status: ToolStatus::Succeeded, ..
    } if command == "make live" && output == "Built"));
}

#[test]
fn earlier_pictures_come_from_the_blob_store() {
    let mut session = SavedSession::new();
    let hashes = ["a", "b", "c"].map(|digit| digit.repeat(64));
    let [present, missing, linked] = &hashes;
    std::fs::write(session.blobs().join(present), b"made up pixels").unwrap();
    std::os::unix::fs::symlink(session.blobs().join(present), session.blobs().join(linked))
        .unwrap();
    std::fs::write(session.blobs().join("../secret"), b"not a picture").unwrap();
    let names = [
        present.as_str(),
        missing,
        linked,
        "../secret",
        &"A".repeat(64),
    ];
    for (at, name) in (1..).zip(names) {
        session.message(&json!({"role":"user","timestamp":at,"content":[
            {"type":"text","text":"Look at this"},
            {"type":"image","mimeType":"image/png","data":format!("blob:sha256:{name}")}]}));
    }
    let summary = session.compaction(1000);

    let mut reopened = session.reopen(&[summary]);
    let (items, _) = reopened.earlier();
    let pictures: Vec<_> = items
        .iter()
        .filter_map(|item| match &item.content {
            ItemContent::Image {
                path, description, ..
            } => Some((path.clone(), description.as_str())),
            _ => None,
        })
        .collect();
    let shown = format!(
        "data:image/png;base64,{}",
        STANDARD.encode(b"made up pixels")
    );
    let gone = (String::new(), "Picture not found");
    assert_eq!(
        pictures,
        [(shown, ""), gone.clone(), gone.clone(), gone.clone(), gone]
    );
}

#[test]
fn a_broken_or_missing_session_file_says_so_or_offers_nothing() {
    let summary = json!({"role":"compactionSummary","timestamp":1000,"summary":"Made up"});

    let missing = SavedSession::new();
    std::fs::remove_file(missing.path()).unwrap();
    assert!(!missing.reopen(std::slice::from_ref(&summary)).offered);

    let linked = SavedSession::new();
    let elsewhere = linked.directory.path().join("elsewhere.jsonl");
    std::fs::rename(linked.path(), &elsewhere).unwrap();
    std::os::unix::fs::symlink(&elsewhere, linked.path()).unwrap();
    assert!(!linked.reopen(std::slice::from_ref(&summary)).offered);

    let another = SavedSession::new();
    std::fs::write(
        another.path(),
        "{\"type\":\"session\",\"id\":\"another\"}\n",
    )
    .unwrap();
    assert!(!another.reopen(std::slice::from_ref(&summary)).offered);

    // Nothing was compacted, so all of it is shown.
    let mut whole = SavedSession::new();
    whole.message(&numbered(1));
    assert!(!whole.reopen(&[numbered(1)]).offered);

    // The compaction isn't in the file.
    let mut unknown = SavedSession::new();
    unknown.message(&numbered(1));
    let mut reopened = unknown.reopen(std::slice::from_ref(&summary));
    assert!(reopened.offered);
    let error = reopened.earlier_error();
    assert!(!error.is_empty());
    assert_eq!(
        reopened.earlier_error(),
        error,
        "asking again says so again"
    );

    // The file stops short of the first message.
    let mut broken = SavedSession::new();
    broken.message(&numbered(1));
    broken.leaf = Some("gone".into());
    broken.message(&numbered(2));
    let summary = broken.compaction(1000);
    let mut reopened = broken.reopen(&[summary]);
    let (items, has_earlier) = reopened.earlier();
    assert_eq!(items.iter().map(said).collect::<Vec<_>>(), ["Message 2"]);
    assert!(has_earlier);
    assert_eq!(reopened.earlier_error(), error);
}

#[test]
fn an_entry_longer_than_a_slice_is_read() {
    let mut session = SavedSession::new();
    let long = "long ".repeat(earlier::SLICE as usize / 5 + 1024);
    session.message(&numbered(1));
    session.message(&json!({"role":"assistant","timestamp":2,"content":long}));
    session.message(&numbered(3));
    let summary = session.compaction(1000);

    let mut reopened = session.reopen(&[summary]);
    let mut items = Vec::new();
    let mut reads = 0;
    loop {
        let (step, took) = reopened.answer();
        reads += took;
        let Some(Event::History {
            items: page,
            has_earlier,
            ..
        }) = step.events.into_iter().next()
        else {
            panic!("not a page");
        };
        items.splice(0..0, page);
        if !has_earlier {
            break;
        }
    }
    assert!(reads > 1, "a longer entry takes more than one read");
    let [first, middle, last] = items.as_slice() else {
        panic!("{} items", items.len());
    };
    assert_eq!(said(first), "Message 1");
    assert_eq!(said(middle).len(), long.len());
    assert_eq!(said(last), "Message 3");
}

/// OMP reopens a conversation without the kept messages that failed, so they
/// are not what came before the ones it kept.
#[test]
fn what_omp_leaves_out_of_the_kept_messages_is_not_from_before_them() {
    let kept_from = json!({"firstKeptEntryId":"entry-5"});
    let kept_after = json!({"firstKeptEntryId":"","providerReplayThroughEntryId":"entry-4"});
    // OMP finds nothing to keep here, or keeps it where it shows no messages.
    let unknown = json!({"firstKeptEntryId":"gone"});
    let replaced = json!({"firstKeptEntryId":"entry-5","preserveData":{
        "openaiRemoteCompaction":{"provider":"made-up","replacementHistory":[]}}});
    for (fields, keeps) in [
        (kept_from, true),
        (kept_after, true),
        (unknown, false),
        (replaced, false),
    ] {
        let mut session = SavedSession::new();
        for number in 1..=5 {
            session.message(&numbered(number));
        }
        session.message(
            &json!({"role":"assistant","timestamp":6,"stopReason":"aborted",
            "content":[{"type":"text","text":"Message 6"},
                {"type":"toolCall","id":"cut","name":"bash","arguments":{"command":"make"}}]}),
        );
        session.message(
            &json!({"role":"toolResult","timestamp":7,"toolCallId":"cut",
            "toolName":"bash","content":[{"type":"text","text":"Aborted"}]}),
        );
        session.message(&numbered(9));
        let mut context = vec![session.compaction_with(1000, fields.clone())];
        if keeps {
            context.extend([5, 9].map(numbered));
        }

        let mut reopened = session.reopen(&context);
        let (items, has_earlier) = reopened.earlier();
        assert!(!has_earlier, "{fields}");
        let written: Vec<_> = items
            .iter()
            .filter(|item| matches!(item.content, ItemContent::Text { .. }))
            .map(said)
            .collect();
        let expected = if keeps {
            words(1..=4)
        } else {
            words([1, 2, 3, 4, 5, 6, 9])
        };
        assert_eq!(written, expected, "{fields}");
        assert_eq!(
            items.iter().any(|item| item.id == "tool:cut"),
            !keeps,
            "{fields}"
        );
    }
}

#[test]
fn a_discarded_reply_leaves_no_branch_summary() {
    let mut session = SavedSession::new();
    session.message(&numbered(1));
    session.entry(
        2,
        json!({"type":"branch_summary","fromId":"entry-1","summary":""}),
    );
    session.message(&numbered(3));
    session.entry(
        4,
        json!({"type":"branch_summary","fromId":"entry-3","summary":"Another paint was tried"}),
    );
    session.message(&numbered(5));
    let summary = session.compaction(1000);

    let (items, _) = session.reopen(&[summary]).earlier();
    assert_eq!(
        items.iter().map(said).collect::<Vec<_>>(),
        [
            "Message 1",
            "Message 3",
            "Summary of the branch left behind: Another paint was tried",
            "Message 5"
        ]
    );
}

/// OMP can write a compaction again right after it, in place of the first.
#[test]
fn a_compaction_written_again_is_shown_once() {
    let snapped = |first_kept: &str, tokens: i64| json!({"method":"snapcompact","firstKeptEntryId":first_kept,"tokensBefore":tokens});
    let mut session = SavedSession::new();
    session.message(&numbered(1));
    session.compaction_with(500, snapped("entry-1", 10));
    session.compaction_with(510, snapped("entry-1", 10));
    // This one had more to compact.
    session.compaction_with(520, snapped("entry-1", 11));
    session.message(&numbered(601));
    session.compaction_with(990, snapped("", 20));
    let summary = session.compaction_with(1000, snapped("", 20));

    let mut reopened = session.reopen(&[summary]);
    reopened.earlier();
    assert_eq!(
        reopened.shown(),
        [
            "Message 1",
            "Context compacted: Summary at 510",
            "Context compacted: Summary at 520",
            "Message 601",
            "Context compacted: Summary at 1000"
        ]
    );
}

#[test]
fn a_reply_that_was_retried_is_shown_once() {
    let mut session = SavedSession::new();
    session.message(&numbered(1));
    session.message(
        &json!({"role":"assistant","timestamp":2,"stopReason":"error",
        "retryRecovery":{"kind":"made-up"},"content":[{"type":"text","text":"Mess"}]}),
    );
    session.message(&numbered(4));
    let summary = session.compaction(1000);

    let (items, _) = session.reopen(&[summary]).earlier();
    assert_eq!(items.iter().map(said).collect::<Vec<_>>(), words([1, 4]));
}

/// OMP goes on from the calls a broken off reply had made, and doesn't make
/// them again.
#[test]
fn a_retried_replys_finished_calls_are_shown() {
    let mut session = SavedSession::new();
    session.message(&numbered(1));
    session.message(
        &json!({"role":"assistant","timestamp":2,"stopReason":"error",
        "retryRecovery":{"kind":"made-up"},"content":[
            {"type":"text","text":"Building"},
            {"type":"toolCall","id":"made","name":"bash","arguments":{"command":"make"}}]}),
    );
    session.message(
        &json!({"role":"toolResult","timestamp":3,"toolCallId":"made",
        "toolName":"bash","content":[{"type":"text","text":"Built"}]}),
    );
    session.message(&numbered(4));
    let summary = session.compaction(1000);

    let (items, _) = session.reopen(&[summary]).earlier();
    let [first, text, call, last] = items.as_slice() else {
        panic!("not a reply with its call: {items:?}");
    };
    assert_eq!(
        [first, text, last].map(said),
        ["Message 1", "Building", "Message 4"]
    );
    let ItemContent::Command {
        command, output, ..
    } = &call.content
    else {
        panic!("not a command: {call:?}");
    };
    assert_eq!((command.as_str(), output.as_str()), ("make", "Built"));
}

/// The sessions can be kept elsewhere than the rest of OMP's data.
#[test]
fn earlier_pictures_come_from_where_the_launch_keeps_its_data() {
    let mut session = SavedSession::new();
    std::fs::remove_dir(session.blobs()).unwrap();
    let data = session.directory.path().join("data");
    std::fs::create_dir_all(data.join("blobs")).unwrap();
    let hash = "a".repeat(64);
    std::fs::write(data.join("blobs").join(&hash), b"made up pixels").unwrap();
    session.data = Some(data);
    session.message(&json!({"role":"user","timestamp":1,"content":[
        {"type":"image","mimeType":"image/png","data":format!("blob:sha256:{hash}")}]}));
    let summary = session.compaction(1000);

    let (items, _) = session.reopen(&[summary]).earlier();
    let [
        Item {
            content: ItemContent::Image { path, .. },
            ..
        },
    ] = items.as_slice()
    else {
        panic!("not a picture: {items:?}");
    };
    assert_eq!(
        *path,
        format!(
            "data:image/png;base64,{}",
            STANDARD.encode(b"made up pixels")
        )
    );
}

/// The pages of `session`'s file, oldest first, read without an agent while Oh
/// My Pi writes another line.
fn read_saved(session: &SavedSession) -> (Launch, Vec<Vec<Item>>) {
    let home = session.directory.path().join("home");
    let folder = home.join(".omp/agent/sessions/project");
    std::fs::create_dir_all(&folder).unwrap();
    let file = folder.join(format!("2027-01-01T00-00-00-000Z_{SAVED_SESSION}.jsonl"));
    std::fs::copy(session.path(), &file).unwrap();
    // Oh My Pi is still writing this line.
    use std::io::Write as _;
    write!(
        std::fs::OpenOptions::new()
            .append(true)
            .open(&file)
            .unwrap(),
        "{{\"type\":\"message\",\"id\":\"partial"
    )
    .unwrap();
    let mut launch = omp_launch("/not/run".into(), &[], Some(SAVED_SESSION));
    launch
        .recipe
        .environment
        .insert("HOME".into(), home.to_string_lossy().into_owned());

    let (spec, mut reader) = saved_history::create_history_pages(&launch).unwrap();
    assert!(matches!(
        spec.transport,
        crate::chat::protocol::TransportSpec::History
    ));
    let mut pages = Vec::new();
    let mut step = reader.initialize().unwrap();
    loop {
        assert!(step.writes.is_empty());
        let (items, has_earlier) = step
            .events
            .into_iter()
            .find_map(|event| match event {
                Event::History {
                    items, has_earlier, ..
                } => Some((items, has_earlier)),
                _ => None,
            })
            .unwrap();
        pages.insert(0, items);
        if !has_earlier {
            break;
        }
        step = reader.command(Command::LoadEarlier).unwrap();
    }
    (launch, pages)
}

#[test]
fn a_saved_conversation_says_which_replies_failed_for_good() {
    let failed = |at: i64, why: &str| {
        json!({"role":"assistant","timestamp":at,"content":[],
            "stopReason":"error","errorMessage":why})
    };
    let reply = |at: i64| {
        json!({"role":"assistant","timestamp":at,
            "content":[{"type":"text","text":format!("Reply {at}")}]})
    };
    let asked = |at: i64| json!({"role":"user","timestamp":at,"content":format!("Ask {at}")});
    let mut session = SavedSession::new();
    session.message(&asked(1));
    session.message(&failed(2, "Made-up failure"));
    session.message(&asked(3));
    session.message(&failed(4, "Got over"));
    session.message(&reply(5));
    // A page ends between a failure and what came after it.
    for at in 6..=103 {
        session.message(&asked(at));
    }
    session.message(&failed(105, "The last failure"));
    let (_, pages) = read_saved(&session);
    assert_eq!(pages.len(), 2);
    let items = pages.concat();
    let said: Vec<_> = items.iter().map(said).collect();
    let mut expected: Vec<String> = [
        "Ask 1",
        "Provider request failed: Made-up failure",
        "Ask 3",
        "Reply 5",
    ]
    .map(str::to_owned)
    .to_vec();
    expected.extend((6..=103).map(|at| format!("Ask {at}")));
    expected.push("Provider request failed: The last failure".into());
    assert_eq!(said, expected);
    assert_eq!((items[1].role, items[1].at), (Role::System, Some(2)));
}

/// What can still be read is, with why there is no more before it.
#[test]
fn a_saved_conversation_cut_off_from_its_start_says_so() {
    let mut session = SavedSession::new();
    session.message(&numbered(1));
    session.leaf = Some("lost".into());
    session.message(&numbered(2));
    let (_, pages) = read_saved(&session);
    let said: Vec<_> = pages.iter().flatten().map(said).collect();
    assert_eq!(said.len(), 2, "{said:?}");
    assert!(said[0].contains("doesn't lead back"), "{said:?}");
    assert_eq!(said[1..], words(2..=2));
}

/// Without Oh My Pi, all of a conversation is read from its file: what the
/// model no longer sees too, and nothing of the branches it left.
#[test]
fn a_saved_conversation_is_read_whole_without_its_agent() {
    let called = |at: i64, id: &str| {
        json!({"role":"assistant","timestamp":at,"content":[
            {"type":"thinking","thinking":"Made up"},
            {"type":"toolCall","id":id,"name":"bash","arguments":{"command":"make"}}]})
    };
    let mut session = SavedSession::new();
    for number in 1..=120 {
        session.message(&numbered(number));
    }
    session.compaction_with(1000, json!({"firstKeptEntryId":"entry-120"}));
    let fork = session.leaf.clone();
    session.message(&numbered(1001));
    session.leaf = fork;
    session.message(&called(1002, "answered"));
    session.message(
        &json!({"role":"toolResult","timestamp":1003,"toolCallId":"answered",
        "toolName":"bash","isError":true,"content":[{"type":"text","text":"No rule"}]}),
    );
    session.message(&called(1004, "unanswered"));
    session.entry(1005, json!({"type":"custom","customType":"mine","data":{}}));

    let (mut launch, pages) = read_saved(&session);
    assert_eq!(pages.len(), 2);
    let items = pages.concat();
    let (talk, calls) = items.split_at(121);
    let mut expected = words(1..=120);
    expected.push("Context compacted: Summary at 1000".into());
    assert_eq!(talk.iter().map(said).collect::<Vec<_>>(), expected);
    assert_eq!(talk[0].at, Some(1));
    let calls: Vec<_> = calls
        .iter()
        .filter_map(|item| match &item.content {
            ItemContent::Command {
                command,
                output,
                status,
                ..
            } => Some((command.as_str(), output.as_str(), *status)),
            _ => None,
        })
        .collect();
    assert_eq!(
        calls,
        [
            ("make", "No rule", ToolStatus::Failed),
            ("make", "", ToolStatus::Ended)
        ]
    );

    launch.session_id = Some("00000000-0000-4000-8000-000000000002".into());
    assert!(saved_history::create_history_pages(&launch).is_err());
}

/// Neither what was asked in the middle nor what is asked next opened it.
#[test]
fn a_compacted_conversation_is_named_by_its_first_message() {
    use crate::chat::OpeningTitle;

    let asked = |at: i64, words: &str| json!({"role":"user","timestamp":at,"content":words});
    let first = "Fix the lighthouse door";
    let mut session = SavedSession::new();
    session.message(&asked(1, first));
    for number in 2..=150 {
        session.message(&asked(number, "Fix the harbour wall"));
    }
    session.message(&numbered(900));
    let context = [
        session.compaction_with(1000, json!({"firstKeptEntryId":"entry-151"})),
        numbered(900),
    ];

    let mut reopened = session.reopen(&context);
    reopened.stored.apply(vec![Event::Item(Item {
        id: "next:0".into(),
        role: Role::User,
        content: ItemContent::Text {
            text: "Fix the boat house".into(),
            thinking: false,
            phase: Phase::Final,
        },
        started_at: None,
        at: None,
    })]);
    assert_eq!(reopened.stored.snapshot.opening_title, None);
    assert!(reopened.earlier().1);
    assert_eq!(reopened.stored.snapshot.opening_title, None);
    assert!(!reopened.earlier().1);
    let title = reopened.stored.snapshot.opening_title.clone();
    assert!(title.is_some());
    assert_eq!(title, OpeningTitle::from_text(first));
}

#[test]
fn leaving_for_a_branch_ends_the_wait_for_an_earlier_page() {
    let mut session = SavedSession::new();
    session.message(&numbered(1));
    let summary = session.compaction(1000);
    for waits in [false, true] {
        let mut adapter = session.reopen(std::slice::from_ref(&summary)).adapter;
        if waits {
            adapter.command(Command::LoadEarlier).unwrap();
        }
        let branch = adapter
            .command(Command::Branch {
                id: Some("entry-1".into()),
            })
            .unwrap();
        let left = adapter
            .receive(
                json!({"type":"response","id":branch.writes[0]["id"],"command":"branch",
                "success":true,"data":{"text":"Message 1"}}),
            )
            .unwrap();
        assert_eq!(left.events.contains(&Event::HistoryLoading(false)), waits);
        assert!(adapter.command(Command::LoadEarlier).is_err());
    }
}

/// OMP shows a steer only once it takes it in. Until then what the person
/// steered is told apart, however it leaves.
#[test]
fn what_the_person_steered_is_unread_until_omp_takes_it_in() {
    let mut adapter = Omp {
        ready: true,
        session_id: Some("session".into()),
        ..Default::default()
    };
    adapter.receive(json!({"type":"agent_start"})).unwrap();
    let steer = |adapter: &mut Omp, text: &str| {
        let step = adapter
            .command(Command::Prompt {
                text: text.into(),
                attachments: Vec::new(),
                mode: PromptMode::Steer,
            })
            .unwrap();
        let steer = step.writes.iter().find(|write| write["type"] == "steer");
        steer.unwrap()["id"].clone()
    };
    let unread = |adapter: &Omp| -> Vec<String> {
        let chat::UnreadPrompts::Known(unread) = adapter.unread_prompts() else {
            panic!("what was steered is not known");
        };
        unread.into_iter().map(|message| message.text).collect()
    };
    let taken = steer(&mut adapter, "taken in");
    let refused = steer(&mut adapter, "refused");
    let dropped = steer(&mut adapter, "dropped");
    assert_eq!(unread(&adapter), ["taken in", "refused", "dropped"]);
    for (id, success) in [(&taken, true), (&refused, false), (&dropped, true)] {
        adapter
            .receive(json!({"type":"response","id":id,"command":"steer","success":success}))
            .unwrap();
    }
    assert_eq!(unread(&adapter), ["taken in", "dropped"]);
    // OMP repeats a message as it starts and as it ends.
    for kind in ["message_start", "message_end"] {
        adapter
            .receive(json!({"type":kind,
                "message":{"role":"user","steering":true,"timestamp":1,"content":"taken in"}}))
            .unwrap();
    }
    assert_eq!(unread(&adapter), ["dropped"]);

    // A stop drops the rest, which only OMP's count says. A count asked for
    // before a steer says nothing of it.
    let asked = |adapter: &mut Omp| {
        let request = adapter.request("get_state");
        request["id"].clone()
    };
    let empty = |id: &Value| {
        json!({"type":"response","id":id,"command":"get_state","success":true,
            "data":{"sessionId":"session","isStreaming":true,"queuedMessageCount":0}})
    };
    let before = asked(&mut adapter);
    let later = steer(&mut adapter, "later");
    adapter.receive(empty(&before)).unwrap();
    assert_eq!(unread(&adapter), ["later"]);
    adapter
        .receive(json!({"type":"response","id":later,"command":"steer","success":true}))
        .unwrap();
    let after = asked(&mut adapter);
    adapter.receive(empty(&after)).unwrap();
    assert_eq!(unread(&adapter), [] as [&str; 0]);
}

/// 18.2.9 only counts what waits; adapter-buffered queued prompts are not
/// reported as unread steers, while a steer stays unread until the count drops.
#[test]
fn a_steer_counted_with_a_queued_template_stays_unread() {
    let mut adapter = working_adapter();
    let unread = |adapter: &Omp| {
        let chat::UnreadPrompts::Known(unread) = adapter.unread_prompts() else {
            panic!("what was steered is not known");
        };
        let texts = unread.into_iter().map(|message| message.text);
        texts.collect::<Vec<_>>()
    };
    adapter
        .command(Command::Prompt {
            text: "/review".into(),
            attachments: Vec::new(),
            mode: PromptMode::Queue,
        })
        .unwrap();
    let (steer, _) = hand(&mut adapter, "Don't push", PromptMode::Steer);
    adapter.receive(answer(&steer, None)).unwrap();
    observe_queue(&mut adapter, json!({"queuedMessageCount":1}));
    assert_eq!(unread(&adapter), ["Don't push"]);
    observe_queue(&mut adapter, json!({"queuedMessageCount":0}));
    assert_eq!(unread(&adapter), [] as [&str; 0]);
}

/// Once the state can't tell what a Stop did to a steer, OMP may read it
/// yet, until nothing waits any more or the conversation is another.
#[test]
fn a_message_a_stop_left_unclear_may_still_be_read() {
    for (session, ending) in [
        (
            "session",
            json!({"isStreaming":false,"queuedMessageCount":0}),
        ),
        ("another", json!({})),
    ] {
        let mut adapter = working_adapter();
        let (message, _) = hand(&mut adapter, "Don't push", PromptMode::Steer);
        let stop = adapter.interrupt_by_reader().unwrap();
        adapter.receive(answer(&message, None)).unwrap();
        let both = adapter.receive(abort_reply(&stop.writes[0])).unwrap();
        let moving = json!({"isStreaming":true,"queuedMessageCount":0});
        let known = state(&mut adapter, &both, &moving);
        assert_eq!(settled(&known, &message), unconfirmed());
        assert_eq!(adapter.unread_prompts(), chat::UnreadPrompts::Lost);
        // It isn't whole while OMP works.
        observe_queue(&mut adapter, moving);
        assert_eq!(adapter.unread_prompts(), chat::UnreadPrompts::Lost);

        let request = adapter.request("get_state");
        let mut reply = state_reply(&request, session);
        for (key, value) in ending.as_object().unwrap() {
            reply["data"][key] = value.clone();
        }
        adapter.receive(reply).unwrap();
        let none = chat::UnreadPrompts::Known(Vec::new());
        assert_eq!(adapter.unread_prompts(), none, "{session}");
    }
}

fn working_adapter() -> Omp {
    let mut adapter = Omp {
        ready: true,
        started: true,
        session_id: Some("session".into()),
        ..Omp::default()
    };
    adapter.receive(json!({"type":"agent_start"})).unwrap();
    adapter
}

fn hand(adapter: &mut Omp, text: &str, mode: PromptMode) -> (Value, Step) {
    let step = adapter
        .command(Command::Prompt {
            text: text.into(),
            attachments: Vec::new(),
            mode,
        })
        .unwrap();
    (step.writes[0].clone(), step)
}

/// Oh My Pi's answer to `request`: that it took it, or why it didn't.
fn answer(request: &Value, refusal: Option<&str>) -> Value {
    json!({"type":"response","id":request["id"],"command":request["type"],
        "success":refusal.is_none(),"error":refusal})
}

/// Tells the adapter what waits in Oh My Pi's queue, as `data` says it.
fn observe_queue(adapter: &mut Omp, data: Value) {
    let request = adapter.request("get_state");
    let mut reply = state_reply(&request, "session");
    reply["data"]["isStreaming"] = true.into();
    for (key, value) in data.as_object().unwrap() {
        reply["data"][key] = value.clone();
    }
    adapter.receive(reply).unwrap();
}

/// The person's messages and the notices a step shows, in order.
fn shown(step: &Step) -> Vec<(Role, String)> {
    step.events
        .iter()
        .filter_map(|event| match event {
            Event::Item(Item {
                role,
                content:
                    ItemContent::Text { text, .. } | ItemContent::Delivery { summary: text, .. },
                ..
            }) => Some((*role, text.clone())),
            _ => None,
        })
        .collect()
}

fn settled(step: &Step, request: &Value) -> Option<Result<(), String>> {
    match &step.prompt_acknowledgement {
        Some(PromptAcknowledgement::Settled {
            request: id,
            result,
        }) => {
            assert_eq!(request["id"], id.as_str());
            Some(result.clone())
        }
        Some(PromptAcknowledgement::SettledTogether(settled)) => settled
            .iter()
            .find(|(id, _)| request["id"] == id.as_str())
            .map(|(_, result)| result.clone()),
        Some(PromptAcknowledgement::Pending(_)) => panic!("an answer can't be pending"),
        None => None,
    }
}

const STILL_READS: &str = "Oh My Pi will still read the message you sent it before it was stopped.";
const NOT_READ: &str =
    "Oh My Pi was stopped before it read this message. Send it again if you still want it read.";

#[test]
fn a_steer_waits_for_oh_my_pi_while_a_queued_message_buffers_locally() {
    let mut adapter = working_adapter();
    let (request, sent) = hand(&mut adapter, "And the docs", PromptMode::Steer);
    assert!(matches!(
        &sent.prompt_acknowledgement,
        Some(PromptAcknowledgement::Pending(id)) if request["id"] == id.as_str()
    ));
    let taken = adapter.receive(answer(&request, None)).unwrap();
    assert_eq!(settled(&taken, &request), Some(Ok(())));
    assert_eq!(taken.writes[0]["type"], "get_state");

    let queued = adapter
        .command(Command::Prompt {
            text: "And the tests".into(),
            attachments: Vec::new(),
            mode: PromptMode::Queue,
        })
        .unwrap();
    assert!(queued.writes.is_empty());
    assert!(queued.prompt_acknowledgement.is_none());
    assert!(queued.prompt_queued);
    assert!(queued.events.iter().any(|event| matches!(
        event,
        Event::QueueChanged(messages)
            if messages.len() == 1
                && messages[0].id.starts_with("omp-queued:")
                && messages[0].text == "And the tests"
                && messages[0].editable
    )));
}

#[test]
fn a_refused_steer_goes_back_and_leaves_the_others_waiting() {
    let reason = "Extension command \"/x\" cannot be queued.";
    let mut adapter = working_adapter();
    // The same words twice: only the refused one stops waiting.
    let (kept, _) = hand(&mut adapter, "/x", PromptMode::Steer);
    let (refused, _) = hand(&mut adapter, "/x", PromptMode::Steer);
    let step = adapter.receive(answer(&refused, Some(reason))).unwrap();
    assert_eq!(
        settled(&step, &refused),
        Some(Err(format!(
            "{} {reason}",
            crate::chat::failure::OMP_PROMPT_REFUSED
        )))
    );
    assert!(adapter.activity.turn_started());
    assert_eq!(adapter.steers.len(), 1);
    assert_eq!(kept["id"], adapter.steers[0].request.as_str());
    adapter.receive(answer(&kept, Some(reason))).unwrap();
    // Nothing the person steered is left for a stop to reach.
    assert!(adapter.interrupt_interactive_turn().is_ok());
}

#[test]
fn a_message_is_still_answered_for_after_the_conversation_changes() {
    for (mode, refusal) in [
        (PromptMode::Steer, None),
        (PromptMode::Steer, Some("Not now.")),
        (PromptMode::Send, None),
        (PromptMode::Send, Some("Not now.")),
    ] {
        let mut adapter = working_adapter();
        if mode == PromptMode::Send {
            adapter.receive(json!({"type":"agent_end"})).unwrap();
        }
        let (request, _) = hand(&mut adapter, "And the docs", mode);
        let state = adapter.request("get_state");
        adapter.receive(state_reply(&state, "another")).unwrap();
        assert!(adapter.steers.is_empty() && adapter.queue.is_empty());

        let step = adapter.receive(answer(&request, refusal)).unwrap();
        let result = settled(&step, &request).expect("the message has its answer");
        assert_eq!(result.is_err(), refusal.is_some(), "{mode:?}");
        assert!(step.events.is_empty(), "{mode:?}");
        assert!(adapter.interactive_prompts.is_empty(), "{mode:?}");
    }
}

/// Has Oh My Pi change to another conversation, whose state adds `data`.
fn change_conversation(adapter: &mut Omp, data: &Value) -> Step {
    let request = adapter.request("get_state");
    let mut reply = state_reply(&request, "another");
    for (key, value) in data.as_object().unwrap() {
        reply["data"][key] = value.clone();
    }
    adapter.receive(reply).unwrap()
}

fn returned_draft(step: &Step) -> Option<&str> {
    step.events.iter().find_map(|event| match event {
        Event::Composer { text, .. } => Some(text.as_str()),
        _ => None,
    })
}

/// Has an extension suggest `text` for the message box.
fn suggest(adapter: &mut Omp, text: &str) -> Step {
    adapter
        .receive(json!({"type":"extension_ui_request","id":"draft",
            "method":"set_editor_text","text":text}))
        .unwrap()
}

/// What the message box is offered once `step` is published over `stored`.
fn offered(stored: &mut chat::Snapshot, step: Step) -> Option<String> {
    crate::chat::runtime::project_events_for_test(stored, step.events);
    stored.composer.clone()
}

/// What of it the box says the reader wrote.
fn readers(stored: &chat::Snapshot) -> Option<&str> {
    stored.returned_draft.as_deref()
}

/// A text OMP offers for the message box stays on offer until the reader sends
/// it: a refusal, other words or another conversation leave it there.
#[test]
fn an_offered_draft_goes_once_the_reader_has_sent_it() {
    for mode in [PromptMode::Send, PromptMode::Steer] {
        let mut stored = chat::Snapshot::default();
        let mut adapter = working_adapter();
        if mode == PromptMode::Send {
            adapter.activity.end_turn();
        }
        let text = "Fix the flaky test";
        let suggested = Some(text.to_owned());
        let step = suggest(&mut adapter, text);
        assert_eq!(offered(&mut stored, step), suggested);
        for (said, refusal, left) in [
            (text, Some("Not now"), &suggested),
            ("Fix the flaky test, and say why", None, &None),
        ] {
            let (sent, step) = hand(&mut adapter, said, mode);
            assert_eq!(offered(&mut stored, step), suggested, "{mode:?} {said}");
            let answered = adapter.receive(answer(&sent, refusal)).unwrap();
            assert_eq!(&offered(&mut stored, answered), left, "{mode:?} {said}");
        }
    }
    // Buffering a queued prompt clears the matching draft offer immediately.
    let mut stored = chat::Snapshot::default();
    let mut adapter = working_adapter();
    let text = "Fix the flaky test";
    let step = suggest(&mut adapter, text);
    assert_eq!(offered(&mut stored, step).as_deref(), Some(text));
    let queued = adapter
        .command(Command::Prompt {
            text: "Fix the flaky test, and say why".into(),
            attachments: Vec::new(),
            mode: PromptMode::Queue,
        })
        .unwrap();
    assert_eq!(offered(&mut stored, queued), None);
}

#[test]
fn an_offered_draft_outlasts_what_does_not_send_it() {
    let text = "Go on with the parser";
    let suggested = Some(text.to_owned());
    let mut stored = chat::Snapshot::default();
    let mut adapter = working_adapter();
    adapter.activity.end_turn();
    // A command can suggest a text before OMP answers the command itself.
    let command = adapter
        .command(Command::Slash {
            command: "/handoff".into(),
        })
        .unwrap();
    let step = suggest(&mut adapter, text);
    assert_eq!(offered(&mut stored, step), suggested);
    let step = adapter.receive(answer(&command.writes[0], None)).unwrap();
    assert_eq!(offered(&mut stored, step), suggested);
    // An extension can start a conversation OMP names only later.
    for id in ["another", "another", "third"] {
        let step = change_conversation(&mut adapter, &json!({"sessionId":id}));
        assert_eq!(offered(&mut stored, step), suggested, "{id}");
    }

    // Another agent's message is not the reader's, whatever it says.
    let mut adapter = working_adapter();
    adapter.activity.end_turn();
    let step = suggest(&mut adapter, text);
    assert_eq!(offered(&mut stored, step), suggested);
    let sent = adapter
        .courier_prompt(Command::Prompt {
            text: text.into(),
            attachments: Vec::new(),
            mode: PromptMode::Send,
        })
        .unwrap();
    let step = adapter.receive(answer(&sent.writes[0], None)).unwrap();
    assert_eq!(offered(&mut stored, step), suggested);

    let mut adapter = working_adapter();
    adapter.activity.end_turn();
    let step = suggest(&mut adapter, text);
    assert_eq!(offered(&mut stored, step), suggested);
    let (sent, _) = hand(&mut adapter, "My own draft first", PromptMode::Send);
    let step = adapter.receive(answer(&sent, None)).unwrap();
    assert_eq!(offered(&mut stored, step), suggested);
    // A newer suggestion replaces it.
    let step = suggest(&mut adapter, "Go on with the lexer");
    assert_eq!(
        offered(&mut stored, step).as_deref(),
        Some("Go on with the lexer")
    );
}

/// A steer a Stop overtook uses the offer once it is known that OMP has it.
#[test]
fn a_stopped_steer_uses_the_offered_draft_only_if_it_arrived() {
    for arrived in [false, true] {
        let mut stored = chat::Snapshot::default();
        let mut adapter = working_adapter();
        observe_queue(&mut adapter, queues(&[], &[]));
        let suggested = Some("Check the docs".to_owned());
        let step = suggest(&mut adapter, "Check the docs");
        assert_eq!(offered(&mut stored, step), suggested);
        let (steer, _) = hand(&mut adapter, "Check the docs", PromptMode::Steer);
        let stop = adapter.interrupt_by_reader().unwrap();
        let step = adapter
            .receive(restored(&stop.writes[0], &[], &[]))
            .unwrap();
        assert_eq!(offered(&mut stored, step), suggested);
        let both = adapter.receive(answer(&steer, None)).unwrap();
        let listed: &[&str] = if arrived { &["Check the docs"] } else { &[] };
        let known = state(&mut adapter, &both, &queues(listed, &[]));
        assert_eq!(offered(&mut stored, both), suggested);
        assert_eq!(settled(&known, &steer).unwrap().is_ok(), arrived);
        assert_eq!(
            offered(&mut stored, known),
            suggested.filter(|_| !arrived),
            "{arrived}"
        );
    }
}

/// What the reader wrote is nowhere else, so nothing replaces it.
#[test]
fn returned_messages_and_a_suggestion_are_both_offered() {
    let mut stored = chat::Snapshot::default();
    let mut adapter = working_adapter();
    let step = suggest(&mut adapter, "Go on with the parser");
    offered(&mut stored, step);
    assert_eq!(readers(&stored), None);
    let mut change = |adapter: &mut Omp, said: &str, id: &str| {
        adapter
            .command(Command::Prompt {
                text: said.into(),
                attachments: Vec::new(),
                mode: PromptMode::Queue,
            })
            .unwrap();
        let mut data = queues(&[], &[]);
        data["sessionId"] = id.into();
        let step = change_conversation(adapter, &data);
        offered(&mut stored, step).unwrap()
    };
    assert_eq!(
        change(&mut adapter, "Then the tests", "second"),
        "Then the tests\nGo on with the parser"
    );
    adapter.ready = true;
    adapter.receive(json!({"type":"agent_start"})).unwrap();
    assert_eq!(
        change(&mut adapter, "Check the docs", "third"),
        "Then the tests\nCheck the docs\nGo on with the parser"
    );
    let step = suggest(&mut adapter, "Go on with the lexer");
    assert_eq!(
        offered(&mut stored, step).as_deref(),
        Some("Then the tests\nCheck the docs\nGo on with the lexer")
    );
    assert_eq!(readers(&stored), Some("Then the tests\nCheck the docs"));
    // Sent on its own, each goes on its own.
    adapter.ready = true;
    adapter.receive(json!({"type":"agent_start"})).unwrap();
    let step = adapter
        .command(Command::Prompt {
            text: "Then the tests".into(),
            attachments: Vec::new(),
            mode: PromptMode::Queue,
        })
        .unwrap();
    assert_eq!(
        offered(&mut stored, step).as_deref(),
        Some("Check the docs\nGo on with the lexer")
    );
    assert_eq!(readers(&stored), Some("Check the docs"));
}

/// Another agent's message goes back to the box too, but not as the reader's.
#[test]
fn a_returned_message_is_the_readers_only_if_no_one_else_worded_it() {
    let mut stored = chat::Snapshot::default();
    let mut adapter = working_adapter();
    let frame = "[cagents message from Builder]\nPush it.";
    assert!(!chat::asked::unnamed(frame));
    for said in [frame, "Check the docs"] {
        adapter
            .command(Command::Prompt {
                text: said.into(),
                attachments: Vec::new(),
                mode: PromptMode::Queue,
            })
            .unwrap();
    }
    let step = change_conversation(&mut adapter, &queues(&[], &[]));
    assert_eq!(
        offered(&mut stored, step),
        Some(format!("Check the docs\n{frame}"))
    );
    assert_eq!(readers(&stored), Some("Check the docs"));
}

const LEFT_UNREAD: &str = "Oh My Pi changed conversations before it read your message. Send it again if you still want it read.";
const LEFT_UNSURE: &str = "Oh My Pi changed conversations and may not have read your message. Check the earlier one before you send it again.";

/// An extension's new conversation empties the queues without a word.
#[test]
fn a_new_conversation_gives_back_the_messages_it_dropped() {
    // Newer releases list each queue; 18.2.9 only counts them.
    for cleared in [queues(&[], &[]), json!({"queuedMessageCount":0})] {
        let mut adapter = working_adapter();
        adapter
            .command(Command::Prompt {
                text: "Then the tests".into(),
                attachments: Vec::new(),
                mode: PromptMode::Queue,
            })
            .unwrap();
        let (sent, _) = hand(&mut adapter, "Check the docs", PromptMode::Steer);
        adapter.receive(answer(&sent, None)).unwrap();
        let changed = change_conversation(&mut adapter, &cleared);
        let notice = "Oh My Pi changed conversations before it read your messages. Send them again if you still want them read.";
        assert_eq!(shown(&changed), [(Role::System, notice.to_owned())]);
        let words = "Then the tests\nCheck the docs";
        assert_eq!(returned_draft(&changed), Some(words));
        // Kept in the chat too, as the message box may hold a draft.
        assert!(changed.events.iter().any(|event| matches!(event,
            Event::Item(Item { content: ItemContent::Delivery { body, .. }, .. }) if body == words)));
        assert!(
            changed
                .events
                .iter()
                .any(|event| matches!(event, Event::QueueChanged(messages) if messages.is_empty()))
        );
        let at = |wanted: fn(&Event) -> bool| changed.events.iter().position(wanted).unwrap();
        let reset = at(|event| matches!(event, Event::Reset { .. }));
        assert!(reset < at(|event| matches!(event, Event::Item(_))));
        assert!(reset < at(|event| matches!(event, Event::Composer { .. })));
        assert!(
            changed
                .writes
                .iter()
                .all(|write| !matches!(text(write, "type"), "prompt" | "steer" | "follow_up"))
        );
        assert!(adapter.steers.is_empty() && adapter.queue.is_empty() && !adapter.queue.is_held());

        let again = change_conversation(&mut adapter, &json!({"sessionId":"third"}));
        assert!(shown(&again).is_empty() && returned_draft(&again).is_none());
    }
}

#[test]
fn a_new_conversation_calls_no_message_unread_that_may_have_been_read() {
    type Before = fn(&mut Omp);
    let cases: [(&str, Before, Option<&str>); 4] = [
        (
            "read as sent",
            |adapter| {
                adapter.receive(reads("Check the docs", true)).unwrap();
            },
            None,
        ),
        (
            "read in other words",
            |adapter| {
                adapter.receive(reads("Docs, expanded", true)).unwrap();
            },
            Some(LEFT_UNSURE),
        ),
        (
            "still listed after another message was read",
            |adapter| {
                adapter.receive(reads("Someone's own", true)).unwrap();
                observe_queue(adapter, queues(&["Check the docs"], &[]));
            },
            Some(LEFT_UNREAD),
        ),
        ("waiting", |_| {}, Some(LEFT_UNREAD)),
    ];
    for (case, before, notice) in cases {
        let mut adapter = working_adapter();
        let (sent, _) = hand(&mut adapter, "Check the docs", PromptMode::Steer);
        adapter.receive(answer(&sent, None)).unwrap();
        before(&mut adapter);
        let changed = change_conversation(&mut adapter, &queues(&[], &[]));
        let expected = notice.map(|notice| (Role::System, notice.to_owned()));
        assert_eq!(shown(&changed), Vec::from_iter(expected), "{case}");
        assert_eq!(
            returned_draft(&changed),
            notice.map(|_| "Check the docs"),
            "{case}"
        );
    }
}

/// A live steer reaches the model before the conversation shows it.
#[test]
fn a_new_conversation_does_not_call_a_live_steer_unread() {
    let mut adapter = working_adapter();
    let (steer, _) = hand(&mut adapter, "Check the docs", PromptMode::Steer);
    adapter.receive(answer(&steer, None)).unwrap();
    adapter
        .receive(json!({"type":"queue_update","steering":["Check the docs"],
            "followUp":[],"liveSteered":1}))
        .unwrap();
    let changed = change_conversation(&mut adapter, &queues(&[], &[]));
    assert_eq!(shown(&changed), [(Role::System, LEFT_UNSURE.to_owned())]);
    // It may have been read, so it is offered but not given back to send.
    assert!(changed.events.contains(&Event::Composer {
        text: "Check the docs".into(),
        returned: None,
    }));
}

/// The message box gets the words as they were written, not as sent.
#[test]
fn a_message_a_new_conversation_dropped_says_its_files_are_missing() {
    let directory = tempfile::tempdir().unwrap();
    let notes = directory.path().join("notes.txt");
    std::fs::write(&notes, b"notes").unwrap();
    let mut adapter = working_adapter();
    adapter
        .command(Command::Prompt {
            text: "Read these".into(),
            attachments: vec![chat::Attachment::file(notes)],
            mode: PromptMode::Queue,
        })
        .unwrap();
    let changed = change_conversation(&mut adapter, &queues(&[], &[]));
    assert_eq!(returned_draft(&changed), Some("Read these"));
    assert!(changed.events.iter().any(|event| matches!(event,
        Event::Item(Item { content: ItemContent::Delivery { body, .. }, .. })
            if body == "Read these\n\nThe attachments didn't come back. Attach them again.")));
}

/// A fork keeps its steering queue, so Oh My Pi reads the steer there.
#[test]
fn a_message_that_moves_to_the_next_conversation_is_not_given_back() {
    let mut adapter = working_adapter();
    let (sent, _) = hand(&mut adapter, "Check the docs", PromptMode::Steer);
    adapter.receive(answer(&sent, None)).unwrap();
    let changed = change_conversation(&mut adapter, &queues(&["Check the docs"], &[]));
    assert!(shown(&changed).is_empty());
    assert_eq!(returned_draft(&changed), None);
    assert_eq!(adapter.steers.len(), 1);
}

/// Oh My Pi 18.2.9 starts again by itself on a steer it hadn't read. Nothing
/// is sent to stop that turn, and the person hears of it once.
#[test]
fn a_stop_says_that_an_unread_steer_will_still_be_read() {
    type Stop = fn(&mut Omp) -> Result<Step, String>;
    let stops: [Stop; 2] = [
        |adapter| adapter.interrupt_by_reader(),
        |adapter| adapter.interrupt_for_daemon(),
    ];
    for stop in stops {
        let mut adapter = working_adapter();
        let (steer, _) = hand(&mut adapter, "Check the docs", PromptMode::Steer);
        adapter.receive(answer(&steer, None)).unwrap();
        observe_queue(&mut adapter, json!({"queuedMessageCount":1}));

        let first = stop(&mut adapter).unwrap();
        assert_eq!(first.writes[0]["type"], "abort");
        let again = stop(&mut adapter).unwrap();
        assert_eq!(again.writes[0]["type"], "abort");
        adapter.receive(json!({"type":"agent_end"})).unwrap();
        let stopped = adapter.receive(abort_reply(&first.writes[0])).unwrap();
        assert_eq!(shown(&stopped), [(Role::System, STILL_READS.to_owned())]);
        let repeated = adapter.receive(abort_reply(&again.writes[0])).unwrap();
        assert!(shown(&repeated).is_empty());

        let mut resumed = adapter.receive(json!({"type":"agent_start"})).unwrap();
        let read = adapter
            .receive(json!({"type":"message_start","message":{"role":"user",
                "timestamp":5,"steering":true,"content":"Check the docs"}}))
            .unwrap();
        assert_eq!(shown(&read), [(Role::User, "Check the docs".to_owned())]);
        resumed.writes.extend(read.writes);
        assert!(resumed.writes.iter().all(|write| write["type"] != "abort"));

        let stopped = stop(&mut adapter).unwrap();
        let stopped = adapter.receive(abort_reply(&stopped.writes[0])).unwrap();
        assert!(shown(&stopped).is_empty(), "it has read it by now");
    }
}

#[test]
fn a_stop_says_nothing_of_a_steer_that_was_read_or_refused() {
    // Read as it was sent, read as the words of a template, and refused.
    for case in ["as sent", "as a template", "refused"] {
        let mut adapter = working_adapter();
        let (steer, _) = hand(&mut adapter, "/review", PromptMode::Steer);
        let refusal = (case == "refused").then_some("Not now.");
        adapter.receive(answer(&steer, refusal)).unwrap();
        match case {
            "as sent" => {
                adapter
                    .receive(json!({"type":"message_start","message":{"role":"user",
                        "timestamp":5,"steering":true,"content":"/review"}}))
                    .unwrap();
            }
            "as a template" => observe_queue(&mut adapter, json!({"queuedMessageCount":0})),
            _ => {}
        }
        let stop = adapter.interrupt_by_reader().unwrap();
        let stopped = adapter.receive(abort_reply(&stop.writes[0])).unwrap();
        assert!(shown(&stopped).is_empty(), "{case}");
    }
}

#[test]
fn a_stop_gives_back_what_oh_my_pi_had_not_read_where_it_can() {
    let mut adapter = working_adapter();
    observe_queue(
        &mut adapter,
        json!({"queuedMessages":{"steering":[],"followUp":[],"liveSteered":0}}),
    );
    // With no steer waiting, a stop leaves the queue where it is.
    let plain = adapter.interrupt_by_reader().unwrap();
    assert_eq!(plain.writes[0]["type"], "abort");

    let (steer, _) = hand(&mut adapter, "Check the docs", PromptMode::Steer);
    adapter.receive(answer(&steer, None)).unwrap();
    adapter
        .command(Command::Prompt {
            text: "Then the tests".into(),
            attachments: Vec::new(),
            mode: PromptMode::Queue,
        })
        .unwrap();
    let stop = adapter.interrupt_by_reader().unwrap();
    assert_eq!(stop.writes.len(), 1);
    assert_eq!(stop.writes[0]["type"], "abort_and_restore_queue");
    adapter.receive(json!({"type":"agent_end"})).unwrap();
    let mut reply = answer(&stop.writes[0], None);
    reply["data"] = json!({"steering":[{"text":"Check the docs"}],"followUp":[]});
    let stopped = adapter.receive(reply).unwrap();
    assert!(stopped.events.contains(&Event::ReaderStopAccepted));
    assert_eq!(
        shown(&stopped),
        [
            (Role::User, "Check the docs".to_owned()),
            (Role::System, NOT_READ.to_owned()),
        ]
    );
    // The steer is returned for the person to resend; the buffered queue stays held.
    assert!(stopped.writes.is_empty());
    assert!(adapter.steers.is_empty());
    assert_eq!(adapter.queue.len(), 1);
    assert!(adapter.queue.is_held());
    assert!(!adapter.queued_turn_pending());
}

/// What a release that gives its queue back says of it.
fn queues(steering: &[&str], follow_ups: &[&str]) -> Value {
    json!({"queuedMessages":{"steering":steering,"followUp":follow_ups,"liveSteered":0}})
}

/// Oh My Pi's answer to a Stop that gives back what it hadn't read.
fn restored(stop: &Value, steering: &[&str], follow_ups: &[&str]) -> Value {
    assert_eq!(stop["type"], "abort_and_restore_queue");
    let entries = |texts: &[&str]| {
        texts
            .iter()
            .map(|text| json!({"text":text}))
            .collect::<Vec<_>>()
    };
    let mut reply = answer(stop, None);
    reply["data"] = json!({"steering":entries(steering),"followUp":entries(follow_ups)});
    reply
}

/// Answers the state request `step` wrote with what `data` says.
fn state(adapter: &mut Omp, step: &Step, data: &Value) -> Step {
    let request = step
        .writes
        .iter()
        .rfind(|write| write["type"] == "get_state")
        .expect("it asks what became of the message");
    let mut reply = state_reply(request, "session");
    for (key, value) in data.as_object().unwrap() {
        reply["data"][key] = value.clone();
    }
    adapter.receive(reply).unwrap()
}

fn reads(text: &str, steering: bool) -> Value {
    json!({"type":"message_start","message":{"role":"user","timestamp":5,
        "steering":steering,"content":text}})
}

fn stopped_before_it() -> Option<Result<(), String>> {
    Some(Err(crate::chat::failure::OMP_PROMPT_STOPPED.into()))
}

fn unconfirmed() -> Option<Result<(), String>> {
    Some(Err(
        crate::chat::failure::delivery::LOST_DELIVERY_OUTCOME.into()
    ))
}

/// Oh My Pi may still be preparing a steer's images when a Stop reaches it.
/// It then queues the steer after the Stop and reads it, or drops it, and says
/// that it took it either way.
#[test]
fn a_steer_the_stop_overtook_waits_for_the_state_after_both_answers() {
    for steer_first in [true, false] {
        for case in ["queued", "read", "dropped"] {
            let mut adapter = working_adapter();
            observe_queue(&mut adapter, queues(&[], &[]));
            let (steer, _) = hand(&mut adapter, "Check the docs", PromptMode::Steer);
            let stop = adapter.interrupt_by_reader().unwrap();
            let replies = [answer(&steer, None), restored(&stop.writes[0], &[], &[])];
            let [first, second] = if steer_first {
                replies
            } else {
                let [steer, stop] = replies;
                [stop, steer]
            };
            let one = adapter.receive(first).unwrap();
            assert!(settled(&one, &steer).is_none(), "{case} {steer_first}");
            // A state from before the other answer settles nothing.
            observe_queue(&mut adapter, queues(&[], &[]));
            assert_eq!(adapter.steers.len(), 1, "{case} {steer_first}");
            let both = adapter.receive(second).unwrap();
            assert!(settled(&both, &steer).is_none(), "{case} {steer_first}");
            assert!(shown(&one).is_empty() && shown(&both).is_empty());

            match case {
                "queued" => {
                    let known = state(&mut adapter, &both, &queues(&["Check the docs"], &[]));
                    assert_eq!(settled(&known, &steer), Some(Ok(())));
                    assert_eq!(shown(&known), [(Role::System, STILL_READS.to_owned())]);
                    assert_eq!(adapter.steers.len(), 1);
                }
                "read" => {
                    let read = adapter.receive(reads("Check the docs", true)).unwrap();
                    assert_eq!(settled(&read, &steer), Some(Ok(())));
                    let known = state(&mut adapter, &read, &queues(&[], &[]));
                    assert!(settled(&known, &steer).is_none() && shown(&known).is_empty());
                    assert!(adapter.steers.is_empty());
                }
                _ => {
                    let known = state(&mut adapter, &both, &queues(&[], &[]));
                    assert_eq!(settled(&known, &steer), stopped_before_it());
                    // It goes back to whoever sent it, and is no failure.
                    assert!(
                        !known
                            .events
                            .iter()
                            .any(|event| matches!(event, Event::Error { .. }))
                    );
                    assert!(shown(&known).is_empty());
                    assert!(adapter.steers.is_empty());
                }
            }
            assert!(adapter.interactive_prompts.is_empty(), "{case}");
        }
    }
}

/// Two messages one Stop overtook are answered by the same state.
#[test]
fn every_message_a_stop_overtook_is_answered() {
    let mut adapter = working_adapter();
    observe_queue(&mut adapter, queues(&[], &[]));
    let (first, _) = hand(&mut adapter, "First", PromptMode::Steer);
    let (second, _) = hand(&mut adapter, "Second", PromptMode::Steer);
    let stop = adapter.interrupt_by_reader().unwrap();
    // One sent after the Stop is no part of it.
    let (later, _) = hand(&mut adapter, "Later", PromptMode::Steer);
    adapter
        .receive(restored(&stop.writes[0], &[], &[]))
        .unwrap();
    adapter.receive(answer(&first, None)).unwrap();
    adapter.receive(answer(&second, None)).unwrap();
    let taken = adapter.receive(answer(&later, None)).unwrap();
    assert_eq!(settled(&taken, &later), Some(Ok(())));
    let known = state(&mut adapter, &taken, &queues(&["First", "Later"], &[]));
    assert_eq!(settled(&known, &first), Some(Ok(())));
    assert_eq!(settled(&known, &second), stopped_before_it());
    assert_eq!(shown(&known), [(Role::System, STILL_READS.to_owned())]);
    assert_eq!(adapter.steers.len(), 2);
}

/// What the state can't settle is not confirmed, and never called unread.
#[test]
fn a_steer_the_state_cannot_settle_is_not_confirmed() {
    for case in [
        "moving",
        "other words",
        "read in other words",
        "no state",
        "left",
    ] {
        let mut adapter = working_adapter();
        let (steer, _) = hand(&mut adapter, "Check the docs", PromptMode::Steer);
        let stop = adapter.interrupt_by_reader().unwrap();
        adapter.receive(answer(&steer, None)).unwrap();
        let both = adapter.receive(abort_reply(&stop.writes[0])).unwrap();
        let known = match case {
            // Without `liveSteered`, one on its way into the model is in no
            // queue.
            "moving" => state(
                &mut adapter,
                &both,
                &json!({"isStreaming":true,"queuedMessageCount":0}),
            ),
            "other words" => state(&mut adapter, &both, &queues(&["Docs, expanded"], &[])),
            "read in other words" => {
                let read = adapter.receive(reads("Docs, expanded", true)).unwrap();
                state(&mut adapter, &read, &queues(&[], &[]))
            }
            "no state" => {
                let request = both.writes.last().unwrap();
                adapter.receive(answer(request, Some("Not now."))).unwrap()
            }
            _ => {
                let request = both.writes.last().unwrap();
                adapter.receive(state_reply(request, "another")).unwrap()
            }
        };
        assert_eq!(settled(&known, &steer), unconfirmed(), "{case}");
        assert!(adapter.steers.is_empty(), "{case}");
        assert!(adapter.interactive_prompts.is_empty(), "{case}");
    }
}

/// The first of two quick Stops returns a steer the second one also
/// overtook. It is given back once.
#[test]
fn a_message_two_stops_overtook_comes_back_once() {
    let mut adapter = working_adapter();
    observe_queue(&mut adapter, queues(&[], &[]));
    let (sent, _) = hand(&mut adapter, "Check the docs", PromptMode::Steer);
    let first = adapter.interrupt_by_reader().unwrap();
    let second = adapter.interrupt_by_reader().unwrap();
    let returned = adapter
        .receive(restored(&first.writes[0], &["Check the docs"], &[]))
        .unwrap();
    assert_eq!(settled(&returned, &sent), stopped_before_it());
    assert!(shown(&returned).is_empty());
    for frame in [restored(&second.writes[0], &[], &[]), answer(&sent, None)] {
        let step = adapter.receive(frame).unwrap();
        assert!(settled(&step, &sent).is_none());
        assert!(shown(&step).is_empty());
    }
    assert!(adapter.steers.is_empty());
}

/// Oh My Pi returns a message in the words it made of it, in order.
#[test]
fn a_stop_gives_back_the_persons_own_words_and_forgets_what_was_read() {
    let mut adapter = working_adapter();
    observe_queue(&mut adapter, queues(&[], &[]));
    for text in ["/plan", "/review", "Ask ^fast about it"] {
        let (steer, _) = hand(&mut adapter, text, PromptMode::Steer);
        adapter.receive(answer(&steer, None)).unwrap();
    }
    let stop = adapter.interrupt_by_reader().unwrap();
    let stopped = adapter
        .receive(restored(
            &stop.writes[0],
            &["Review it all", "Ask m1 about it"],
            &[],
        ))
        .unwrap();
    let shown = shown(&stopped);
    assert_eq!(
        shown[..2],
        [
            (Role::User, "/review".to_owned()),
            (Role::User, "Ask ^fast about it".to_owned()),
        ]
    );
    assert_eq!(shown.len(), 3, "one notice, and nothing twice");
    // It had read the first, which a later Stop doesn't bring up.
    assert!(adapter.steers.is_empty());
}

/// An extension can put words of its own in the queue, or in place of the
/// person's, so they aren't shown as a message of theirs.
#[test]
fn a_stop_shows_what_it_cannot_match_as_perhaps_not_the_persons() {
    let unknown = "Oh My Pi was stopped before it read this. It may not be what you wrote.";
    for (listed, its_own) in [
        (&["From an extension"][..], false),
        (&["From an extension", "Check the docs"][..], true),
    ] {
        let mut adapter = working_adapter();
        observe_queue(&mut adapter, queues(&[], &[]));
        let (steer, _) = hand(&mut adapter, "Check the docs", PromptMode::Steer);
        adapter.receive(answer(&steer, None)).unwrap();
        let stop = adapter.interrupt_by_reader().unwrap();
        let stopped = adapter
            .receive(restored(&stop.writes[0], listed, &[]))
            .unwrap();
        let mut expected = vec![(Role::System, unknown.to_owned())];
        if its_own {
            expected.splice(
                0..0,
                [
                    (Role::User, "Check the docs".to_owned()),
                    (Role::System, NOT_READ.to_owned()),
                ],
            );
        }
        assert_eq!(shown(&stopped), expected);
        assert!(stopped.events.iter().any(|event| matches!(event,
            Event::Item(Item { content: ItemContent::Delivery { summary, body, .. }, .. })
                if summary == unknown && body == "From an extension")));
        assert!(returned_draft(&stopped).is_none());
        assert!(adapter.steers.is_empty());
    }
}

/// A reply without room for everything leaves the newest out.
#[test]
fn a_stop_gives_back_what_its_answer_had_no_room_for() {
    for (listed, notice) in [
        (
            &["Check the docs"][..],
            "Oh My Pi was stopped before it read these messages. Send them again if you still want them read.",
        ),
        (
            &[][..],
            "Oh My Pi was stopped and may not have read these messages. Check the chat before you send them again.",
        ),
    ] {
        let mut adapter = working_adapter();
        observe_queue(&mut adapter, queues(&[], &[]));
        for text in ["Check the docs", "And the tests"] {
            let (steer, _) = hand(&mut adapter, text, PromptMode::Steer);
            adapter.receive(answer(&steer, None)).unwrap();
        }
        let stop = adapter.interrupt_by_reader().unwrap();
        let mut reply = restored(&stop.writes[0], listed, &[]);
        reply["data"]["truncated"] = true.into();
        let stopped = adapter.receive(reply).unwrap();
        assert_eq!(
            shown(&stopped),
            [
                (Role::User, "Check the docs".to_owned()),
                (Role::User, "And the tests".to_owned()),
                (Role::System, notice.to_owned()),
            ]
        );
        assert!(adapter.steers.is_empty());
    }
}

#[test]
fn an_ordinary_message_in_the_same_words_leaves_the_steer_waiting() {
    let mut adapter = working_adapter();
    let (steer, _) = hand(&mut adapter, "Go on", PromptMode::Steer);
    adapter.receive(answer(&steer, None)).unwrap();
    adapter.receive(reads("Go on", false)).unwrap();
    assert_eq!(adapter.steers.len(), 1);
    adapter.receive(reads("Go on", true)).unwrap();
    assert!(adapter.steers.is_empty());
}

fn queue_prompt(adapter: &mut Omp, text: &str) -> Step {
    adapter
        .command(Command::Prompt {
            text: text.into(),
            attachments: Vec::new(),
            mode: PromptMode::Queue,
        })
        .unwrap()
}

fn end_failed_turn(adapter: &mut Omp, timestamp: u64, reason: &str) -> Step {
    let message = json!({
        "role": "assistant",
        "timestamp": timestamp,
        "content": [],
        "stopReason": "error",
        "errorMessage": reason
    });
    adapter
        .receive(json!({"type": "message_end", "message": message}))
        .unwrap();
    adapter
        .receive(json!({"type": "agent_end", "isTerminal": true, "messages": [message]}))
        .unwrap()
}

fn held_turn_request(step: &Step) -> u64 {
    match step.held_prompt {
        Some(HeldPrompt::Turn(request)) => request,
        other => panic!("expected HeldPrompt::Turn, got {other:?}"),
    }
}

#[test]
fn omp_auth_failure_holds_buffered_queue_emits_provider_error_and_supports_queue_controls() {
    for reason in [
        "authentication_error: invalid credentials",
        "Refresh token has expired",
    ] {
        let mut adapter = working_adapter();
        let q1 = queue_prompt(&mut adapter, "First follow-up");
        let q2 = queue_prompt(&mut adapter, "Second follow-up");
        assert!(q1.writes.is_empty() && q1.prompt_queued);
        assert!(q2.writes.is_empty() && q2.prompt_queued);

        // External followUp coexists with adapter-buffered prompts, and an
        // empty followUp state snapshot never wipes buffered prompts.
        let req = adapter.request("get_state");
        let mut reply = state_reply(&req, "session");
        reply["data"]["isStreaming"] = true.into();
        reply["data"]["queuedMessages"] = json!({"followUp": ["External item"]});
        let with_external = adapter.receive(reply).unwrap();
        assert!(with_external.events.iter().any(|event| matches!(
            event,
            Event::QueueChanged(messages)
                if messages.len() == 3
                    && messages[0].id == "omp-followup-0"
                    && !messages[0].editable
                    && messages[0].delivery == chat::QueueDelivery::WithAgent
                    && messages[1].id.starts_with("omp-queued:")
                    && messages[1].text == "First follow-up"
                    && messages[1].editable
                    && messages[1].delivery == chat::QueueDelivery::NextTurn
                    && messages[2].id.starts_with("omp-queued:")
                    && messages[2].text == "Second follow-up"
                    && messages[2].editable
                    && messages[2].delivery == chat::QueueDelivery::NextTurn
        )));
        assert!(
            adapter
                .command(Command::RemoveQueued {
                    id: "omp-followup-0".into()
                })
                .is_err()
        );
        assert!(
            adapter
                .command(Command::StartQueued {
                    id: "omp-followup-0".into()
                })
                .is_err()
        );
        observe_queue(&mut adapter, queues(&[], &[]));
        assert_eq!(adapter.queue.len(), 2);

        // Auth failure holds the queue with SignIn hold and emits a persistent provider-error item.
        let ended = end_failed_turn(&mut adapter, 1, reason);
        assert_eq!(
            adapter.queue.hold_reason(),
            Some(QueueHold::SignIn),
            "{reason}"
        );
        assert!(!adapter.queued_turn_pending(), "{reason}");
        assert!(!adapter.activity.is_busy(), "{reason}");
        assert!(ended.events.iter().any(|event| matches!(
            event,
            Event::Error { message, fatal: false } if message == reason
        )));
        assert!(ended.events.iter().any(|event| matches!(
            event,
            Event::Item(item)
                if item.id == "assistant:1:provider-error"
                    && chat::failure::provider_error_text(crate::agent::Provider::Omp, item)
                        == Some(reason)
        )));

        // While idle and held, PromptMode::Queue appends and stays held.
        let q3 = queue_prompt(&mut adapter, "Third follow-up");
        assert!(q3.writes.is_empty() && q3.prompt_queued);
        assert!(adapter.queue.is_held());
        assert_eq!(adapter.queue.len(), 3);

        // Slash command while held leaves the buffered queue held.
        let slash = adapter
            .command(Command::Prompt {
                text: "/status".into(),
                attachments: Vec::new(),
                mode: PromptMode::Send,
            })
            .unwrap();
        assert_eq!(slash.writes[0]["type"], "prompt");
        assert_eq!(slash.writes[0]["message"], "/status");
        assert!(adapter.queue.is_held());
        let slash_done = adapter
            .receive(json!({
                "type": "response",
                "command": "prompt",
                "id": slash.writes[0]["id"],
                "success": true,
                "data": {"agentInvoked": false}
            }))
            .unwrap();
        assert!(adapter.queue.is_held());
        assert!(!adapter.queued_turn_pending());
        assert!(
            slash_done
                .events
                .iter()
                .any(|event| matches!(event, Event::Status { busy: false, .. }))
        );

        // RemoveQueued removes Q3 cleanly.
        let q3_id = adapter.queue[2].input.preview.id.clone();
        let removed = adapter
            .command(Command::RemoveQueued { id: q3_id.clone() })
            .unwrap();
        assert!(removed.events.iter().any(|event| matches!(
            event,
            Event::QueueRemoval(chat::QueueRemoval { id, removed: true }) if id.as_str() == q3_id
        )));
        assert_eq!(adapter.queue.len(), 2);

        // StartQueued on Q2 dispatches Q2 with HeldPrompt custody and never sends twice.
        let q2_id = adapter.queue[1].input.preview.id.clone();
        let started = adapter.command(Command::StartQueued { id: q2_id }).unwrap();
        assert!(!adapter.queue.is_held());
        assert_eq!(started.writes.len(), 1);
        assert_eq!(started.writes[0]["type"], "prompt");
        assert_eq!(started.writes[0]["message"], "Second follow-up");
        let seq = held_turn_request(&started);
        assert!(matches!(
            started.events.first(),
            Some(Event::QueueChanged(messages))
                if messages.len() == 1 && messages[0].text == "First follow-up"
        ));
        // Before stdin flush, both staged Q2 and queued Q1 are recoverable.
        assert_eq!(
            adapter
                .recovery_queue()
                .unwrap()
                .into_iter()
                .map(|m| m.text)
                .collect::<Vec<_>>(),
            vec!["Second follow-up", "First follow-up"]
        );
        // After stdin flush, Q2 is discharged and can never be sent twice.
        adapter.queued_turn_written(seq);
        assert_eq!(
            adapter
                .recovery_queue()
                .unwrap()
                .into_iter()
                .map(|m| m.text)
                .collect::<Vec<_>>(),
            vec!["First follow-up"]
        );
    }

    // SendQueuedNow and non-slash PromptMode::Send release a held queue in FIFO order.
    let mut adapter = working_adapter();
    queue_prompt(&mut adapter, "Held 1");
    queue_prompt(&mut adapter, "Held 2");
    end_failed_turn(&mut adapter, 1, "Refresh token has expired");
    assert_eq!(adapter.queue.hold_reason(), Some(QueueHold::SignIn));
    let sent_now = adapter.command(Command::SendQueuedNow).unwrap();
    assert!(!adapter.queue.is_held());
    assert_eq!(sent_now.writes[0]["type"], "prompt");
    assert_eq!(sent_now.writes[0]["message"], "Held 1");
    let sent_now_id = sent_now.writes[0]["id"].as_str().unwrap().to_owned();
    adapter.queued_turn_written(held_turn_request(&sent_now));
    // Re-hold on a second auth failure, then release with a new non-slash Send.
    adapter
        .receive(
            json!({"type": "response", "command": "prompt", "id": sent_now_id, "success": true}),
        )
        .unwrap();
    adapter.receive(json!({"type": "agent_start"})).unwrap();
    end_failed_turn(&mut adapter, 2, "authentication_error");
    assert_eq!(adapter.queue.hold_reason(), Some(QueueHold::SignIn));
    let released = adapter
        .command(Command::Prompt {
            text: "New after hold".into(),
            attachments: Vec::new(),
            mode: PromptMode::Send,
        })
        .unwrap();
    assert!(!adapter.queue.is_held());
    assert_eq!(released.writes[0]["type"], "prompt");
    assert_eq!(released.writes[0]["message"], "Held 2");
    adapter.queued_turn_written(held_turn_request(&released));
    assert_eq!(adapter.queue.len(), 1);
    assert_eq!(adapter.queue[0].input.preview.text, "New after hold");
}

#[test]
fn omp_usage_limit_holds_buffered_queue_and_emits_provider_error() {
    for reason in ["API quota exhausted", "rate_limit_error: too many requests"] {
        let mut adapter = working_adapter();
        queue_prompt(&mut adapter, "After limit");
        let ended = end_failed_turn(&mut adapter, 5, reason);
        assert_eq!(
            adapter.queue.hold_reason(),
            Some(QueueHold::Other),
            "{reason}"
        );
        assert!(!adapter.queued_turn_pending(), "{reason}");
        assert!(!adapter.activity.is_busy(), "{reason}");
        assert_eq!(adapter.queue.len(), 1, "{reason}");
        assert!(ended.events.iter().any(|event| matches!(
            event,
            Event::Error { message, fatal: false } if message == reason
        )));
        assert!(ended.events.iter().any(|event| matches!(
            event,
            Event::Item(item)
                if item.id == "assistant:5:provider-error"
                    && chat::failure::provider_error_text(crate::agent::Provider::Omp, item)
                        == Some(reason)
        )));
    }
}

#[test]
fn omp_ordinary_failure_auto_advances_buffered_queue_keeping_turn_1_provider_error_above_turn_2() {
    let mut adapter = working_adapter();
    queue_prompt(&mut adapter, "Second turn prompt");
    queue_prompt(&mut adapter, "Third turn prompt");

    let mut events = Vec::new();
    events.extend(
        adapter
            .receive(json!({"type":"message_start","message":{"role":"user","timestamp":1,"content":"First turn prompt"}}))
            .unwrap()
            .events,
    );
    let reason = "Upstream model returned invalid JSON";
    let ended = end_failed_turn(&mut adapter, 10, reason);
    assert!(!adapter.queue.is_held());
    assert!(adapter.queued_turn_pending());
    assert!(adapter.activity.is_busy());
    events.extend(ended.events);

    let turn2 = adapter.prepare_queued_turn().unwrap();
    assert_eq!(turn2.writes.len(), 1);
    assert_eq!(turn2.writes[0]["type"], "prompt");
    assert_eq!(turn2.writes[0]["message"], "Second turn prompt");
    let turn2_id = turn2.writes[0]["id"].as_str().unwrap().to_owned();
    assert!(matches!(
        turn2.events.first(),
        Some(Event::QueueChanged(messages))
            if messages.len() == 1 && messages[0].text == "Third turn prompt"
    ));
    adapter.queued_turn_written(held_turn_request(&turn2));
    events.extend(turn2.events);

    for frame in [
        json!({"type":"response","command":"prompt","id":turn2_id,"success":true}),
        json!({"type":"agent_start"}),
        json!({"type":"message_start","message":{"role":"user","timestamp":20,"content":"Second turn prompt"}}),
        json!({"type":"message_end","message":{"role":"assistant","timestamp":21,"content":[{"type":"text","text":"Recovered."}],"stopReason":"stop"}}),
        json!({"type":"agent_end","isTerminal":true}),
    ] {
        events.extend(adapter.receive(frame).unwrap().events);
    }
    assert!(adapter.queued_turn_pending());

    let mut snapshot = chat::Snapshot {
        ready: true,
        ..Default::default()
    };
    chat::runtime::project_events_for_test(&mut snapshot, events);
    let error_index = snapshot
        .items
        .iter()
        .position(|item| {
            item.id == "assistant:10:provider-error"
                && chat::failure::provider_error_text(crate::agent::Provider::Omp, item)
                    == Some(reason)
        })
        .expect("Turn 1 provider-error item must remain in snapshot");
    let turn2_user_index = snapshot
        .items
        .iter()
        .position(|item| {
            matches!(
                &item.content,
                ItemContent::Text { text, .. } if text == "Second turn prompt"
            )
        })
        .expect("Turn 2 user message must be present");
    assert!(
        error_index < turn2_user_index,
        "Turn 1 provider error must stay above Turn 2: {:?}",
        snapshot.items
    );
}

#[test]
fn omp_history_replay_preserves_earlier_turn_errors_above_subsequent_turns() {
    let mut adapter = Omp::default();
    let page1_req = adapter.history_page(None);
    let page1 = adapter
        .receive(json!({
            "type": "response",
            "command": "get_messages_page",
            "id": page1_req["id"],
            "success": true,
            "data": {
                "messages": [
                    {"role": "user", "timestamp": 1, "content": "Turn 1"},
                    {"role": "assistant", "timestamp": 2, "content": [], "stopReason": "error", "errorMessage": "Retried transient error"},
                    {"role": "assistant", "timestamp": 3, "content": [], "stopReason": "error", "errorMessage": "Turn 1 final failure"}
                ],
                "nextCursor": "page-2"
            }
        }))
        .unwrap();
    let page2 = adapter
        .receive(json!({
            "type": "response",
            "command": "get_messages_page",
            "id": page1.writes[0]["id"],
            "success": true,
            "data": {
                "messages": [
                    {"role": "user", "timestamp": 4, "content": "Turn 2"},
                    {"role": "assistant", "timestamp": 5, "content": [{"type": "text", "text": "Done."}], "stopReason": "stop"}
                ],
                "nextCursor": null
            }
        }))
        .unwrap();

    let mut snapshot = chat::Snapshot::default();
    let mut events = page1.events;
    events.extend(page2.events);
    chat::runtime::project_events_for_test(&mut snapshot, events);
    assert_eq!(snapshot.error, None);
    let error_items: Vec<_> = snapshot
        .items
        .iter()
        .filter_map(|item| {
            chat::failure::provider_error_text(crate::agent::Provider::Omp, item)
                .map(|body| (item.id.as_str(), body))
        })
        .collect();
    assert_eq!(
        error_items,
        vec![("assistant:3:provider-error", "Turn 1 final failure")]
    );
    let error_pos = snapshot
        .items
        .iter()
        .position(|item| item.id == "assistant:3:provider-error")
        .unwrap();
    let turn2_pos = snapshot
        .items
        .iter()
        .position(|item| {
            matches!(
                &item.content,
                ItemContent::Text { text, .. } if text == "Turn 2"
            )
        })
        .unwrap();
    assert!(error_pos < turn2_pos);
}

#[test]
fn omp_crash_recovery_queue_user_stop_and_prompt_refusal_error_item_bounds() {
    // User Stop holds buffered prompts and crash recovery returns them in FIFO order.
    let mut adapter = working_adapter();
    let long_text = "x".repeat(chat::QueuedMessage::PREVIEW_BYTES + 128);
    queue_prompt(&mut adapter, &long_text);
    queue_prompt(&mut adapter, "Second queued");
    assert!(!adapter.queue[0].input.preview.editable);
    assert!(adapter.queue[1].input.preview.editable);

    let stop = adapter.interrupt_by_reader().unwrap();
    assert_eq!(stop.writes[0]["type"], "abort");
    adapter.receive(abort_reply(&stop.writes[0])).unwrap();
    adapter
        .receive(json!({"type": "agent_end", "isTerminal": true}))
        .unwrap();
    assert!(adapter.queue.is_held());
    assert!(!adapter.queued_turn_pending());

    // Crash recovery preserves full text (not truncated preview).
    let recovered = adapter.recovery_queue().unwrap();
    assert_eq!(recovered.len(), 2);
    assert_eq!(recovered[0].text, long_text);
    assert_eq!(recovered[1].text, "Second queued");

    // Refused unacknowledged prompt (OMP_PROMPT_REFUSED) must NOT emit a
    // mark_provider_error item, while an acknowledged prompt failure while idle MUST.
    let mut idle = Omp {
        ready: true,
        started: true,
        session_id: Some("session".into()),
        ..Omp::default()
    };
    let (sent, _) = hand(&mut idle, "Refused prompt", PromptMode::Send);
    let refused = idle.receive(answer(&sent, Some("Rejected"))).unwrap();
    assert!(
        !refused
            .events
            .iter()
            .any(|event| matches!(event, Event::Item(_))),
        "refused prompt returning to composer must not emit a provider-error item"
    );

    let (ack_sent, _) = hand(&mut idle, "/failing-ext", PromptMode::Send);
    idle.receive(answer(&ack_sent, None)).unwrap();
    let failed = idle
        .receive(json!({
            "type": "prompt_result",
            "id": ack_sent["id"],
            "agentInvoked": false,
            "status": "error",
            "error": {"message": "Extension failed"}
        }))
        .unwrap();
    let expected_id = format!("omp-prompt-error:{}:provider-error", text(&ack_sent, "id"));
    assert!(failed.events.iter().any(|event| matches!(
        event,
        Event::Item(item)
            if item.id == expected_id
                && chat::failure::provider_error_text(crate::agent::Provider::Omp, item)
                    == Some("Extension failed")
    )));
}

#[test]
fn omp_yielded_managed_run_failure_deduplicates_provider_error_item() {
    for (receipt_error, expected_body) in [
        (json!({"message": "Prompt failed"}), "Prompt failed"),
        (json!({}), "API quota exhausted"),
    ] {
        let mut adapter = Omp {
            ready: true,
            started: true,
            session_id: Some("session".into()),
            ..Omp::default()
        };
        let prompt = adapter
            .command_for_run(
                crate::model::RunId::new(),
                Command::Prompt {
                    text: "Run yielded task".into(),
                    attachments: Vec::new(),
                    mode: PromptMode::Send,
                },
            )
            .unwrap();
        let request = prompt.writes[0]["id"].clone();
        let message = json!({
            "role": "assistant",
            "timestamp": 1,
            "content": [],
            "stopReason": "error",
            "errorMessage": "API quota exhausted"
        });
        let mut events = prompt.events;
        for frame in [
            json!({"type": "response", "command": "prompt", "id": request, "success": true}),
            json!({"type": "agent_start"}),
            json!({"type": "message_end", "message": message}),
            json!({
                "type": "prompt_result",
                "id": request,
                "status": "error",
                "error": receipt_error
            }),
            json!({"type": "agent_end", "isTerminal": false, "yielded": true, "messages": [message]}),
            json!({"type": "agent_end", "isTerminal": true, "messages": []}),
        ] {
            events.extend(adapter.receive(frame).unwrap().events);
        }
        let mut snapshot = chat::Snapshot {
            ready: true,
            ..Default::default()
        };
        chat::runtime::project_events_for_test(&mut snapshot, events);
        let error_items: Vec<_> = snapshot
            .items
            .iter()
            .filter_map(|item| {
                chat::failure::provider_error_text(crate::agent::Provider::Omp, item)
                    .map(|body| (item.id.as_str(), body))
            })
            .collect();
        assert_eq!(
            error_items,
            vec![("assistant:1:provider-error", expected_body)],
            "yielded failure must upsert one provider-error item instead of duplicating: {:?}",
            snapshot.items
        );
    }
}

#[test]
fn omp_compaction_defers_and_advances_buffered_queue_cleanly() {
    // Turn ending while compaction runs must not dispatch mid-compaction,
    // then auto_compaction_end reserves the buffered prompt.
    let mut adapter = working_adapter();
    adapter
        .receive(json!({"type": "auto_compaction_start"}))
        .unwrap();
    queue_prompt(&mut adapter, "After compaction");
    adapter
        .receive(json!({"type": "message_end", "message": {"role": "assistant", "timestamp": 1, "content": [], "stopReason": "stop"}}))
        .unwrap();
    adapter
        .receive(json!({"type": "agent_end", "isTerminal": true}))
        .unwrap();
    assert!(!adapter.queued_turn_pending());
    assert!(adapter.activity.is_busy());

    let compacted = adapter
        .receive(json!({"type": "auto_compaction_end", "result": {"summary": "Compacted"}}))
        .unwrap();
    assert!(adapter.queued_turn_pending());
    assert!(adapter.activity.is_busy());
    assert!(
        compacted
            .events
            .iter()
            .any(|event| matches!(event, Event::Status { busy: true, .. }))
    );
    let dispatched = adapter.prepare_queued_turn().unwrap();
    assert_eq!(dispatched.writes[0]["type"], "prompt");
    assert_eq!(dispatched.writes[0]["message"], "After compaction");

    // A prompt queued during idle compaction dispatches once compaction ends.
    let mut idle_compact = Omp {
        ready: true,
        started: true,
        session_id: Some("session".into()),
        ..Omp::default()
    };
    idle_compact
        .receive(json!({"type": "auto_compaction_start"}))
        .unwrap();
    let queued = queue_prompt(&mut idle_compact, "Queued during idle compact");
    assert!(queued.writes.is_empty() && queued.prompt_queued);
    idle_compact
        .receive(json!({"type": "auto_compaction_end", "result": {"summary": "Compacted"}}))
        .unwrap();
    assert!(idle_compact.queued_turn_pending());
    let next = idle_compact.prepare_queued_turn().unwrap();
    assert_eq!(next.writes[0]["message"], "Queued during idle compact");

    // Compaction ending while the queue is held leaves the queue held.
    let mut held = working_adapter();
    queue_prompt(&mut held, "Stay held");
    end_failed_turn(&mut held, 2, "API quota exhausted");
    assert!(held.queue.is_held());
    held.receive(json!({"type": "auto_compaction_start"}))
        .unwrap();
    held.receive(json!({"type": "auto_compaction_end", "result": {"summary": "Compacted"}}))
        .unwrap();
    assert!(held.queue.is_held());
    assert!(!held.queued_turn_pending());
    assert!(!held.activity.is_busy());
}

#[test]
fn omp_ordinary_prompt_result_failure_before_agent_start_advances_buffered_queue() {
    let mut adapter = working_adapter();
    queue_prompt(&mut adapter, "First queued");
    queue_prompt(&mut adapter, "Second queued");
    adapter
        .receive(json!({"type": "message_end", "message": {"role": "assistant", "timestamp": 1, "content": [], "stopReason": "stop"}}))
        .unwrap();
    adapter
        .receive(json!({"type": "agent_end", "isTerminal": true}))
        .unwrap();
    let first = adapter.prepare_queued_turn().unwrap();
    let first_id = first.writes[0]["id"].clone();
    adapter.queued_turn_written(held_turn_request(&first));

    // OMP resolves the direct prompt with a non-blocking prompt_result error before agent_start.
    adapter
        .receive(json!({
            "type": "prompt_result",
            "id": first_id,
            "agentInvoked": true,
            "status": "error",
            "error": {"message": "Transient tool failure"}
        }))
        .unwrap();
    assert!(!adapter.queue.is_held());
    assert!(adapter.queued_turn_pending());
    let second = adapter.prepare_queued_turn().unwrap();
    assert_eq!(second.writes[0]["type"], "prompt");
    assert_eq!(second.writes[0]["message"], "Second queued");
}

#[test]
fn omp_external_follow_ups_are_marked_with_agent_so_send_now_stays_disabled_when_buffer_empty() {
    let mut adapter = Omp {
        ready: true,
        started: true,
        ..Omp::default()
    };
    let request = adapter.request("get_state");
    let state = adapter
        .receive(json!({
            "type": "response",
            "command": "get_state",
            "id": request["id"],
            "success": true,
            "data": {
                "sessionId": "session",
                "isStreaming": false,
                "queuedMessages": {"followUp": ["External item"]}
            }
        }))
        .unwrap();
    let mut snapshot = chat::Snapshot {
        ready: true,
        ..Default::default()
    };
    chat::runtime::project_events_for_test(&mut snapshot, state.events);
    assert_eq!(snapshot.queued_messages.len(), 1);
    assert_eq!(snapshot.queued_messages[0].id, "omp-followup-0");
    assert!(!snapshot.queued_messages[0].editable);
    assert_eq!(
        snapshot.queued_messages[0].delivery,
        chat::QueueDelivery::WithAgent
    );
    assert!(!snapshot.send_now_askable());

    // Once a locally buffered prompt is present while idle & held, Send now becomes askable.
    adapter.queue.hold(QueueHold::Other);
    let buffered = queue_prompt(&mut adapter, "Local buffered");
    chat::runtime::project_events_for_test(&mut snapshot, buffered.events);
    assert_eq!(snapshot.queued_messages.len(), 2);
    assert_eq!(
        snapshot.queued_messages[1].delivery,
        chat::QueueDelivery::NextTurn
    );
    assert!(snapshot.send_now_askable());
}

#[test]
fn omp_legacy_managed_run_finishes_on_idle_state_before_advancing_buffered_queue() {
    use crate::notifications::Kind;

    let (mut adapter, run, prompt) = managed_test_prompt();
    assert!(!adapter.supports_prompt_results);
    adapter
        .receive(json!({
            "type": "response",
            "command": "prompt",
            "id": prompt.writes[0]["id"],
            "success": true
        }))
        .unwrap();
    adapter.receive(json!({"type": "agent_start"})).unwrap();
    let queued = queue_prompt(&mut adapter, "Queued after legacy run");
    assert!(queued.writes.is_empty() && queued.prompt_queued);

    let message = json!({
        "role": "assistant",
        "timestamp": 1,
        "content": [{"type": "text", "text": "Done."}],
        "stopReason": "stop"
    });
    adapter
        .receive(json!({"type": "message_end", "message": message}))
        .unwrap();
    let ended = adapter
        .receive(json!({"type": "agent_end", "isTerminal": true, "messages": [message]}))
        .unwrap();
    // Wait for legacy idle confirmation so the managed run is not orphaned.
    assert_eq!(finished_as(&ended, run), None);
    assert!(!adapter.queued_turn_pending());
    assert!(!adapter.queue.is_held());

    let idle = adapter
        .receive(state_reply(&write(&ended, "get_state"), "original"))
        .unwrap();
    assert_eq!(finished_as(&idle, run), Some(Kind::Succeeded));
    assert!(!adapter.queue.is_held());
    assert!(adapter.queued_turn_pending());
    assert!(adapter.activity.is_busy());
    assert_eq!(
        idle.events.last(),
        Some(&Event::Status {
            busy: true,
            detail: "Working".into(),
        })
    );

    let next = adapter.prepare_queued_turn().unwrap();
    assert_eq!(next.writes.len(), 1);
    assert_eq!(next.writes[0]["type"], "prompt");
    assert_eq!(next.writes[0]["message"], "Queued after legacy run");
    adapter.queued_turn_written(held_turn_request(&next));
}

#[test]
fn omp_prompt_queued_while_pre_start_direct_prompt_stops_stays_held_on_resolution() {
    for (answered_abort, resolution) in [
        (
            true,
            json!({"type": "prompt_result", "status": "completed"}),
        ),
        (
            false,
            json!({"type": "prompt_result", "agentInvoked": false}),
        ),
        (
            true,
            json!({
                "type": "prompt_result",
                "agentInvoked": false,
                "status": "error",
                "error": {"message": "Ordinary slash failure"}
            }),
        ),
    ] {
        let mut adapter = Omp {
            ready: true,
            started: true,
            session_id: Some("session".into()),
            ..Omp::default()
        };
        let prompt = adapter
            .command(Command::Prompt {
                text: "First prompt".into(),
                attachments: Vec::new(),
                mode: PromptMode::Send,
            })
            .unwrap();
        let id = prompt.writes[0]["id"].clone();
        adapter
            .receive(json!({
                "type": "response",
                "command": "prompt",
                "id": id,
                "success": true
            }))
            .unwrap();
        let stop = adapter.command(Command::Interrupt).unwrap();
        if answered_abort {
            adapter.receive(abort_reply(&stop.writes[0])).unwrap();
        }
        let queued = queue_prompt(&mut adapter, "Queued during stop");
        assert!(queued.writes.is_empty() && queued.prompt_queued);
        assert!(!adapter.queue.is_held());

        let mut frame = resolution;
        frame["id"] = id;
        let resolved = adapter.receive(frame).unwrap();
        assert!(adapter.queue.is_held());
        assert!(!adapter.queued_turn_pending());
        assert!(!adapter.activity.is_busy());
        assert!(resolved.events.iter().any(|event| matches!(
            event,
            Event::Status {
                busy: false,
                detail
            } if detail == "Ready"
        )));
    }

    let mut adapter = Omp {
        ready: true,
        started: true,
        session_id: Some("session".into()),
        ..Omp::default()
    };
    let prompt = adapter
        .command(Command::Prompt {
            text: "/status".into(),
            attachments: Vec::new(),
            mode: PromptMode::Send,
        })
        .unwrap();
    let id = prompt.writes[0]["id"].clone();
    let _stop = adapter.command(Command::Interrupt).unwrap();
    let queued = queue_prompt(&mut adapter, "Queued while slash stopping");
    assert!(queued.writes.is_empty() && queued.prompt_queued);
    assert!(!adapter.queue.is_held());

    let resolved = adapter
        .receive(json!({
            "type": "response",
            "command": "prompt",
            "id": id,
            "success": true,
            "data": {"agentInvoked": false}
        }))
        .unwrap();
    assert!(adapter.queue.is_held());
    assert!(!adapter.queued_turn_pending());
    assert!(!adapter.activity.is_busy());
    assert!(resolved.events.iter().any(|event| matches!(
        event,
        Event::Status {
            busy: false,
            detail
        } if detail == "Ready"
    )));
}

#[test]
fn prepare_queued_turn_holds_queue_and_keeps_chat_open_when_outcome_fence_fails() {
    const SESSION: &str = "bbbbbbbb-bbbb-4bbb-8bbb-bbbbbbbbbbbb";
    let directory = crate::test_fixture::tempdir().unwrap();
    let root = directory.path().join("outcomes");
    std::fs::write(&root, b"not a directory").unwrap();

    let mut adapter = Omp {
        ready: true,
        started: true,
        session_id: Some(SESSION.into()),
        saved_outcome: Some(saved_outcome::SavedOutcome::new(root.clone(), false)),
        ..Omp::default()
    };
    adapter.receive(json!({"type": "agent_start"})).unwrap();
    let queued = queue_prompt(&mut adapter, "Follow up after save failure");
    assert!(queued.writes.is_empty() && queued.prompt_queued);

    let message = json!({
        "role": "assistant",
        "timestamp": 1,
        "content": [{"type": "text", "text": "Done."}],
        "stopReason": "stop"
    });
    adapter
        .receive(json!({"type": "message_end", "message": message}))
        .unwrap();
    adapter
        .receive(json!({"type": "agent_end", "isTerminal": true, "messages": [message]}))
        .unwrap();
    assert!(adapter.queued_turn_pending());
    assert!(!adapter.queue.is_held());

    let held = adapter.prepare_queued_turn().unwrap();
    assert!(held.held_prompt.is_none());
    assert!(held.writes.is_empty());
    assert!(adapter.queue.is_held());
    assert!(!adapter.queued_turn_pending());
    assert!(!adapter.activity.is_busy());
    assert_eq!(adapter.queue.len(), 1);
    assert_eq!(
        adapter.queue[0].input.preview.text,
        "Follow up after save failure"
    );
    assert!(held.events.iter().any(|event| matches!(
        event,
        Event::Error { message, fatal: false }
            if message.contains("Could not save the previous Oh My Pi turn state")
    )));
    assert!(held.events.iter().any(|event| matches!(
        event,
        Event::Capabilities(caps) if caps.queue_holds && caps.queue_start && caps.queue_remove
    )));
    assert!(held.events.iter().any(|event| matches!(
        event,
        Event::QueueChanged(messages)
            if messages.len() == 1 && messages[0].text == "Follow up after save failure"
    )));
    assert!(held.events.iter().any(|event| matches!(
        event,
        Event::Status {
            busy: false,
            detail
        } if detail == "Ready"
    )));

    std::fs::remove_file(&root).unwrap();
    let sent = adapter.command(Command::SendQueuedNow).unwrap();
    assert!(!adapter.queue.is_held());
    assert!(adapter.queue.is_empty());
    assert!(matches!(sent.held_prompt, Some(HeldPrompt::Turn(_))));
    assert_eq!(sent.writes.len(), 1);
    assert_eq!(sent.writes[0]["type"], "prompt");
    assert_eq!(sent.writes[0]["message"], "Follow up after save failure");
}
