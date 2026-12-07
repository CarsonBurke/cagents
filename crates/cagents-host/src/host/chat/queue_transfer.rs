use super::{ClientId, error, retryable_unavailable};
use crate::{
    chat::{ExitedQueue, Session},
    fs_safety::{self, Root},
    model::{BootId, TerminalId},
    terminal_ipc::{
        EXITED_QUEUE_PAGE_BYTES, ExitedQueuePage, FrameError, MAX_EXITED_QUEUE_BYTES,
        ProtocolError, read_frame, write_frame,
    },
};
use sha2::{Digest, Sha256};
use std::{
    collections::{BTreeMap, BTreeSet},
    ffi::OsStr,
    fs::{self, File},
    io::{self, Read, Seek, Write},
    os::unix::fs::{FileExt, MetadataExt},
    path::{Path, PathBuf},
    sync::Mutex,
    time::{Duration, Instant, SystemTime},
};
use uuid::Uuid;

/// Bound the bytes retained across connections independently of any provider's
/// per-queue limit. Completed, disconnected and superseded transfers release
/// their buffers. Later reads or starts also reclaim timed-out transfers.
const MAX_PENDING_BYTES: usize = 108 * 1024 * 1024;
const PAGE_TIMEOUT: Duration = Duration::from_secs(120);

#[derive(Default)]
pub(in crate::host) struct Transfers {
    active: BTreeMap<ClientId, Transfer>,
}

struct Transfer {
    source: TerminalId,
    receipt: Uuid,
    bytes: Vec<u8>,
    next: usize,
    expires: Instant,
}

impl Transfer {
    fn page(&mut self, now: Instant) -> ExitedQueuePage {
        let offset = self.next;
        self.next = (offset + EXITED_QUEUE_PAGE_BYTES).min(self.bytes.len());
        self.expires = now + PAGE_TIMEOUT;
        ExitedQueuePage {
            receipt: self.receipt,
            total: self.bytes.len() as u32,
            offset: offset as u32,
            bytes: self.bytes[offset..self.next].to_vec(),
        }
    }
}

pub(super) fn encode(queue: &ExitedQueue) -> Result<Vec<u8>, ProtocolError> {
    let size = postcard::experimental::serialized_size(queue)
        .map_err(|_| error("Could not encode the retired input queue"))?;
    if size > MAX_EXITED_QUEUE_BYTES {
        return Err(error("The retired input queue exceeds its replay limit"));
    }
    let mut bytes = Vec::new();
    bytes
        .try_reserve_exact(size)
        .map_err(|_| retryable_unavailable("Could not allocate the retired input queue"))?;
    bytes.resize(size, 0);
    postcard::to_slice(queue, &mut bytes)
        .map_err(|_| error("Could not encode the retired input queue"))?;
    Ok(bytes)
}

impl Transfers {
    pub(in crate::host) fn remove(&mut self, client: ClientId) {
        self.active.remove(&client);
    }

    pub(super) fn begin(
        &mut self,
        client: ClientId,
        source: TerminalId,
        bytes: Vec<u8>,
        now: Instant,
    ) -> Result<ExitedQueuePage, ProtocolError> {
        self.remove(client);
        self.active.retain(|_, transfer| transfer.expires > now);
        let mut transfer = Transfer {
            source,
            receipt: Uuid::new_v4(),
            bytes,
            next: 0,
            expires: now,
        };
        if transfer.bytes.len() > EXITED_QUEUE_PAGE_BYTES
            && self
                .active
                .values()
                .map(|other| other.bytes.len())
                .sum::<usize>()
                + transfer.bytes.len()
                > MAX_PENDING_BYTES
        {
            return Err(retryable_unavailable(
                "Other retired input queues are still transferring. Retry shortly",
            ));
        }
        let page = transfer.page(now);
        if transfer.next < transfer.bytes.len() {
            self.active.insert(client, transfer);
        }
        Ok(page)
    }

    pub(super) fn read(
        &mut self,
        client: ClientId,
        source: TerminalId,
        receipt: Uuid,
        offset: u32,
        now: Instant,
    ) -> Result<ExitedQueuePage, ProtocolError> {
        self.active.retain(|_, transfer| transfer.expires > now);
        let transfer = self.active.get_mut(&client).ok_or_else(|| {
            retryable_unavailable("The retired input queue transfer ended. Retry Resume")
        })?;
        if transfer.source != source
            || transfer.receipt != receipt
            || transfer.next != offset as usize
        {
            return Err(error(
                "The retired input queue page does not match its transfer",
            ));
        }
        let page = transfer.page(now);
        if transfer.next == transfer.bytes.len() {
            self.remove(client);
        }
        Ok(page)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pages_belong_to_one_connection_source_receipt_and_offset() {
        let mut transfers = Transfers::default();
        let now = Instant::now();
        let source = TerminalId::new();
        let bytes = vec![1; EXITED_QUEUE_PAGE_BYTES + 1];
        let first = transfers.begin(1, source, bytes, now).unwrap();
        assert_eq!(first.offset, 0);
        assert_eq!(first.bytes.len(), EXITED_QUEUE_PAGE_BYTES);
        let next = EXITED_QUEUE_PAGE_BYTES as u32;
        for (client, source, receipt, offset) in [
            (2, source, first.receipt, next),
            (1, TerminalId::new(), first.receipt, next),
            (1, source, Uuid::new_v4(), next),
            (1, source, first.receipt, 0),
        ] {
            assert!(
                transfers
                    .read(client, source, receipt, offset, now)
                    .is_err()
            );
        }
        let last = transfers.read(1, source, first.receipt, next, now).unwrap();
        assert_eq!(last.bytes, [1]);
        assert_eq!(last.total, first.total);
        assert!(transfers.read(1, source, first.receipt, next, now).is_err());
    }

    #[test]
    fn the_daemon_rejects_a_queue_page_from_another_daemons_proof() {
        use crate::{
            host::{
                client,
                state::{HostLock, HostState},
            },
            model::HostSessionProof,
            terminal_ipc::{
                ClientEnvelope, ClientRequest, PROTOCOL_VERSION, ProtocolErrorCode, ServerEnvelope,
                ServerMessage, ServerResponse, read_frame, write_frame,
            },
        };
        use std::{os::unix::net::UnixStream, sync::Arc, thread};

        let client_id = 13;
        let source = TerminalId::new();
        let proof = HostSessionProof {
            host_session_id: "queue-transfer".into(),
            boot_id: "fixture-boot".into(),
            host_incarnation: "current-incarnation".into(),
        };
        let mut host = HostState::new(proof.clone());
        let first = host
            .exited_queue_transfers
            .begin(
                client_id,
                source,
                vec![1; EXITED_QUEUE_PAGE_BYTES * 2 + 1],
                Instant::now(),
            )
            .unwrap();
        let host = Arc::new(HostLock::new(host));
        let (mut request_stream, server_stream) = UnixStream::pair().unwrap();
        request_stream
            .set_read_timeout(Some(Duration::from_secs(5)))
            .unwrap();
        let worker = thread::spawn(move || client::serve(server_stream, client_id, host));
        let mut request = |request_id, proof, request| {
            write_frame(
                &mut request_stream,
                &ClientEnvelope {
                    version: PROTOCOL_VERSION,
                    request_id,
                    proof,
                    request,
                },
            )
            .unwrap();
            let reply: ServerEnvelope = read_frame(&mut request_stream).unwrap().unwrap();
            assert_eq!(reply.request_id, Some(request_id));
            reply.message
        };
        assert!(matches!(
            request(
                1,
                None,
                ClientRequest::Connect {
                    expected_host: None,
                    resume: Vec::new(),
                }
            ),
            ServerMessage::Response {
                response: ServerResponse::Connected { .. }
            }
        ));
        let read = |offset| ClientRequest::ChatReadExitedQueuePage {
            source,
            receipt: first.receipt,
            offset: offset as u32,
        };
        assert!(matches!(
            request(
                2,
                Some(proof.clone()),
                read(EXITED_QUEUE_PAGE_BYTES)
            ),
            ServerMessage::Response { response: ServerResponse::ChatExitedQueuePage { source: actual, page } }
                if actual == source && page.offset == EXITED_QUEUE_PAGE_BYTES as u32
        ));
        assert!(matches!(
            request(
                3,
                Some(HostSessionProof {
                    host_incarnation: "different-incarnation".into(),
                    ..proof
                }),
                read(EXITED_QUEUE_PAGE_BYTES * 2)
            ),
            ServerMessage::Error(ProtocolError {
                code: ProtocolErrorCode::ProofMismatch,
                ..
            })
        ));
        drop(request_stream);
        worker.join().unwrap();
    }

    #[test]
    fn reconnect_recovers_the_prior_exact_queue_while_its_replacement_runs() {
        use crate::{
            chat::{
                QueuedMessage,
                client::{ClientHandle, Wake},
            },
            control::ControlClient,
            host::{
                chat::tests::{
                    completion_wake_host, completion_wake_record, direct_completion_actor,
                },
                client,
            },
            model::ChatDraftModel,
            terminal_ipc::{
                ClientEnvelope, ClientRequest, PROTOCOL_VERSION, ServerEnvelope, ServerMessage,
                ServerResponse, read_frame, write_frame,
            },
        };
        use std::{os::unix::net::UnixStream, sync::Arc, thread};

        let root = tempfile::tempdir_in("/var/tmp").unwrap();
        let host = completion_wake_host();
        let id = TerminalId::new();
        let replacement = Uuid::new_v4();
        let (handle, launch) = direct_completion_actor("exec /bin/cat", root.path(), |_| {});
        let original = completion_wake_record(&host, id, replacement, handle.clone(), launch);
        let (source, archive) = {
            let mut state = host.lock().unwrap();
            state.exited_queue_archive =
                Arc::new(Archive::new(root.path(), state.proof().boot_id.clone()));
            (
                state.chats[&id].current_session(),
                Arc::clone(&state.exited_queue_archive),
            )
        };
        let execution = Uuid::new_v4();
        let message = QueuedMessage {
            id: "prior-input".into(),
            text: "The previous provider died while this was held.".into(),
            editable: true,
            delivery: Default::default(),
            attachments: vec![],
        };
        let queue = ExitedQueue {
            messages: vec![message.clone()],
            account_scope: None,
            confirmed_session: source.launch.session_id.clone(),
        };
        archive
            .retain(
                original.clone(),
                source.clone(),
                execution,
                crate::chat::exited_queue_fingerprint([message.id.as_str()]),
                &encode(&queue).unwrap(),
            )
            .unwrap();
        let connect = |id| {
            let (window, daemon) = UnixStream::pair().unwrap();
            let host = Arc::clone(&host);
            (
                window,
                thread::spawn(move || client::serve(daemon, id, host)),
            )
        };
        // Lose a window after it read the bytes but before its save/ACK.
        let (window, worker) = connect(91);
        let mut lost = ControlClient::from_stream(window).unwrap();
        assert_eq!(
            lost.read_exited_chat_queue(original).unwrap(),
            Some(queue.clone())
        );
        drop(lost);
        worker.join().unwrap();

        // Normal attachment ignores a stale draft preference. It may still
        // return the hosted descriptor but must not announce a prior receipt.
        let mut altered = source.clone();
        altered.launch.draft_model = Some(Box::new(ChatDraftModel {
            session: id,
            provider: source.launch.provider,
            model: Some("stale-draft-choice".into()),
            reasoning: None,
        }));
        let (mut window, worker) = connect(94);
        window
            .set_read_timeout(Some(Duration::from_secs(5)))
            .unwrap();
        for (request_id, proof, request) in [
            (
                1,
                None,
                ClientRequest::Connect {
                    expected_host: None,
                    resume: Vec::new(),
                },
            ),
            (
                2,
                source.proof.clone(),
                ClientRequest::ChatAttach { session: altered },
            ),
        ] {
            write_frame(
                &mut window,
                &ClientEnvelope {
                    version: PROTOCOL_VERSION,
                    request_id,
                    proof,
                    request,
                },
            )
            .unwrap();
            let reply: ServerEnvelope = read_frame(&mut window).unwrap().unwrap();
            assert_eq!(reply.request_id, Some(request_id));
            assert!(matches!(
                reply.message,
                ServerMessage::Response {
                    response: ServerResponse::Connected { .. }
                        | ServerResponse::ChatAttached { .. }
                }
            ));
        }
        drop(window);
        worker.join().unwrap();

        let (window, worker) = connect(92);
        let (send, receive) = crossbeam_channel::bounded(1);
        let native = ClientHandle::fixture_restore_on(window, source.clone(), move |wake| {
            if let Wake::CompletedQueue {
                source,
                messages,
                current,
            } = wake
            {
                let _ = send.try_send((*source, messages, current));
            }
        })
        .unwrap();
        assert_eq!(
            receive.recv_timeout(Duration::from_secs(5)).unwrap(),
            (source.clone(), vec![message.clone()], false)
        );

        let (window, history_worker) = connect(93);
        let mut history = ControlClient::from_stream(window).unwrap();
        let mut mismatch = source.clone();
        mismatch
            .launch
            .recipe
            .arguments
            .push("different exact launch".into());
        assert!(history.read_exited_chat_queue(mismatch).unwrap().is_none());
        assert_eq!(
            history.read_exited_chat_queue(source.clone()).unwrap(),
            Some(queue)
        );
        history
            .commit_exited_chat_queue(source.clone(), vec!["different-id".into()])
            .unwrap();
        assert!(matches!(
            archive.read(&source, Some(execution)).unwrap(),
            ReceiptLookup::Found(_)
        ));
        history
            .commit_exited_chat_queue(source.clone(), vec![message.id])
            .unwrap();
        assert!(history.read_exited_chat_queue(source).unwrap().is_none());
        assert_eq!(archive.state.lock().unwrap().bytes, 0);
        assert_eq!(
            host.lock().unwrap().chats[&id].execution_instance,
            replacement
        );
        assert!(!handle.is_completed());
        drop(history);
        history_worker.join().unwrap();
        drop(native);
        worker.join().unwrap();
        handle.close().unwrap();
    }

    #[test]
    fn a_lost_close_reply_does_not_make_the_exact_receipt_unreadable() {
        use crate::{
            agent::Provider,
            chat::{Launch, Session},
            host::state::{HostLock, HostState},
            model::{HostSessionProof, LaunchRecipe},
            terminal_ipc::ProtocolErrorCode,
        };
        use std::sync::Arc;

        let proof = HostSessionProof {
            host_session_id: "completed-archive".into(),
            boot_id: "test-boot".into(),
            host_incarnation: "current".into(),
        };
        let source = Session {
            id: TerminalId::new(),
            launch: Launch {
                provider: Provider::Antigravity,
                session_id: Some("ended-thread".into()),
                recipe: LaunchRecipe {
                    program: "offline-provider".into(),
                    arguments: vec![],
                    working_directory: "/".into(),
                    environment: Default::default(),
                    unset_environment: Default::default(),
                },
                draft_model: None,
            },
            proof: Some(proof.clone()),
            terminal: None,
            owned_codex_listener: None,
            native_continuity: Default::default(),
        };
        let execution = Uuid::new_v4();
        let queue = ExitedQueue {
            messages: vec![crate::chat::QueuedMessage {
                id: "held-before-exit".into(),
                text: "Keep this after the original socket closes. ".repeat(1024),
                editable: true,
                delivery: Default::default(),
                attachments: vec![],
            }],
            account_scope: None,
            confirmed_session: source.launch.session_id.clone(),
        };
        let root = tempfile::tempdir_in("/var/tmp").unwrap();
        let mut state = HostState::new(proof.clone());
        let archive = Arc::new(Archive::new(root.path(), proof.boot_id.clone()));
        state.exited_queue_archive = Arc::clone(&archive);
        let host = Arc::new(HostLock::new(state));
        archive
            .retain(
                source.clone(),
                source.clone(),
                execution,
                crate::chat::exited_queue_fingerprint(["held-before-exit"]),
                &encode(&queue).unwrap(),
            )
            .unwrap();
        // The old connection and its record are gone. A new connection reads
        // the exact completed source without depending on the Close reply.
        let recovered = super::super::completed_queue_page(&host, 7, &source, Some(execution))
            .unwrap()
            .unwrap();
        assert_eq!(
            postcard::from_bytes::<ExitedQueue>(&recovered.bytes).unwrap(),
            queue
        );
        // A late completion wake can still name the old execution even when
        // the daemon has installed a different worker at the same pane ID.
        host.lock().unwrap().chats.insert(
            source.id,
            super::super::Record {
                execution_instance: Uuid::new_v4(),
                console_recipe: None,
                paired_terminal: None,
                session: source.clone(),
                handle: crate::chat::runtime::Handle::fixture_failed_remote(),
                source_process: None,
                subscribers: Default::default(),
                observations: Default::default(),
                completion_observed: false,
                returning_terminal: false,
            },
        );
        let prior = super::super::completed_queue_page(&host, 7, &source, Some(execution))
            .unwrap()
            .unwrap();
        assert_eq!(
            postcard::from_bytes::<ExitedQueue>(&prior.bytes).unwrap(),
            queue
        );
        host.lock().unwrap().remove_chat(source.id);

        assert!(
            super::super::completed_queue_page(&host, 8, &source, Some(Uuid::new_v4()))
                .unwrap()
                .is_none()
        );
        let mut mismatched = source.clone();
        mismatched.launch.recipe.arguments.push("changed".into());
        assert!(
            super::super::completed_queue_page(&host, 8, &mismatched, None)
                .unwrap()
                .is_none()
        );
        // A delayed acknowledgement for a different set of input IDs
        // must neither reclaim quota nor mark this receipt returned.
        super::super::commit_completed_queue(&host, &source, vec!["older-id".into()]).unwrap();
        assert!(matches!(
            archive.read(&source, Some(execution)).unwrap(),
            ReceiptLookup::Found(_)
        ));
        for _ in 0..2 {
            super::super::commit_completed_queue(&host, &source, vec!["held-before-exit".into()])
                .unwrap();
        }
        assert_eq!(
            archive.read(&source, Some(execution)).unwrap(),
            ReceiptLookup::MissingSource
        );
        assert_eq!(archive.state.lock().unwrap().bytes, 0);
        let mut newer = queue;
        newer.messages[0].id = "new-input".into();
        let newer_execution = Uuid::new_v4();
        let newer_identity = crate::chat::exited_queue_fingerprint(["new-input"]);
        archive.mark_returned(newer_execution);
        let retain_newer = || {
            archive
                .retain(
                    source.clone(),
                    source.clone(),
                    newer_execution,
                    newer_identity,
                    &encode(&newer).unwrap(),
                )
                .unwrap();
        };
        retain_newer();
        assert_eq!(
            archive.read(&source, Some(newer_execution)).unwrap(),
            ReceiptLookup::MissingSource
        );
        archive.forget_resident(newer_execution);
        retain_newer();
        super::super::commit_completed_queue(&host, &source, vec!["held-before-exit".into()])
            .unwrap();
        assert!(matches!(
            archive.read(&source, Some(newer_execution)).unwrap(),
            ReceiptLookup::Found(_)
        ));

        mismatched = source;
        mismatched.proof = Some(HostSessionProof {
            host_incarnation: "foreign".into(),
            ..proof.clone()
        });
        assert_eq!(
            super::super::completed_queue_page(&host, 8, &mismatched, Some(newer_execution))
                .unwrap_err()
                .code,
            ProtocolErrorCode::ProofMismatch
        );
        mismatched.proof = Some(HostSessionProof {
            boot_id: "another-boot".into(),
            ..proof
        });
        assert_eq!(
            super::super::completed_queue_page(&host, 8, &mismatched, None)
                .unwrap_err()
                .code,
            ProtocolErrorCode::ProofMismatch
        );
    }

    fn archived_source() -> Session {
        use crate::{
            agent::Provider,
            chat::Launch,
            model::{HostSessionProof, LaunchRecipe},
        };
        Session {
            id: TerminalId::from_uuid(Uuid::from_u128(1)),
            launch: Launch {
                provider: Provider::Antigravity,
                session_id: None,
                recipe: LaunchRecipe {
                    program: "p".into(),
                    arguments: vec![],
                    working_directory: "/".into(),
                    environment: Default::default(),
                    unset_environment: Default::default(),
                },
                draft_model: None,
            },
            proof: Some(HostSessionProof {
                host_session_id: "h".into(),
                boot_id: "b".into(),
                host_incarnation: "i".into(),
            }),
            terminal: None,
            owned_codex_listener: None,
            native_continuity: Default::default(),
        }
    }

    #[test]
    fn archive_reloads_only_published_private_receipts_for_this_boot() {
        use std::os::unix::fs::PermissionsExt;

        let root = tempfile::tempdir_in("/var/tmp").unwrap();
        let original = archived_source();
        let boot = original.proof.as_ref().unwrap().boot_id.clone();
        let mut current = original.clone();
        current.launch.session_id = Some("confirmed-offline-thread".into());
        let execution = Uuid::new_v4();
        let bytes = b"opaque queue payload";
        let archive = Archive::new(root.path(), boot.clone());
        archive
            .retain(original.clone(), current.clone(), execution, [1; 32], bytes)
            .unwrap();
        let directory = archive.storage.as_ref().unwrap().directory.clone();
        let path = directory.join(format!("{execution}.receipt"));
        assert_eq!(
            directory.metadata().unwrap().permissions().mode() & 0o777,
            0o700
        );
        assert_eq!(path.metadata().unwrap().permissions().mode() & 0o777, 0o600);
        let interrupted = directory.join(format!("{STAGING_PREFIX}interrupted"));
        fs::write(&interrupted, b"partial").unwrap();
        drop(archive);

        let successor = Archive::new(root.path(), boot);
        for source in [&original, &current] {
            assert_eq!(
                successor.read(source, Some(execution)).unwrap(),
                ReceiptLookup::Found(bytes.to_vec())
            );
            assert_eq!(
                successor.read(source, Some(Uuid::new_v4())).unwrap(),
                ReceiptLookup::MissingExecution
            );
        }
        assert!(!interrupted.exists());
        drop(successor);

        let rebooted = Archive::new(root.path(), BootId::new("different-boot"));
        assert_eq!(
            rebooted.read(&current, Some(execution)).unwrap(),
            ReceiptLookup::MissingSource
        );
        assert!(!path.exists());
    }

    #[test]
    fn archive_v1_receipt_golden_bytes() {
        use std::fmt::Write as _;

        let root = tempfile::tempdir_in("/var/tmp").unwrap();
        let source = archived_source();
        let archive = Archive::new(root.path(), "b".into());
        let execution = Uuid::from_u128(2);
        let bytes = encode(&ExitedQueue {
            messages: vec![crate::chat::QueuedMessage::new("q".into(), "x".into())],
            account_scope: None,
            confirmed_session: None,
        })
        .unwrap();
        archive
            .retain(source.clone(), source.clone(), execution, [3; 32], &bytes)
            .unwrap();
        let path = archive
            .storage
            .as_ref()
            .unwrap()
            .directory
            .join(format!("{execution}.receipt"));
        let mut actual = String::new();
        for byte in fs::read(&path).unwrap() {
            write!(actual, "{byte:02x}").unwrap();
        }
        assert_eq!(
            actual,
            concat!(
                "4341475155455545010000007c10000000000000000000000000000000010301",
                "7000012f00000000010168016201690000001000000000000000000000000000",
                "00000103017000012f0000000001016801620169000000100000000000000000",
                "0000000000000002030303030303030303030303030303030303030303030303",
                "03030303030303030a010171017801010000006c2427def189e527",
                "29b57c9005a356f232a3d73e2edf661ea54be28ad0e548ec",
            )
        );
        let successor = Archive::new(root.path(), "b".into());
        assert_eq!(
            successor.read(&source, Some(execution)).unwrap(),
            ReceiptLookup::Found(bytes)
        );
    }

    #[test]
    fn archive_reaps_corrupt_receipts_and_old_quarantine() {
        let root = tempfile::tempdir_in("/var/tmp").unwrap();
        let source = archived_source();
        let archive = Archive::new(root.path(), "b".into());
        let storage = archive.storage.as_ref().unwrap();
        let good = Uuid::new_v4();
        archive
            .retain(source.clone(), source.clone(), good, [0; 32], b"good")
            .unwrap();
        let damaged: Vec<_> = [0, 1, 2, 3]
            .into_iter()
            .map(|case| {
                let mut other = source.clone();
                other.id = TerminalId::new();
                let receipt = Receipt {
                    original: other.clone(),
                    current: other.clone(),
                    execution: Uuid::new_v4(),
                    queue_identity: [0; 32],
                    size: if case == 3 { usize::MAX } else { 1 },
                };
                let (staged, offset) = storage.stage(&receipt, b"x").unwrap();
                let path = storage
                    .directory
                    .join(format!("{}.receipt", receipt.execution));
                let file = staged.persist(&path).unwrap();
                match case {
                    0 => file.write_all_at(&[0], RECEIPT_MAGIC.len() as u64).unwrap(),
                    1 => file.write_all_at(b"y", offset).unwrap(),
                    2 => file.set_len(2).unwrap(),
                    _ => (),
                }
                (path, other)
            })
            .collect();
        let quarantined = storage.directory.join("old.invalid");
        fs::write(&quarantined, b"previously quarantined").unwrap();
        drop(archive);
        let successor = Archive::new(root.path(), "b".into());
        for (path, other) in damaged {
            assert_eq!(
                successor.read(&other, None).unwrap(),
                ReceiptLookup::MissingSource
            );
            assert!(!path.exists());
            assert!(!path.with_extension("invalid").exists());
        }
        assert!(!quarantined.exists());
        assert_eq!(
            successor.read(&source, Some(good)).unwrap(),
            ReceiptLookup::Found(b"good".to_vec())
        );
        successor.commit(&source, [0; 32]).unwrap();
        assert_eq!(
            successor.read(&source, None).unwrap(),
            ReceiptLookup::MissingSource
        );
    }

    #[test]
    fn archive_restores_newer_receipts_quarantined_by_an_older_daemon() {
        let root = tempfile::tempdir_in("/var/tmp").unwrap();
        let archive = Archive::new(root.path(), "b".into());
        let storage = archive.storage.as_ref().unwrap();
        crate::secure_file::prepare_private_directory(&storage.directory).unwrap();
        let future = [&RECEIPT_MAGIC[..], &[RECEIPT_V1 + 1], b"future layout"].concat();
        let receipt = storage
            .directory
            .join(format!("{}.receipt", Uuid::new_v4()));
        let quarantine = receipt.with_extension("invalid");
        let mut staged = storage.temporary().unwrap();
        staged.write_all(&future).unwrap();
        staged.persist(&quarantine).unwrap();

        // A newer file may already occupy the canonical name. Keep both.
        let mut staged = storage.temporary().unwrap();
        staged.write_all(&future).unwrap();
        let collision = storage
            .directory
            .join(format!("{}.receipt", Uuid::new_v4()));
        let conflicting_quarantine = collision.with_extension("invalid");
        staged.persist(&conflicting_quarantine).unwrap();
        let mut staged = storage.temporary().unwrap();
        let other = [&future[..], b" more"].concat();
        staged.write_all(&other).unwrap();
        staged.persist(&collision).unwrap();

        assert!(storage.load(MAX_PENDING_BYTES).unwrap().is_empty());
        assert_eq!(fs::read(&receipt).unwrap(), future);
        assert!(!quarantine.exists());
        assert_eq!(fs::read(&collision).unwrap(), other);
        assert_eq!(fs::read(&conflicting_quarantine).unwrap(), future);
    }

    #[test]
    fn an_unreadable_archive_entry_does_not_block_other_receipts() {
        let root = tempfile::tempdir_in("/var/tmp").unwrap();
        let archive = Archive::new(root.path(), "b".into());
        let source = archived_source();
        let execution = Uuid::new_v4();
        archive
            .retain(source.clone(), source.clone(), execution, [0; 32], b"held")
            .unwrap();
        let bad_path = archive
            .storage
            .as_ref()
            .unwrap()
            .directory
            .join(format!("{}.receipt", Uuid::new_v4()));
        let _socket = std::os::unix::net::UnixListener::bind(bad_path).unwrap();
        drop(archive);

        let successor = Archive::new(root.path(), "b".into());
        assert_eq!(
            successor.read(&source, Some(execution)).unwrap(),
            ReceiptLookup::Found(b"held".to_vec())
        );
        let mut another = source;
        another.id = TerminalId::new();
        successor
            .retain(another.clone(), another, Uuid::new_v4(), [0; 32], b"next")
            .unwrap();
    }

    #[test]
    fn archive_recreates_a_removed_directory_and_republishes_open_receipts() {
        let root = tempfile::tempdir_in("/var/tmp").unwrap();
        let source = archived_source();
        let archive = Archive::new(root.path(), "b".into());
        let previous = Uuid::new_v4();
        archive
            .retain(
                source.clone(),
                source.clone(),
                previous,
                [0; 32],
                b"held earlier",
            )
            .unwrap();
        let directory = &archive.storage.as_ref().unwrap().directory;
        fs::remove_dir_all(directory).unwrap();
        // Another process may already have re-created the path between writes.
        crate::secure_file::prepare_private_directory(directory).unwrap();
        let mut other = source.clone();
        other.id = TerminalId::new();
        let execution = Uuid::new_v4();
        archive
            .retain(other.clone(), other.clone(), execution, [0; 32], b"x")
            .unwrap();
        drop(archive);
        let successor = Archive::new(root.path(), "b".into());
        assert_eq!(
            successor.read(&source, Some(previous)).unwrap(),
            ReceiptLookup::Found(b"held earlier".to_vec())
        );
        assert_eq!(
            successor.read(&other, Some(execution)).unwrap(),
            ReceiptLookup::Found(b"x".to_vec())
        );
    }

    #[test]
    fn graceful_shutdown_preserves_unlinked_queues_without_another_publication() {
        use crate::host::state::{HostLock, HostState};
        use std::sync::Arc;

        for remove_directory in [true, false] {
            let root = tempfile::tempdir_in("/var/tmp").unwrap();
            let source = archived_source();
            let proof = source.proof.as_ref().unwrap().clone();
            let execution = Uuid::new_v4();
            let archive = Arc::new(Archive::new(root.path(), proof.boot_id.clone()));
            archive
                .retain(
                    source.clone(),
                    source.clone(),
                    execution,
                    [0; 32],
                    b"return this after daemon replacement",
                )
                .unwrap();
            let directory = &archive.storage.as_ref().unwrap().directory;
            let path = directory.join(format!("{execution}.receipt"));
            if remove_directory {
                fs::remove_dir_all(directory).unwrap();
            } else {
                fs::remove_file(&path).unwrap();
            }
            let mut state = HostState::new(proof.clone());
            state.exited_queue_archive = Arc::clone(&archive);
            let host = Arc::new(HostLock::new(state));

            if !remove_directory {
                // An unrelated file at the receipt path cannot be overwritten
                // or accepted as our durable copy. Closing the last descriptor
                // now would leave the successor with neither copy.
                fs::write(&path, b"unrelated file").unwrap();
                let mut failure = None;
                assert!(!crate::host::finish_shutdown_owners(
                    &host,
                    &mut failure,
                    false
                ));
                assert!(failure.unwrap().to_string().contains("queued chat input"));
                assert_eq!(fs::read(&path).unwrap(), b"unrelated file");
                fs::remove_file(path).unwrap();
            }
            let mut failure = None;
            assert!(crate::host::finish_shutdown_owners(
                &host,
                &mut failure,
                false
            ));
            assert!(failure.is_none());
            drop((host, archive));

            let successor = Archive::new(root.path(), proof.boot_id);
            assert_eq!(
                successor.read(&source, Some(execution)).unwrap(),
                ReceiptLookup::Found(b"return this after daemon replacement".to_vec())
            );
        }
    }

    #[test]
    fn preservation_requires_a_receipt_the_successor_can_open() {
        let root = tempfile::tempdir_in("/var/tmp").unwrap();
        let source = archived_source();
        let boot = source.proof.as_ref().unwrap().boot_id.clone();
        let archive = Archive::new(root.path(), boot.clone());
        let execution = Uuid::new_v4();
        let bytes = b"retained across shutdown";
        archive
            .retain(source.clone(), source.clone(), execution, [0; 32], bytes)
            .unwrap();
        let directory = &archive.storage.as_ref().unwrap().directory;
        let path = directory.join(format!("{execution}.receipt"));
        let other_name = directory.join("another-link");
        fs::hard_link(&path, &other_name).unwrap();

        let refusal = archive.preserve_on_exit().unwrap_err();
        assert!(refusal.to_string().contains("singly linked private file"));
        assert_eq!(
            archive.read(&source, Some(execution)).unwrap(),
            ReceiptLookup::Found(bytes.to_vec())
        );
        fs::remove_file(other_name).unwrap();
        archive.preserve_on_exit().unwrap();
        drop(archive);

        assert_eq!(
            Archive::new(root.path(), boot)
                .read(&source, Some(execution))
                .unwrap(),
            ReceiptLookup::Found(bytes.to_vec())
        );
    }

    #[test]
    fn upgrade_refuses_until_every_archived_queue_remains_addressable() {
        use crate::host::state::{HostLock, HostState, prepare_upgrade_with};
        use crate::upgrade::handoff::Store;
        use std::sync::Arc;

        let root = tempfile::tempdir_in("/var/tmp").unwrap();
        let source = archived_source();
        let proof = source.proof.as_ref().unwrap().clone();
        let archive = Arc::new(Archive::new(root.path(), proof.boot_id.clone()));
        let other_source = Session {
            id: TerminalId::new(),
            ..source.clone()
        };
        let first = Uuid::new_v4();
        let later = Uuid::new_v4();
        for (source, execution, body) in [
            (&source, first, b"first receipt".as_slice()),
            (&other_source, later, b"later receipt"),
        ] {
            archive
                .retain(source.clone(), source.clone(), execution, [0; 32], body)
                .unwrap();
        }
        let directory = &archive.storage.as_ref().unwrap().directory;
        let first_path = directory.join(format!("{first}.receipt"));
        let later_path = directory.join(format!("{later}.receipt"));
        fs::remove_file(&later_path).unwrap();
        BEFORE_RECEIPT_REPUBLICATION.with(|hook| {
            hook.replace(Some(Box::new(move || fs::remove_file(first_path).unwrap())));
        });

        let mut state = HostState::new(proof.clone());
        state.exited_queue_archive = Arc::clone(&archive);
        let host = Arc::new(HostLock::new(state));
        let checkpoint = root.path().join("checkpoint");
        let attempt = || {
            let capability = host
                .lock()
                .unwrap()
                .shutdown_preflight(Instant::now())
                .unwrap()
                .capability;
            prepare_upgrade_with(&host, capability, || Store::open(&checkpoint))
        };
        let failure = attempt().unwrap_err();
        assert!(
            failure
                .message
                .contains("completed queue receipt changed during recovery")
        );
        assert!(Store::open(&checkpoint).unwrap().load().unwrap().is_none());
        assert!(later_path.is_file());
        assert_eq!(
            archive.read(&source, Some(first)).unwrap(),
            ReceiptLookup::Found(b"first receipt".to_vec())
        );
        assert_eq!(attempt().unwrap(), (0, 0));
        assert!(Store::open(&checkpoint).unwrap().load().unwrap().is_some());
        drop((host, archive));

        let successor = Archive::new(root.path(), proof.boot_id);
        assert_eq!(
            successor.read(&source, Some(first)).unwrap(),
            ReceiptLookup::Found(b"first receipt".to_vec())
        );
        assert_eq!(
            successor.read(&other_source, Some(later)).unwrap(),
            ReceiptLookup::Found(b"later receipt".to_vec())
        );
    }

    #[test]
    fn archive_evicts_returned_receipts_then_its_oldest_at_capacity() {
        let root = tempfile::tempdir_in("/var/tmp").unwrap();
        let archive = Archive::new(root.path(), "b".into());
        let retain = |archive: &Archive, position| {
            let mut source = archived_source();
            source.id = TerminalId::from_uuid(Uuid::from_u128(position as u128 + 1));
            let execution = Uuid::new_v4();
            archive
                .retain(source.clone(), source.clone(), execution, [0; 32], b"x")
                .unwrap();
            let modified = SystemTime::UNIX_EPOCH + Duration::from_secs(position as u64 + 1);
            let state = archive.state.lock().unwrap();
            let file = &state.entries.last().unwrap().file;
            file.set_times(fs::FileTimes::new().set_modified(modified))
                .unwrap();
            (source, execution)
        };
        let initial: Vec<_> = (0..MAX_ARCHIVED_RECEIPTS)
            .map(|i| retain(&archive, i))
            .collect();
        let storage = archive.storage.as_ref().unwrap();
        let future_id = Uuid::new_v4();
        let future = storage.directory.join(format!("{future_id}.receipt"));
        let future_bytes = [&RECEIPT_MAGIC[..], &[RECEIPT_V1 + 1], b"future layout"].concat();
        let mut staged = storage.temporary().unwrap();
        staged.write_all(&future_bytes).unwrap();
        let file = staged.persist(&future).unwrap();
        file.set_times(fs::FileTimes::new().set_modified(SystemTime::UNIX_EPOCH))
            .unwrap();

        let over_limit = storage
            .directory
            .join(format!("{}.receipt", Uuid::new_v4()));
        let mut staged = storage.temporary().unwrap();
        staged.write_all(&RECEIPT_MAGIC).unwrap();
        staged.write_all(&[RECEIPT_V1]).unwrap();
        let file = staged.persist(&over_limit).unwrap();
        file.set_times(fs::FileTimes::new().set_modified(SystemTime::UNIX_EPOCH))
            .unwrap();
        drop(archive);
        let successor = Archive::new(root.path(), "b".into());
        assert!(matches!(
            successor.read(&initial[0].0, None).unwrap(),
            ReceiptLookup::Found(_)
        ));
        assert!(!over_limit.exists());
        assert_eq!(fs::read(&future).unwrap(), future_bytes);
        let mut conflicting = archived_source();
        conflicting.id = TerminalId::new();
        assert!(
            successor
                .retain(conflicting.clone(), conflicting, future_id, [0; 32], b"x")
                .is_err()
        );
        assert_eq!(fs::read(&future).unwrap(), future_bytes);
        assert_eq!(
            successor.state.lock().unwrap().entries.len(),
            MAX_ARCHIVED_RECEIPTS
        );
        assert!(matches!(
            successor.read(&initial[0].0, None).unwrap(),
            ReceiptLookup::Found(_)
        ));
        successor.mark_returned(initial[1].1);
        retain(&successor, MAX_ARCHIVED_RECEIPTS);
        assert_eq!(
            successor.read(&initial[1].0, None).unwrap(),
            ReceiptLookup::MissingSource
        );
        assert!(matches!(
            successor.read(&initial[0].0, None).unwrap(),
            ReceiptLookup::Found(_)
        ));
        let (newest, _) = retain(&successor, MAX_ARCHIVED_RECEIPTS + 1);
        assert_eq!(
            successor.read(&initial[0].0, None).unwrap(),
            ReceiptLookup::MissingSource
        );
        assert!(matches!(
            successor.read(&newest, None).unwrap(),
            ReceiptLookup::Found(_)
        ));
        let newest_bytes = successor
            .state
            .lock()
            .unwrap()
            .entries
            .last()
            .unwrap()
            .disk_bytes();
        {
            let _writer = successor.writer.lock().unwrap();
            successor.trim(newest_bytes).unwrap();
        }
        assert_eq!(successor.state.lock().unwrap().entries.len(), 1);
        drop(successor);
        let restarted = Archive::new(root.path(), "b".into());
        assert_eq!(
            restarted.read(&initial[0].0, None).unwrap(),
            ReceiptLookup::MissingSource
        );
        assert!(matches!(
            restarted.read(&newest, None).unwrap(),
            ReceiptLookup::Found(_)
        ));
    }

    #[test]
    fn restore_keeps_smaller_receipts_that_fit_after_a_byte_limit_eviction() {
        let root = tempfile::tempdir_in("/var/tmp").unwrap();
        let archive = Archive::new(root.path(), "b".into());
        let mut ids = Vec::new();
        for (index, payload) in [
            &b"a"[..],
            &b"too large for the remaining budget"[..],
            &b"b"[..],
        ]
        .into_iter()
        .enumerate()
        {
            let mut source = archived_source();
            source.id = TerminalId::new();
            let execution = Uuid::new_v4();
            archive
                .retain(source.clone(), source, execution, [0; 32], payload)
                .unwrap();
            let state = archive.state.lock().unwrap();
            let entry = state.entries.last().unwrap();
            let modified = SystemTime::UNIX_EPOCH + Duration::from_secs(index as u64 + 1);
            entry
                .file
                .set_times(fs::FileTimes::new().set_modified(modified))
                .unwrap();
            ids.push((execution, entry.disk_bytes()));
        }
        let storage = archive.storage.as_ref().unwrap();
        let restored = storage.load(ids[0].1 + ids[2].1).unwrap();
        assert_eq!(
            restored
                .iter()
                .map(|entry| entry.receipt.execution)
                .collect::<Vec<_>>(),
            [ids[0].0, ids[2].0]
        );
        assert!(
            !storage
                .directory
                .join(format!("{}.receipt", ids[1].0))
                .exists()
        );
    }

    #[test]
    fn archive_acknowledgement_and_resident_return_race_publication() {
        for mark_resident in [false, true] {
            let root = tempfile::tempdir_in("/var/tmp").unwrap();
            let archive = Archive::new(root.path(), "b".into());
            let source = archived_source();
            let execution = Uuid::new_v4();
            let receipt = Receipt {
                original: source.clone(),
                current: source.clone(),
                execution,
                queue_identity: [0; 32],
                size: 1,
            };
            let storage = archive.storage.as_ref().unwrap();
            let path = storage.directory.join(format!("{execution}.receipt"));
            let writer = archive.writer.lock().unwrap();
            archive.load().unwrap();
            let (staged, offset) = storage.stage(&receipt, b"x").unwrap();
            std::thread::scope(|scope| {
                let (started, ready) = std::sync::mpsc::channel();
                let archive = &archive;
                let source = &source;
                scope.spawn(move || {
                    if mark_resident {
                        archive.mark_returned(execution);
                    }
                    assert!(archive.writer.try_lock().is_err());
                    started.send(()).unwrap();
                    archive.commit(source, [0; 32]).unwrap();
                });
                ready.recv().unwrap();
                archive.publish(storage, staged, receipt, offset).unwrap();
                assert_eq!(path.exists(), !mark_resident);
                drop(writer);
            });
            assert!(!path.exists());
            let successor = Archive::new(root.path(), "b".into());
            assert_eq!(
                successor.read(&source, None).unwrap(),
                ReceiptLookup::MissingSource
            );
        }
    }

    #[test]
    fn a_reconnected_resume_gets_a_new_transfer_after_disconnect_or_timeout() {
        let mut transfers = Transfers::default();
        let now = Instant::now();
        let source = TerminalId::new();
        let bytes = || vec![1; EXITED_QUEUE_PAGE_BYTES + 1];
        let first = transfers.begin(1, source, bytes(), now).unwrap();
        transfers.remove(1);
        let next = EXITED_QUEUE_PAGE_BYTES as u32;
        assert!(transfers.read(1, source, first.receipt, next, now).is_err());

        let second = transfers.begin(2, source, bytes(), now).unwrap();
        assert_ne!(second.receipt, first.receipt);
        let expired = now + PAGE_TIMEOUT;
        assert!(
            transfers
                .read(2, source, second.receipt, next, expired)
                .unwrap_err()
                .retryable
        );
        assert!(transfers.active.is_empty());
        let third = transfers.begin(2, source, bytes(), expired).unwrap();
        assert_ne!(third.receipt, second.receipt);
        assert_eq!(third.bytes, first.bytes);
        assert!(
            transfers
                .read(2, source, third.receipt, next, expired)
                .is_ok()
        );
    }
}

/// A completed direct provider can lose its host record before its window
/// acknowledges the queue. Publish a private receipt before removing that record.
#[derive(Default)]
pub(in crate::host) struct Archive {
    storage: Option<Storage>,
    writer: Mutex<()>,
    state: Mutex<ArchiveState>,
}

struct Storage {
    directory: PathBuf,
    boot: BootId,
}

const MAX_ARCHIVED_RECEIPTS: usize = 128;
const STAGING_PREFIX: &str = ".pending-";
const RECEIPT_MAGIC: [u8; 8] = *b"CAGQUEUE";
const RECEIPT_V1: u8 = 1;
const CHECKSUM_BYTES: usize = 32;

#[derive(Default)]
struct ArchiveState {
    directory: Option<Root>,
    entries: Vec<ArchivedTransfer>,
    returned: BTreeSet<Uuid>,
    bytes: usize,
}

// The version covers both this postcard frame and the queue payload. Keep
// the old reader when changing either layout so an upgrade can return it.
#[derive(serde::Serialize, serde::Deserialize)]
struct Receipt {
    original: Session,
    current: Session,
    execution: Uuid,
    queue_identity: [u8; 32],
    size: usize,
}

impl Receipt {
    fn names(&self, source: &Session) -> bool {
        &self.original == source || &self.current == source
    }
}

struct ArchivedTransfer {
    receipt: Receipt,
    path: PathBuf,
    file: File,
    offset: u64,
}

#[derive(Debug, PartialEq, Eq)]
pub(super) enum ReceiptLookup {
    MissingSource,
    MissingExecution,
    Found(Vec<u8>),
}

impl ArchivedTransfer {
    fn disk_bytes(&self) -> usize {
        self.offset as usize + self.receipt.size + CHECKSUM_BYTES
    }

    fn verify(&mut self) -> io::Result<()> {
        self.file.rewind()?;
        let mut checksum = Sha256::new();
        let length = (self.disk_bytes() - CHECKSUM_BYTES) as u64;
        if io::copy(&mut (&mut self.file).take(length), &mut checksum)? != length {
            return Err(invalid_receipt("truncated completed queue receipt"));
        }
        let mut expected = [0; CHECKSUM_BYTES];
        self.file.read_exact(&mut expected)?;
        if <[u8; CHECKSUM_BYTES]>::from(checksum.finalize()) != expected {
            return Err(invalid_receipt("completed queue receipt checksum mismatch"));
        }
        Ok(())
    }
}

impl Storage {
    fn load(&self, byte_limit: usize) -> io::Result<Vec<ArchivedTransfer>> {
        let mut candidates = Vec::new();
        for entry in fs::read_dir(&self.directory)? {
            let entry = match entry {
                Ok(entry) => entry,
                Err(error) => {
                    tracing::warn!(%error, "could not enumerate a completed queue receipt");
                    continue;
                }
            };
            let name = entry.file_name();
            let Some(name) = name.to_str() else {
                continue;
            };
            let path = entry.path();
            // The runtime lease excludes another publisher. A staging file
            // left behind here never became a receipt.
            if name.starts_with(STAGING_PREFIX) {
                Self::discard(&path);
                continue;
            }
            if let Some(id) = name.strip_suffix(".invalid") {
                if Uuid::parse_str(id).is_ok() {
                    self.reap_quarantine(&path);
                } else {
                    Self::discard(&path);
                }
                continue;
            }
            let Some(id) = name.strip_suffix(".receipt") else {
                continue;
            };
            let execution = Uuid::parse_str(id).ok();
            let modified = entry
                .metadata()
                .and_then(|metadata| metadata.modified())
                .unwrap_or(SystemTime::UNIX_EPOCH);
            candidates.push((modified, path, execution));
        }
        candidates.sort_unstable();
        let mut entries = Vec::new();
        let mut bytes = 0;
        // Verify only receipts that fit, starting with the newest. Once full,
        // the fixed prefix is enough to distinguish newer formats we must keep.
        for (_, path, execution) in candidates.into_iter().rev() {
            let file = match Self::open(&path) {
                Ok(Some(file)) => file,
                Ok(None) => continue,
                Err(error) => {
                    Self::handle_unreadable(&path, &error);
                    continue;
                }
            };
            let Some(execution) = execution else {
                Self::discard_invalid(
                    &path,
                    &invalid_receipt("invalid completed queue receipt name"),
                );
                continue;
            };
            if entries.len() == MAX_ARCHIVED_RECEIPTS || bytes == byte_limit {
                Self::evict_on_load(&path, execution);
                continue;
            }
            let mut entry = match Self::read_header(file, &path, execution) {
                Ok(entry) => entry,
                Err(error) => {
                    Self::handle_unreadable(&path, &error);
                    continue;
                }
            };
            if entry
                .receipt
                .current
                .proof
                .as_ref()
                .map(|proof| &proof.boot_id)
                != Some(&self.boot)
            {
                Self::discard(&path);
                continue;
            }
            if bytes + entry.disk_bytes() > byte_limit {
                Self::evict_on_load(&path, execution);
                continue;
            }
            if let Err(error) = entry.verify() {
                Self::handle_unreadable(&path, &error);
                continue;
            }
            bytes += entry.disk_bytes();
            entries.push(entry);
        }
        entries.reverse();
        Ok(entries)
    }

    fn reap_quarantine(&self, path: &Path) {
        match Self::open(path) {
            // An older reader quarantined newer formats as well as corruption.
            // Put intact newer formats back where their reader will find them.
            Ok(None) => {
                let result = crate::fs_safety::Root::open(&self.directory).and_then(|root| {
                    let receipt = path.with_extension("receipt");
                    crate::fs_safety::rename_new_within(
                        &root,
                        path.file_name().expect("quarantine has a file name"),
                        receipt.file_name().expect("receipt has a file name"),
                    )
                    .map_err(io::Error::other)
                });
                if let Err(error) = result {
                    tracing::warn!(%error, path = %path.display(), "kept a quarantined newer queue receipt in place");
                }
            }
            Ok(Some(_)) => {
                Self::discard(path);
            }
            Err(error) => Self::handle_unreadable(path, &error),
        }
    }

    fn open(path: &Path) -> io::Result<Option<File>> {
        let mut file = crate::secure_file::open_existing_private_file_readonly(path)?;
        let mut magic = [0; RECEIPT_MAGIC.len()];
        let mut version = [0];
        file.read_exact(&mut magic)?;
        file.read_exact(&mut version)?;
        if magic == RECEIPT_MAGIC && version[0] > RECEIPT_V1 {
            return Ok(None);
        }
        if magic != RECEIPT_MAGIC || version != [RECEIPT_V1] {
            return Err(invalid_receipt("unknown completed queue receipt version"));
        }
        Ok(Some(file))
    }

    fn read_header(mut file: File, path: &Path, execution: Uuid) -> io::Result<ArchivedTransfer> {
        let receipt: Receipt = read_frame(&mut file)
            .map_err(|error| match error {
                FrameError::Io(error) => error,
                FrameError::InvalidLength { .. } | FrameError::InvalidPayload(_) => {
                    io::Error::new(io::ErrorKind::InvalidData, error)
                }
                FrameError::Allocation { .. } => io::Error::other(error),
            })?
            .ok_or_else(|| invalid_receipt("missing completed queue receipt header"))?;
        let offset = file.stream_position()?;
        if receipt.execution != execution
            || receipt.original.id != receipt.current.id
            || !(1..=MAX_EXITED_QUEUE_BYTES).contains(&receipt.size)
        {
            return Err(invalid_receipt("invalid completed queue receipt"));
        }
        let content_bytes = offset + receipt.size as u64;
        if file.metadata()?.len() != content_bytes + CHECKSUM_BYTES as u64 {
            return Err(invalid_receipt("invalid completed queue receipt length"));
        }
        Ok(ArchivedTransfer {
            receipt,
            path: path.to_owned(),
            file,
            offset,
        })
    }

    fn stage(&self, receipt: &Receipt, bytes: &[u8]) -> io::Result<(tempfile::NamedTempFile, u64)> {
        let mut header = RECEIPT_MAGIC.to_vec();
        header.push(RECEIPT_V1);
        write_frame(&mut header, receipt).map_err(io::Error::other)?;
        let mut checksum = Sha256::new();
        checksum.update(&header);
        checksum.update(bytes);
        let mut staged = self.temporary()?;
        staged.write_all(&header)?;
        staged.write_all(bytes)?;
        staged.write_all(&checksum.finalize())?;
        staged.as_file().sync_all()?;
        Ok((staged, header.len() as u64))
    }

    fn temporary(&self) -> io::Result<tempfile::NamedTempFile> {
        tempfile::Builder::new()
            .prefix(STAGING_PREFIX)
            .tempfile_in(&self.directory)
    }

    fn republish(directory: &Root, mut file: File, size: usize, name: &OsStr) -> io::Result<File> {
        use rustix::fs::{self as rfs, Mode, OFlags};

        #[cfg(test)]
        BEFORE_RECEIPT_REPUBLICATION.with(|hook| {
            if let Some(run) = hook.take() {
                run();
            }
        });

        let staging_key = format!("{STAGING_PREFIX}{}", Uuid::new_v4());
        let staging_name = OsStr::new(&staging_key);
        let mut staged = File::from(rfs::openat(
            directory,
            staging_name,
            OFlags::RDWR | OFlags::CREATE | OFlags::EXCL | OFlags::NOFOLLOW | OFlags::CLOEXEC,
            Mode::RUSR | Mode::WUSR,
        )?);
        let published = (|| {
            file.rewind()?;
            if io::copy(&mut (&mut file).take(size as u64), &mut staged)? != size as u64 {
                return Err(invalid_receipt("truncated completed queue receipt"));
            }
            staged.set_times(fs::FileTimes::new().set_modified(file.metadata()?.modified()?))?;
            staged.sync_all()?;
            fs_safety::rename_new_within(directory, staging_name, name)
                .map_err(io::Error::other)?;
            Ok(staged)
        })();
        if published.is_err() {
            let _ = fs_safety::unlink_within(directory, staging_name);
        }
        published
    }

    fn discard_invalid(path: &Path, error: &io::Error) {
        tracing::warn!(%error, path = %path.display(), "ignored unreadable completed queue receipt");
        Self::discard(path);
    }

    fn handle_unreadable(path: &Path, error: &io::Error) {
        match error.kind() {
            io::ErrorKind::NotFound => (),
            io::ErrorKind::InvalidData | io::ErrorKind::UnexpectedEof => {
                Self::discard_invalid(path, error);
            }
            _ => {
                // Leave potentially recoverable data in place. A fault on
                // one file must not hide all other completed queues.
                tracing::warn!(%error, path = %path.display(), "could not inspect completed queue receipt");
            }
        }
    }

    fn evict_on_load(path: &Path, execution: Uuid) {
        if Self::discard(path) {
            tracing::warn!(%execution, "evicted unreturned completed queue receipt at archive capacity");
        }
    }

    fn discard(path: &Path) -> bool {
        if let Err(error) = unlink(path) {
            tracing::warn!(%error, path = %path.display(), "could not remove completed queue receipt file");
            return false;
        }
        true
    }
}

impl Archive {
    pub(in crate::host) fn new(runtime: &Path, boot: BootId) -> Self {
        Self {
            storage: Some(Storage {
                directory: runtime.join("chat-exited-queues-v1"),
                boot,
            }),
            ..Self::default()
        }
    }

    // The writer serializes restore, publication and acknowledgement. Keep
    // filesystem operations outside the index lock, which HostState also uses.
    fn load(&self) -> io::Result<()> {
        if let Some(storage) = &self.storage
            && !self.is_loaded()
        {
            crate::secure_file::prepare_private_directory(&storage.directory)?;
            let directory = Root::open(&storage.directory)?;
            let entries = storage.load(MAX_PENDING_BYTES)?;
            let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
            state.bytes = entries.iter().map(ArchivedTransfer::disk_bytes).sum();
            state.entries = entries;
            state.directory = Some(directory);
        }
        Ok(())
    }

    fn is_loaded(&self) -> bool {
        self.state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .directory
            .is_some()
    }

    /// Restore checked receipt names before the last open descriptors go away.
    pub(in crate::host) fn preserve_on_exit(&self) -> io::Result<()> {
        let _writer = self.writer.lock().unwrap_or_else(|e| e.into_inner());
        let has_entries = !self
            .state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .entries
            .is_empty();
        if has_entries && let Some(storage) = &self.storage {
            self.recover_directory(storage, true)?;
        }
        Ok(())
    }

    fn recover_directory(&self, storage: &Storage, verify_names: bool) -> io::Result<()> {
        let current = crate::secure_file::reject_symlink_components(&storage.directory)
            .and_then(|()| crate::secure_file::validate_owned_directory(&storage.directory));
        match current {
            Ok(()) => (),
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                crate::secure_file::prepare_private_directory(&storage.directory)?;
            }
            Err(error) => return Err(error),
        }
        let directory = Root::open(&storage.directory)?;
        let named = directory.metadata()?;
        let previous = self
            .state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .directory
            .as_ref()
            .expect("archive was loaded")
            .try_clone()?;
        let replaced = !same_inode(&named, &previous.metadata()?);
        if !replaced && !verify_names {
            return Ok(());
        }

        // The old directory can disappear while the daemon still owns readable
        // file descriptors. Keep each descriptor until its copy is published.
        let count = self
            .state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .entries
            .len();
        let mut failure = None;
        for index in 0..count {
            let (file, path, size, execution) = {
                let state = self.state.lock().unwrap_or_else(|e| e.into_inner());
                let entry = &state.entries[index];
                if state.returned.contains(&entry.receipt.execution) {
                    continue;
                }
                (
                    entry.file.try_clone()?,
                    entry.path.clone(),
                    entry.disk_bytes(),
                    entry.receipt.execution,
                )
            };
            let name = receipt_name(&path)?;
            let recovered = receipt_is_named(&directory, name, &file).and_then(|named| {
                if named || self.returned(execution) {
                    Ok(file)
                } else {
                    Storage::republish(&directory, file, size, name)
                }
            });
            match recovered {
                Ok(file) => {
                    self.state.lock().unwrap_or_else(|e| e.into_inner()).entries[index].file = file
                }
                Err(error) => {
                    failure.get_or_insert(error);
                }
            }
        }
        if let Some(error) = failure {
            return Err(error);
        }
        fs_safety::sync_directory(&directory)?;
        if replaced && let Some(parent) = storage.directory.parent() {
            fs_safety::sync_directory(&Root::open(parent)?)?;
        }
        // An entry checked earlier may disappear while a later one is
        // republished. Retain custody unless every outstanding name still
        // identifies the exact receipt on the synced directory.
        let entries = {
            let state = self.state.lock().unwrap_or_else(|e| e.into_inner());
            state
                .entries
                .iter()
                .filter(|entry| !state.returned.contains(&entry.receipt.execution))
                .map(|entry| Ok((entry.path.clone(), entry.file.try_clone()?)))
                .collect::<io::Result<Vec<_>>>()?
        };
        for (path, file) in &entries {
            if !receipt_is_named(&directory, receipt_name(path)?, file)? {
                return Err(io::Error::other(format!(
                    "completed queue receipt changed during recovery: {}",
                    path.display()
                )));
            }
        }
        if !same_inode(&named, &fs::symlink_metadata(&storage.directory)?) {
            return Err(io::Error::other(
                "completed queue archive changed during recovery",
            ));
        }
        self.state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .directory = Some(directory);
        Ok(())
    }

    pub(super) fn retain(
        &self,
        original: Session,
        current: Session,
        execution: Uuid,
        queue_identity: [u8; 32],
        bytes: &[u8],
    ) -> Result<(), ProtocolError> {
        let unavailable = |failure: io::Error| {
            retryable_unavailable(format!("Could not retain ended provider input: {failure}"))
        };
        let _writer = self.writer.lock().unwrap_or_else(|e| e.into_inner());
        let storage = self
            .storage
            .as_ref()
            .ok_or_else(|| unavailable(io::Error::other("no daemon runtime directory")))?;
        self.load().map_err(unavailable)?;
        self.recover_directory(storage, false)
            .map_err(unavailable)?;
        {
            let state = self.state.lock().unwrap_or_else(|e| e.into_inner());
            if state.returned.contains(&execution)
                || state.entries.iter().any(|entry| {
                    entry.receipt.execution == execution
                        && entry.receipt.original == original
                        && entry.receipt.current == current
                        && entry.receipt.queue_identity == queue_identity
                })
            {
                return Ok(());
            }
            if state.entries.iter().any(|entry| {
                entry.receipt.execution == execution
                    || entry.receipt.names(&original)
                    || entry.receipt.names(&current)
            }) {
                return Err(retryable_unavailable(
                    "Earlier queued input is still available for this exact conversation",
                ));
            }
        }
        let receipt = Receipt {
            original,
            current,
            execution,
            queue_identity,
            size: bytes.len(),
        };
        // Retry any cleanup left by a successful publication before admitting
        // another receipt. An unlink failure can leave at most one extra entry.
        self.trim(MAX_PENDING_BYTES).map_err(unavailable)?;
        let (staged, offset) = match storage.stage(&receipt, bytes) {
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                self.recover_directory(storage, false)
                    .map_err(unavailable)?;
                storage.stage(&receipt, bytes)
            }
            result => result,
        }
        .map_err(unavailable)?;
        self.publish(storage, staged, receipt, offset)
            .map_err(unavailable)
    }

    // Called with the writer held. A resident acknowledgement can still mark
    // the execution returned without waiting for disk I/O under HostState.
    fn publish(
        &self,
        storage: &Storage,
        staged: tempfile::NamedTempFile,
        receipt: Receipt,
        offset: u64,
    ) -> io::Result<()> {
        if self.returned(receipt.execution) {
            return Ok(());
        }
        if offset as usize + receipt.size + CHECKSUM_BYTES > MAX_PENDING_BYTES {
            return Err(invalid_receipt(
                "completed queue receipt exceeds the archive limit",
            ));
        }
        let path = storage
            .directory
            .join(format!("{}.receipt", receipt.execution));
        // An execution may already name a receipt from a newer daemon. Also,
        // capacity cleanup must never run on behalf of an unpublished receipt.
        let file = staged
            .persist_noclobber(&path)
            .map_err(|failure| failure.error)?;
        let entry = ArchivedTransfer {
            receipt,
            path,
            file,
            offset,
        };
        {
            let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
            state.bytes += entry.disk_bytes();
            state.entries.push(entry);
        }
        if let Err(error) = self.trim(MAX_PENDING_BYTES) {
            tracing::warn!(%error, "could not trim completed queue receipts after publication");
        }
        Ok(())
    }

    fn trim(&self, byte_limit: usize) -> io::Result<()> {
        loop {
            let index = {
                let state = self.state.lock().unwrap_or_else(|e| e.into_inner());
                if state.entries.len() <= MAX_ARCHIVED_RECEIPTS && state.bytes <= byte_limit {
                    return Ok(());
                }
                state
                    .entries
                    .iter()
                    .position(|entry| state.returned.contains(&entry.receipt.execution))
                    .unwrap_or(0)
            };
            let (execution, returned) = self.remove_entry(index)?;
            if !returned {
                tracing::warn!(%execution, "evicted unreturned completed queue receipt at archive capacity");
            }
        }
    }

    fn remove_entry(&self, index: usize) -> io::Result<(Uuid, bool)> {
        let (path, file) = {
            let state = self.state.lock().unwrap_or_else(|e| e.into_inner());
            let entry = &state.entries[index];
            (entry.path.clone(), entry.file.try_clone()?)
        };
        if is_named(&path, &file)? {
            unlink(&path)?;
        }
        let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        let entry = state.entries.remove(index);
        state.bytes -= entry.disk_bytes();
        let execution = entry.receipt.execution;
        Ok((execution, state.returned.contains(&execution)))
    }

    pub(super) fn returned(&self, execution: Uuid) -> bool {
        self.state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .returned
            .contains(&execution)
    }

    pub(super) fn mark_returned(&self, execution: Uuid) {
        self.state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .returned
            .insert(execution);
    }

    pub(in crate::host) fn forget_resident(&self, execution: Uuid) {
        self.state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .returned
            .remove(&execution);
    }

    pub(super) fn commit(
        &self,
        source: &Session,
        queue_identity: [u8; 32],
    ) -> Result<(), ProtocolError> {
        let _writer = self.writer.lock().unwrap_or_else(|e| e.into_inner());
        self.load().map_err(restore_error)?;
        let matched = {
            let state = self.state.lock().unwrap_or_else(|e| e.into_inner());
            state.entries.iter().position(|entry| {
                entry.receipt.names(source) && entry.receipt.queue_identity == queue_identity
            })
        };
        if let Some(index) = matched {
            self.remove_entry(index).map_err(|failure| {
                retryable_unavailable(format!(
                    "Could not release retained queued input: {failure}"
                ))
            })?;
        }
        Ok(())
    }

    pub(super) fn read(
        &self,
        source: &Session,
        execution: Option<Uuid>,
    ) -> Result<ReceiptLookup, ProtocolError> {
        if !self.is_loaded() {
            let _writer = self.writer.lock().unwrap_or_else(|e| e.into_inner());
            self.load().map_err(restore_error)?;
        }
        let (file, offset, size) = {
            let state = self.state.lock().unwrap_or_else(|e| e.into_inner());
            let Some(entry) = state
                .entries
                .iter()
                .find(|entry| entry.receipt.names(source))
            else {
                return Ok(ReceiptLookup::MissingSource);
            };
            if state.returned.contains(&entry.receipt.execution)
                || execution.is_some_and(|execution| execution != entry.receipt.execution)
            {
                return Ok(ReceiptLookup::MissingExecution);
            }
            let file = entry.file.try_clone().map_err(|failure| {
                retryable_unavailable(format!("Could not open retained queued input: {failure}"))
            })?;
            (file, entry.offset, entry.receipt.size)
        };
        let mut bytes = Vec::new();
        bytes
            .try_reserve_exact(size)
            .map_err(|_| retryable_unavailable("Could not allocate the retired input queue"))?;
        bytes.resize(size, 0);
        file.read_exact_at(&mut bytes, offset).map_err(|failure| {
            retryable_unavailable(format!("Could not read retained queued input: {failure}"))
        })?;
        Ok(ReceiptLookup::Found(bytes))
    }

    pub(super) fn prior_execution(
        &self,
        requested: &Session,
        attached: &Session,
        resident: Uuid,
    ) -> Option<Uuid> {
        self.state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .entries
            .iter()
            .map(|entry| &entry.receipt)
            .find(|receipt| {
                receipt.execution != resident && receipt.names(requested) && receipt.names(attached)
            })
            .map(|receipt| receipt.execution)
    }
}

fn same_inode(left: &fs::Metadata, right: &fs::Metadata) -> bool {
    left.dev() == right.dev() && left.ino() == right.ino()
}

fn receipt_name(path: &Path) -> io::Result<&OsStr> {
    path.file_name()
        .ok_or_else(|| invalid_receipt("completed queue receipt has no file name"))
}

fn receipt_is_named(directory: &Root, name: &OsStr, file: &File) -> io::Result<bool> {
    match fs_safety::metadata_beneath(directory, Path::new(name)) {
        Ok(named) if same_inode(&named, &file.metadata()?) => {
            crate::secure_file::validate_private_open_file(&directory.path().join(name), file)?;
            Ok(true)
        }
        Ok(_) => Ok(false),
        Err(error) if error.is_not_found() => Ok(false),
        Err(error) => Err(io::Error::other(error)),
    }
}

#[cfg(test)]
thread_local! {
    static BEFORE_RECEIPT_REPUBLICATION: std::cell::RefCell<Option<Box<dyn FnOnce()>>> =
        const { std::cell::RefCell::new(None) };
}

fn is_named(path: &Path, file: &File) -> io::Result<bool> {
    match fs::symlink_metadata(path) {
        Ok(named) => Ok(same_inode(&named, &file.metadata()?)),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(false),
        Err(error) => Err(error),
    }
}

fn unlink(path: &Path) -> io::Result<()> {
    match fs::remove_file(path) {
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
        result => result,
    }
}

fn invalid_receipt(message: &str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, message)
}

fn restore_error(failure: io::Error) -> ProtocolError {
    retryable_unavailable(format!(
        "Could not restore retained queued input: {failure}"
    ))
}
