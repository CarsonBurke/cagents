//! Replay one offline provider echo while a rollback-journal writer owns
//! the receipts. The first SQLite open synchronizes the overlap.
use super::*;
use crate::agent_execution::mailbox::{DeliveredFrames, FramedPrompt, Message, Party, Seal, State};
use crate::model::{MessageId, TerminalId};
use std::{ffi::CString, fs::File, os::unix::ffi::OsStrExt, path::Path};

const ITEM: &str = "courier-echo";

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

struct EchoPrompt;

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
        let Command::Prompt { text, .. } = command else {
            return Err("expected one fixture prompt".into());
        };
        Ok(Step {
            writes: vec![json!({ "text": text })],
            ..Step::default()
        })
    }

    fn receive(&mut self, frame: Value) -> Result<Step, String> {
        let text = frame["text"].as_str().ok_or("missing fixture prompt")?;
        Ok(Step {
            events: vec![
                Event::Item(user_item(ITEM.into(), text.into())),
                Event::Status {
                    busy: false,
                    detail: String::new(),
                },
            ],
            ..Step::default()
        })
    }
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
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("frames.sqlite3");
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
        spec.working_directory = root.path().to_owned();
        spec.followed = true;
        spec.messages = Some(Arc::new(
            receipts
                .recognizer(&seal, vec![terminal])
                .delegate_to_retained_owner()
                .into_recognizer(),
        ));
        let mut adapter = EchoPrompt;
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
            text: prompt.text,
            _root: root,
        }
    }

    fn echo_while_locked(&mut self) {
        self.handle
            .command(Command::Prompt {
                text: self.text.clone(),
                mode: crate::chat::PromptMode::Send,
                attachments: Vec::new(),
            })
            .unwrap();
        let mut ready = libc::pollfd {
            fd: self.actor_lookup.as_raw_fd(),
            events: libc::POLLIN,
            revents: 0,
        };
        // SAFETY: ready names one live inotify descriptor.
        assert_eq!(unsafe { libc::poll(&mut ready, 1, 5_000) }, 1);
        self.actor_lookup.read_exact(&mut [0; 16]).unwrap();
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
