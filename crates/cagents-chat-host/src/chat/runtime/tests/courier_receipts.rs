//! Replay one offline provider echo while a rollback-journal writer owns
//! the receipts. The first SQLite open synchronizes the overlap.
use super::*;
use crate::agent_execution::mailbox::{DeliveredFrames, FramedPrompt, Message, Party, Seal, State};
use crate::model::{MessageId, TerminalId};
use std::{ffi::CString, fs::File, os::unix::ffi::OsStrExt, path::Path};

const ITEM: &str = "courier-echo";
const TRANSFER_PREVIEW: &str = "Transfer the buffered preview";
const RECEIPTS_DB: &str = "frames.sqlite3";

fn user_item(id: String, text: String) -> Item {
    Item {
        id,
        role: Role::User,
        content: ItemContent::Text {
            text,
            thinking: false,
            phase: Default::default(),
        },
        started_at: None,
        at: None,
    }
}

#[derive(Clone, Copy)]
enum EchoMode {
    Ordinary,
    BufferedPreview,
}

struct EchoPrompt {
    mode: EchoMode,
    preview: Option<crate::chat::notification::Preview>,
    echoes: usize,
}

fn echo_id(index: usize) -> String {
    if index == 0 {
        ITEM.into()
    } else {
        format!("{ITEM}-{index}")
    }
}

impl Adapter for EchoPrompt {
    fn initialize(&mut self) -> Result<Step, String> {
        Ok(Step {
            events: vec![
                Event::LatestHistory {
                    items: (0..400)
                        .map(|i| user_item(format!("history-{i}"), "Earlier work. ".repeat(110)))
                        .collect(),
                    has_earlier: false,
                    unfetched: None,
                },
                Event::Ready(true),
            ],
            ..Step::default()
        })
    }

    fn command(&mut self, command: Command) -> Result<Step, String> {
        let text = match command {
            Command::Prompt { text, .. } => text,
            Command::Interrupt => return Ok(turn_ended()),
            _ => return Err("expected one fixture prompt".into()),
        };
        Ok(Step {
            writes: vec![json!({ "text": text })],
            ..Step::default()
        })
    }

    fn receive(&mut self, frame: Value) -> Result<Step, String> {
        let text = frame["text"].as_str().ok_or("missing fixture prompt")?;
        if text == TRANSFER_PREVIEW {
            return Ok(Step {
                notification_preview: self.preview.take(),
                ..Step::default()
            });
        }
        let first = self.echoes;
        self.echoes += 1;
        if matches!(self.mode, EchoMode::BufferedPreview) {
            let mut preview = crate::chat::notification::Preview::default();
            preview.observe(&Event::Item(user_item(echo_id(first), text.into())));
            preview.observe(&Event::TextDelta {
                id: "buffered-answer".into(),
                role: Role::Assistant,
                thinking: false,
                delta: "Buffered answer.".into(),
            });
            self.preview = Some(preview);
        }
        Ok(Step {
            events: vec![
                Event::Item(user_item(echo_id(first), text.into())),
                Event::Status {
                    busy: false,
                    detail: String::new(),
                },
            ],
            ..Step::default()
        })
    }
}

fn recorded_receipt_spec(
    root: &Path,
    body: String,
    messages: usize,
) -> (ProcessSpec, TerminalId, String) {
    let path = root.join(RECEIPTS_DB);
    File::create(&path).unwrap();
    let receipts = Arc::new(DeliveredFrames::open(&path, Duration::from_secs(1)).unwrap());
    let seal = Seal::new([14; 32]);
    let terminal = TerminalId::new();
    let message = Message {
        id: MessageId::new(),
        from: Party::user(),
        to: Party::user(),
        reply_to: None,
        body,
        wait_until_ms: None,
        state: State::Pending,
        created_ms: 0,
    };
    let prompt = FramedPrompt::batch(std::iter::repeat_n(&message, messages), 0);
    receipts
        .record(terminal, &prompt.evidence(&seal, terminal))
        .unwrap();
    let mut spec = json_lines_spec(Vec::new(), "/bin/cat");
    spec.working_directory = root.to_owned();
    spec.followed = true;
    spec.messages = Some(Arc::new(
        receipts
            .recognizer(&seal, vec![terminal])
            .delegate_to_retained_owner()
            .into_recognizer(),
    ));
    (spec, terminal, prompt.text)
}

struct Replay {
    handle: LocalHandle,
    changed: crossbeam_channel::Receiver<()>,
    terminal: TerminalId,
    writer: rusqlite::Connection,
    actor_lookup: File,
    text: String,
    _root: tempfile::TempDir,
}

impl Replay {
    fn new(body: String, messages: usize) -> Self {
        Self::with_mode(body, messages, EchoMode::Ordinary)
    }

    fn with_mode(body: String, messages: usize, mode: EchoMode) -> Self {
        let root = tempfile::tempdir().unwrap();
        let (spec, terminal, text) = recorded_receipt_spec(root.path(), body, messages);
        let path = root.path().join(RECEIPTS_DB);
        let mut adapter = EchoPrompt {
            mode,
            preview: None,
            echoes: 0,
        };
        let mut initial = adapter.initialize().unwrap();
        let store = preflight(&spec, &mut initial).unwrap();
        let (notify, changed) = crossbeam_channel::unbounded();
        let handle = LocalHandle::start(
            spec,
            Box::new(adapter),
            initial,
            store,
            None,
            move |update| {
                if matches!(update, Update::RecordChanged) {
                    let _ = notify.send(());
                }
            },
        )
        .unwrap();
        let baseline = handle.snapshot(None).unwrap();
        assert!(baseline.has_earlier);
        assert!(!baseline.items.is_empty());
        handle.presentation(terminal, None).unwrap();

        let writer = rusqlite::Connection::open(&path).unwrap();
        writer.execute_batch("BEGIN EXCLUSIVE").unwrap();
        let actor_lookup = watch_open(&path);
        Self {
            handle,
            changed,
            terminal,
            writer,
            actor_lookup,
            text,
            _root: root,
        }
    }

    fn echo_while_locked(&mut self) {
        self.send(&self.text);
        let mut ready = libc::pollfd {
            fd: self.actor_lookup.as_raw_fd(),
            events: libc::POLLIN,
            revents: 0,
        };
        // SAFETY: ready names one live inotify descriptor.
        assert_eq!(unsafe { libc::poll(&mut ready, 1, 5_000) }, 1);
        self.actor_lookup.read_exact(&mut [0; 16]).unwrap();
    }

    fn send(&self, text: &str) {
        self.handle
            .command(Command::Prompt {
                text: text.into(),
                mode: crate::chat::PromptMode::Send,
                attachments: Vec::new(),
            })
            .unwrap();
    }
}

impl Drop for Replay {
    fn drop(&mut self) {
        let _ = self.writer.execute_batch("ROLLBACK");
        let _ = self.handle.close();
    }
}

fn watch_open(path: &Path) -> File {
    let path = CString::new(path.as_os_str().as_bytes()).unwrap();
    // SAFETY: inotify_init1 returns a new owned descriptor, or an error.
    let fd = unsafe { libc::inotify_init1(libc::IN_CLOEXEC) };
    assert!(fd >= 0);
    // SAFETY: the successful call returned a descriptor owned by this test.
    let file = unsafe { File::from_raw_fd(fd) };
    // SAFETY: path is NUL-terminated and fd is held by file.
    assert!(unsafe { libc::inotify_add_watch(fd, path.as_ptr(), libc::IN_OPEN) } >= 0);
    file
}

#[test]
fn replays_a_90_ms_receipt_lock_against_a_populated_transcript() {
    let mut fixture = Replay::new("Release approved.".into(), 1);
    fixture.echo_while_locked();
    let open = Instant::now();
    thread::scope(|scope| {
        let (sender, received) = crossbeam_channel::bounded(1);
        let handle = &fixture.handle;
        let terminal = fixture.terminal;
        scope.spawn(move || {
            let start = Instant::now();
            let read = handle.presentation(terminal, None);
            sender.send((start.elapsed(), read.is_some())).unwrap();
        });
        thread::sleep(Duration::from_millis(90));
        fixture.writer.execute_batch("ROLLBACK").unwrap();
        let held = open.elapsed();
        let (read, served) = received.recv().unwrap();
        assert!(served);
        eprintln!("Exclusive overlap: {held:.2?}. Transcript presentation: {read:.2?}.");
    });
    until(&fixture.handle, |snapshot| {
        snapshot.items.iter().any(|item| {
            item.id == ITEM
                && matches!(&item.content,
            ItemContent::Delivery { body, .. } if body == "Release approved.")
        })
    });
}

#[test]
fn retries_a_timed_out_receipt_in_place_and_invalidates_raw_copy() {
    let body = "Release approved. ".repeat(3_000).trim_end().to_owned();
    let mut fixture = Replay::new(body.clone(), 3);
    fixture.echo_while_locked();
    assert!(
        fixture.handle.0.store.try_lock().is_ok(),
        "receipt lookup held Store"
    );
    let raw = until(&fixture.handle, |snapshot| {
        snapshot.items.iter().any(|item| item.id == ITEM)
    });
    let index = raw.items.iter().position(|item| item.id == ITEM).unwrap();
    let item = &raw.items[index];
    assert!(matches!(item.content, ItemContent::Text { .. }));
    let source = raw.text_copy_sources.conversation[index].as_ref().unwrap();
    assert!(fixture.handle.text_copy(source, 0).is_ok());
    fixture.handle.check_update_readiness().unwrap();
    // Start following before the replacement. It must be published as a
    // change to the same item even without a provider replay or user input.
    let (unread, _) = fixture.handle.unread(&[]).unwrap();
    assert!(
        unread
            .items
            .iter()
            .any(|item| item.id == ITEM && matches!(item.content, ItemContent::Text { .. }))
    );
    fixture.writer.execute_batch("ROLLBACK").unwrap();
    fixture
        .changed
        .recv_timeout(Duration::from_secs(5))
        .unwrap();
    let repaired = until(&fixture.handle, |snapshot| {
        snapshot
            .items
            .iter()
            .any(|item| item.id == ITEM && matches!(item.content, ItemContent::Delivery { .. }))
    });
    assert!(repaired.generation > raw.generation);
    let repaired = repaired.items.iter().find(|item| item.id == ITEM).unwrap();
    assert_eq!(
        (repaired.started_at, repaired.at),
        (item.started_at, item.at)
    );
    assert!(fixture.handle.text_copy(source, 0).is_err());
    let (unread, _) = fixture.handle.unread(&[]).unwrap();
    assert!(unread.items.iter().any(|item| item.id == ITEM
        && matches!(&item.content,
        ItemContent::Delivery { body: received, summary, .. } if summary.contains("3 messages") && received.matches(&body).count() == 3)));
}

#[test]
fn receipt_retry_backs_off_on_stalls_and_resets_on_progress() {
    let mut retries = ReceiptRetries::default();
    retries.defer([ITEM.into()]);
    let first = retries.at.unwrap();
    let mut now = first;
    for seconds in [2, 4, 8, 16, 32, 32] {
        retries.reschedule(now, true);
        let deadline = now + Duration::from_secs(seconds);
        assert_eq!(retries.at, Some(deadline));
        assert_eq!(retries.poll_timeout(-1, now), seconds as i32 * 1000);
        assert_eq!(retries.poll_timeout(50, now), 50);
        assert_eq!(
            retries.poll_timeout(-1, deadline - Duration::from_nanos(1)),
            1
        );
        assert_eq!(retries.poll_timeout(-1, deadline), 0);
        retries.defer(["new-contended-item".into()]);
        assert_eq!(retries.at, Some(deadline), "new receipts keep the backoff");
        now = deadline;
    }
    let now = now - ReceiptRetries::MAX_INTERVAL;
    retries.observe_lookup(ReceiptLookup::default(), now);
    assert_eq!(retries.poll_timeout(-1, now), 32_000);
    retries.observe_lookup(
        ReceiptLookup {
            succeeded: true,
            ..Default::default()
        },
        now,
    );
    assert_eq!(retries.poll_timeout(-1, now), 0);
    assert!(retries.pending.contains(ITEM));
    retries.reschedule(now, true);
    assert_eq!(retries.at, Some(now + Duration::from_secs(2)));
    retries.reschedule(now, false);
    assert_eq!(retries.at, Some(now + Duration::from_secs(1)));
    retries.pending.clear();
    retries.reschedule(now, false);
    assert_eq!(retries.at, None);
    assert_eq!(retries.poll_timeout(-1, now), -1);
}

#[test]
fn a_receipt_replacement_reports_when_the_store_keeps_the_existing_row() {
    let mut store = Store::new().unwrap();
    let mut recognized = user_item(ITEM.into(), String::new());
    recognized.content = ItemContent::Delivery {
        kind: crate::chat::DeliveryKind::Message,
        from: "Release notes".into(),
        sender: String::new(),
        summary: String::new(),
        body: "Release approved.".into(),
    };
    assert!(
        !store
            .replace_recognized_receipt(recognized.clone())
            .unwrap()
    );
    store
        .put(user_item(ITEM.into(), "raw".into()), false)
        .unwrap();
    assert!(
        store
            .replace_recognized_receipt(recognized.clone())
            .unwrap()
    );
    store.window().unwrap();
    assert!(!store.replace_recognized_receipt(recognized).unwrap());
    assert!(!store.dirty);
}

#[test]
fn buffered_notification_preview_reuses_the_cached_courier_classification() {
    let fixture = Replay::with_mode("Release approved.".into(), 1, EchoMode::BufferedPreview);
    fixture.writer.execute_batch("ROLLBACK").unwrap();
    fixture.send(&fixture.text);
    let attributed = until(&fixture.handle, |snapshot| {
        snapshot
            .items
            .iter()
            .any(|item| item.id == ITEM && matches!(item.content, ItemContent::Delivery { .. }))
    });
    let topic = attributed.notification_preview.conversation(None);
    assert!(topic.starts_with("Message from you"), "{topic}");

    fixture.writer.execute_batch("BEGIN EXCLUSIVE").unwrap();
    // A later provider frame transfers the earlier observation. Its topic
    // must still be attributed even though a second receipt lookup would fail.
    fixture.send(TRANSFER_PREVIEW);
    let buffered = until(&fixture.handle, |snapshot| {
        snapshot
            .notification_preview
            .response(None, crate::notifications::Kind::Succeeded)
            == "Buffered answer."
    });
    assert_eq!(buffered.notification_preview.conversation(None), topic);
}

#[test]
fn a_pending_buffered_notification_gets_its_sender_when_the_receipt_is_repaired() {
    let mut fixture = Replay::with_mode("Release approved.".into(), 1, EchoMode::BufferedPreview);
    fixture.send("Earlier topic");
    until(&fixture.handle, |snapshot| {
        snapshot.notification_preview.conversation(None) == "Earlier topic"
    });
    fixture.echo_while_locked();
    fixture.send(TRANSFER_PREVIEW);
    let pending = until(&fixture.handle, |snapshot| {
        snapshot
            .notification_preview
            .response(None, crate::notifications::Kind::Succeeded)
            == "Buffered answer."
    });
    assert_eq!(
        pending.notification_preview.conversation(None),
        "Message awaiting verification"
    );
    fixture.writer.execute_batch("ROLLBACK").unwrap();
    let repaired = until(&fixture.handle, |snapshot| {
        snapshot
            .notification_preview
            .conversation(None)
            .starts_with("Message from you")
    });
    assert_eq!(
        repaired
            .notification_preview
            .response(None, crate::notifications::Kind::Succeeded),
        "Buffered answer."
    );
}

#[test]
fn a_receipt_repair_preserves_a_newer_user_topic() {
    let mut fixture = Replay::new("Release approved.".into(), 1);
    fixture.echo_while_locked();
    fixture.send("Next question");
    until(&fixture.handle, |snapshot| {
        snapshot.notification_preview.conversation(None) == "Next question"
    });
    fixture.writer.execute_batch("ROLLBACK").unwrap();
    let repaired = until(&fixture.handle, |snapshot| {
        snapshot
            .items
            .iter()
            .any(|item| matches!(item.content, ItemContent::Delivery { .. }))
    });
    assert_eq!(
        repaired.notification_preview.conversation(None),
        "Next question"
    );
}

const EXIT_ITEMS: usize = store::WINDOW_ITEMS + 1;

fn exit_with_pending_receipts(writes_remain_locked: bool) -> LocalHandle {
    let root = tempfile::tempdir().unwrap();
    let (spec, _, text) = recorded_receipt_spec(root.path(), "Release approved.".into(), 1);
    let writer = rusqlite::Connection::open(root.path().join(RECEIPTS_DB)).unwrap();
    writer.execute_batch("BEGIN EXCLUSIVE").unwrap();
    let mut initial = Step {
        events: vec![Event::LatestHistory {
            items: (0..EXIT_ITEMS)
                .map(|index| user_item(echo_id(index), text.clone()))
                .collect(),
            has_earlier: false,
            unfetched: None,
        }],
        ..Step::default()
    };
    let store = preflight(&spec, &mut initial).unwrap();
    assert_eq!(store.startup_receipt_retries.len(), EXIT_ITEMS);
    if !writes_remain_locked {
        writer.execute_batch("ROLLBACK").unwrap();
    }
    // After preflight the actor consumes this error before its regular retry
    // loop, so only teardown can repair the stored pending receipts.
    initial.events.push(Event::Error {
        message: "Fixture provider stopped at startup".into(),
        fatal: true,
    });
    let adapter = EchoPrompt {
        mode: EchoMode::Ordinary,
        preview: None,
        echoes: 0,
    };
    let handle = LocalHandle::start(spec, Box::new(adapter), initial, store, None, |_| {}).unwrap();
    handle.close().unwrap();
    assert!(handle.is_completed());
    handle
}

#[test]
fn exit_repairs_more_than_one_batch_of_pending_receipts() {
    let handle = exit_with_pending_receipts(false);
    let mut store = handle.0.store.lock().unwrap();
    let reader = store.reader().unwrap();
    assert_eq!(reader.receipt_reads.load(Ordering::Relaxed), 2);
    for index in 0..EXIT_ITEMS {
        let id = echo_id(index);
        assert!(store.recognized_receipt_content(&id).is_some(), "{id}");
    }
}

#[test]
fn exit_tries_only_one_batch_when_receipts_remain_locked() {
    let handle = exit_with_pending_receipts(true);
    let mut store = handle.0.store.lock().unwrap();
    let reader = store.reader().unwrap();
    assert_eq!(reader.receipt_reads.load(Ordering::Relaxed), 1);
    assert!(store.recognized_receipt_content(ITEM).is_none());
}
