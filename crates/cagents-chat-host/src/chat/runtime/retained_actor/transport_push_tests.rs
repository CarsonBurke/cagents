//! Real helper/proxy observation workload; no provider network traffic.
use super::connection_tests::{isolated, leased_proof};
use super::*;

struct Proxy {
    actor: RemoteActor,
    local: LocalHandle,
    startup: UnixStream,
    helper: Option<thread::JoinHandle<Result<(), String>>>,
    updates: Arc<dyn Fn(Update) + Send + Sync>,
    reads: Arc<std::sync::atomic::AtomicU64>,
    fail_reads: Arc<std::sync::atomic::AtomicU64>,
    _root: tempfile::TempDir,
}
impl Proxy {
    fn start(proof: &HostSessionProof, notify: impl Fn(Update) + Send + Sync + 'static) -> Self {
        Self::start_with_body(proof, None, notify)
    }
    fn start_with_body(
        proof: &HostSessionProof,
        body: Option<String>,
        notify: impl Fn(Update) + Send + Sync + 'static,
    ) -> Self {
        let (mut server, root) = tests::resident_server(body);
        #[cfg(target_os = "macos")]
        {
            let mut build = registry::BuildIdentity::current(Kind::Native);
            build.capabilities.push(SCOPED_CLOSE.into());
            build
                .capabilities
                .push(registry::RETAINED_WATCH_HANDSHAKE_CAPABILITY.into());
            server.identity.record.build = Some(build);
        }
        server.proof = proof.clone();
        server.installed = false;
        let local = server.actor.clone();
        let reads = server.state_reads.clone();
        let fail_reads = server.fail_state_reads.clone();
        let updates = Arc::new(server.notifier());
        let socket = server.socket.clone();
        let (control, startup) = UnixStream::pair().unwrap();
        let helper = thread::spawn(move || server.serve(control, None));
        let attached = receive::<Result<Attached, String>>(&startup, TIMEOUT)
            .unwrap()
            .unwrap();
        let actor =
            RemoteActor::from_attached_at(attached, proof.clone(), None, socket, notify).unwrap();
        Self {
            actor,
            local,
            startup,
            helper: Some(helper),
            updates,
            reads,
            fail_reads,
            _root: root,
        }
    }
}
fn settled(proxy: &Proxy) {
    let deadline = Instant::now() + TIMEOUT;
    while proxy.reads.load(Ordering::Acquire) < 1 {
        assert!(
            Instant::now() < deadline,
            "observer did not initialize: reads={} error={:?} exited={}",
            proxy.reads.load(Ordering::Acquire),
            proxy.actor.attachment_snapshot().error,
            proxy.actor.attachment_snapshot().exited,
        );
        thread::yield_now();
    }
}
impl Drop for Proxy {
    fn drop(&mut self) {
        self.actor.0.stop.store(true, Ordering::Release);
        self.actor.0.wake.notify();
        self.local.close().unwrap();
        // Startup EOF ends the uninstalled fixture's real serve loop.
        let _ = self.startup.shutdown(std::net::Shutdown::Both);
        self.helper.take().unwrap().join().unwrap().unwrap();
    }
}

#[test]
fn idle_retained_proxies_wait_for_a_publication() {
    isolated("CAGENTS_RETAINED_IDLE_PUSH_TEST", || {
        let mut proof = RemoteActor::fixture().0.proof.clone();
        let _lease = leased_proof(&mut proof);
        let proxy = Proxy::start(&proof, |_| {});
        settled(&proxy);
        let before = proxy.reads.load(Ordering::Acquire);
        thread::sleep(Duration::from_millis(300));
        assert_eq!(
            proxy.reads.load(Ordering::Acquire),
            before,
            "an idle proxy performed state RPCs"
        );
    });
}

#[test]
fn startup_performs_one_state_read_and_catches_pre_watch_changes() {
    isolated("CAGENTS_RETAINED_STARTUP_SINGLE_STATE_READ_TEST", || {
        let mut proof = RemoteActor::fixture().0.proof.clone();
        let _lease = leased_proof(&mut proof);

        // Idle startup drains `watch`'s initial readiness byte before its first
        // state read, so it issues exactly one state RPC instead of two.
        let idle = Proxy::start(&proof, |_| {});
        settled(&idle);
        thread::sleep(Duration::from_millis(150));
        assert_eq!(
            idle.reads.load(Ordering::Acquire),
            1,
            "startup should perform one state read before parking"
        );
        drop(idle);

        // A publication emitted between `attach` and `watch` is still observed
        // on that single startup state read.
        let (mut server, root) = tests::resident_server(None);
        server.proof = proof.clone();
        server.installed = false;
        let local = server.actor.clone();
        let reads = server.state_reads.clone();
        let fail_reads = server.fail_state_reads.clone();
        let updates: Arc<dyn Fn(Update) + Send + Sync> = Arc::new(server.notifier());
        let socket = server.socket.clone();
        let (control, startup) = UnixStream::pair().unwrap();
        let helper = thread::spawn(move || server.serve(control, None));
        let attached = receive::<Result<Attached, String>>(&startup, TIMEOUT)
            .unwrap()
            .unwrap();
        let generation_before = attached.resident.generation;
        {
            let mut state = local.0.state.lock().unwrap();
            state.generation += 1;
        }
        updates(Update::Presentation);
        let (sent, received) = crossbeam_channel::unbounded();
        let actor =
            RemoteActor::from_attached_at(attached, proof.clone(), None, socket, move |update| {
                if matches!(update, Update::Presentation) {
                    let _ = sent.send(());
                }
            })
            .unwrap();
        let proxy = Proxy {
            actor,
            local,
            startup,
            helper: Some(helper),
            updates,
            reads,
            fail_reads,
            _root: root,
        };
        received
            .recv_timeout(TIMEOUT)
            .expect("startup missed a publication emitted between attach and watch");
        assert_eq!(proxy.actor.state().generation, generation_before + 1);
        thread::sleep(Duration::from_millis(150));
        assert_eq!(
            proxy.reads.load(Ordering::Acquire),
            1,
            "catching a pre-watch change should still take one startup state read"
        );
    });
}

/// Streamed text moves a conversation on without publishing metadata, so an
/// unwatched chat goes idle at a generation its daemon has not seen.
#[test]
fn a_refused_idle_close_learns_the_generation_that_refused_it() {
    isolated("CAGENTS_RETAINED_REFUSED_CLOSE_TEST", || {
        let mut proof = RemoteActor::fixture().0.proof.clone();
        let _lease = leased_proof(&mut proof);
        let proxy = Proxy::start(&proof, |_| {});
        settled(&proxy);
        for retire in [false, true] {
            let known = proxy.actor.state().generation;
            let current = {
                let mut state = proxy.local.0.state.lock().unwrap();
                state.generation += 1;
                state.generation
            };
            assert_ne!(known, current);
            let closed = if retire {
                proxy
                    .actor
                    .try_retire_idle_provider(known, DetachedWork::Spare)
                    .map_err(RetirementUnconfirmed::wait)
            } else {
                proxy.actor.try_stop_if_idle(known, DetachedWork::Spare)
            };
            assert_eq!(closed, Ok(false));
            assert!(!proxy.local.is_completed());
            assert_eq!(proxy.actor.state().generation, current);
        }
    });
}

/// A window opened on such a chat holds the newer snapshot, and drops what is
/// announced to it at an older generation.
#[test]
fn an_unpublished_snapshot_moves_the_seen_generation_on() {
    isolated("CAGENTS_RETAINED_SEEN_GENERATION_TEST", || {
        let mut proof = RemoteActor::fixture().0.proof.clone();
        let _lease = leased_proof(&mut proof);
        let proxy = Proxy::start(&proof, |_| {});
        settled(&proxy);
        let known = proxy.actor.state().generation;
        assert_eq!(proxy.actor.seen_generation(), known);
        let current = {
            let mut state = proxy.local.0.state.lock().unwrap();
            state.generation += 1;
            state.generation
        };
        assert_eq!(
            proxy.actor.snapshot(None).unwrap().generation,
            current,
            "the helper answers with what it holds now"
        );
        assert_eq!(proxy.actor.state().generation, known);
        assert_eq!(proxy.actor.seen_generation(), current);
    });
}

/// Real helpers have separate processes. These thread-hosted helpers share
/// a process-wide orphan reaper, so finish every provider before any serve
/// loop performs its final orphan check.
struct Proxies(Vec<Proxy>);
impl std::ops::Deref for Proxies {
    type Target = Vec<Proxy>;
    fn deref(&self) -> &Self::Target {
        &self.0
    }
}
impl Drop for Proxies {
    fn drop(&mut self) {
        for proxy in &self.0 {
            proxy.local.close().unwrap();
        }
    }
}
fn proxy_cost() -> (u64, u64) {
    let mut cpu = 0;
    let mut switches = 0;
    for entry in std::fs::read_dir("/proc/self/task").unwrap().flatten() {
        let path = entry.path();
        if !std::fs::read_to_string(path.join("comm"))
            .unwrap_or_default()
            .starts_with("cagents-actor-p")
        {
            continue;
        }
        cpu += std::fs::read_to_string(path.join("schedstat"))
            .unwrap()
            .split_whitespace()
            .next()
            .unwrap()
            .parse::<u64>()
            .unwrap();
        for line in std::fs::read_to_string(path.join("status"))
            .unwrap()
            .lines()
        {
            if line.starts_with("voluntary_ctxt_switches:")
                || line.starts_with("nonvoluntary_ctxt_switches:")
            {
                switches += line
                    .split_whitespace()
                    .nth(1)
                    .unwrap()
                    .parse::<u64>()
                    .unwrap();
            }
        }
    }
    (cpu, switches)
}

#[test]
#[ignore = "fw16 retained transport measurement"]
fn retained_transport_cost() {
    isolated("CAGENTS_RETAINED_TRANSPORT_COST", || {
        let mut proof = RemoteActor::fixture().0.proof.clone();
        let _lease = leased_proof(&mut proof);
        let (sent, received) = crossbeam_channel::unbounded();
        let proxies = Proxies(
            (0..12)
                .map(|id| {
                    let sent = sent.clone();
                    Proxy::start(&proof, move |update| {
                        if matches!(update, Update::Presentation) {
                            let _ = sent.send((id, Instant::now()));
                        }
                    })
                })
                .collect(),
        );
        for proxy in proxies.iter() {
            settled(proxy);
        }
        while received.try_recv().is_ok() {}
        let reads_before: u64 = proxies
            .iter()
            .map(|p| p.reads.load(Ordering::Acquire))
            .sum();
        let cost_before = proxy_cost();
        let started = Instant::now();
        let mut latency = Vec::new();
        for _ in 0..40 {
            let published = Instant::now();
            for proxy in &proxies[10..] {
                (proxy.updates)(Update::Presentation);
            }
            let mut seen = [false; 2];
            let deadline = Instant::now() + TIMEOUT;
            while !seen.into_iter().all(|seen| seen) {
                let (id, at) = received
                    .recv_timeout(deadline.saturating_duration_since(Instant::now()))
                    .unwrap();
                if id >= 10 && !seen[id - 10] {
                    seen[id - 10] = true;
                    latency.push(at.duration_since(published));
                }
            }
            thread::sleep(Duration::from_millis(50).saturating_sub(published.elapsed()));
        }
        let elapsed = started.elapsed().as_secs_f64();
        let cost_after = proxy_cost();
        let reads: u64 = proxies
            .iter()
            .map(|p| p.reads.load(Ordering::Acquire))
            .sum::<u64>()
            - reads_before;
        let idle_reads: u64 = proxies[..10]
            .iter()
            .map(|p| p.reads.load(Ordering::Acquire))
            .sum();
        latency.sort();
        eprintln!(
            "12 retained proxies (10 idle, 2 publishing 20/s), duration={elapsed:.3}s state_rpcs={reads} idle_total={idle_reads} proxy_cpu_ms={:.3} switches_per_s={:.1} latency_us_p50={} p95={} max={}",
            (cost_after.0 - cost_before.0) as f64 / 1e6,
            (cost_after.1 - cost_before.1) as f64 / elapsed,
            latency[latency.len() / 2].as_micros(),
            latency[latency.len() * 95 / 100].as_micros(),
            latency.last().unwrap().as_micros()
        );
    });
}

#[test]
fn publications_local_visibility_and_proxy_drop_wake_a_parked_observer() {
    isolated("CAGENTS_RETAINED_LOCAL_PUSH_TEST", || {
        let mut proof = RemoteActor::fixture().0.proof.clone();
        let _lease = leased_proof(&mut proof);
        let (sent, received) = crossbeam_channel::unbounded();
        let proxy = Proxy::start(&proof, move |update| {
            if matches!(update, Update::Presentation) {
                let _ = sent.send(());
            }
        });
        settled(&proxy);
        while received.try_recv().is_ok() {}
        proxy.fail_reads.store(1, Ordering::Release);
        (proxy.updates)(Update::Presentation);
        received
            .recv_timeout(TIMEOUT)
            .expect("publication did not wake its observer");
        proxy.actor.set_visible(true);
        let deadline = Instant::now() + TIMEOUT;
        while proxy.actor.0.desired_visible.lock().unwrap().is_some() {
            assert!(
                Instant::now() < deadline,
                "visibility did not wake its observer"
            );
            thread::yield_now();
        }
        let worker = proxy.actor.0.worker.lock().unwrap().take().unwrap();
        proxy.actor.0.stop.store(true, Ordering::Release);
        proxy.actor.0.wake.notify();
        while !worker.is_finished() {
            assert!(Instant::now() < deadline);
            thread::yield_now();
        }
        worker.join().unwrap();
    });
}

/// A killed process closes its sockets before it counts as gone, and until its
/// parent reaps it, it still has the identity its record names.
#[test]
fn a_killed_helper_is_lost_though_its_process_is_not_reaped_yet() {
    use std::os::fd::{AsFd, OwnedFd};
    use std::process::Stdio;

    const PROOF: &str = "CAGENTS_RETAINED_KILLED_HELPER_PROOF";
    isolated("CAGENTS_RETAINED_KILLED_HELPER_TEST", || {
        if let Ok(proof) = std::env::var(PROOF) {
            // This process is the helper, serving its parent until killed.
            let startup = std::io::stdin().as_fd().try_clone_to_owned().unwrap();
            let (mut server, _root) = tests::resident_server(None);
            server.proof = serde_json::from_str(&proof).unwrap();
            server.installed = false;
            server.serve(UnixStream::from(startup), None).unwrap();
            return;
        }
        let mut proof = RemoteActor::fixture().0.proof.clone();
        let _lease = leased_proof(&mut proof);
        let root = tempfile::tempdir_in("/var/tmp").unwrap();
        let (control, startup) = UnixStream::pair().unwrap();
        let mut helper = ChildCommand::new(std::env::current_exe().unwrap())
            .args(["--exact", thread::current().name().unwrap(), "--nocapture"])
            .env(PROOF, serde_json::to_string(&proof).unwrap())
            .env("TMPDIR", root.path())
            .stdin(Stdio::from(OwnedFd::from(control)))
            .spawn()
            .unwrap();
        let attached = receive::<Result<Attached, String>>(&startup, TIMEOUT)
            .unwrap()
            .unwrap();
        let process = attached.identity.record.holder.clone();
        assert_eq!(u32::try_from(process.pid), Ok(helper.id()));
        let socket = std::fs::read_dir(root.path())
            .unwrap()
            .map(|entry| entry.unwrap().path().join("fixture.sock"))
            .find(|socket| socket.exists())
            .unwrap();
        let actor =
            RemoteActor::from_attached_at(attached, proof.clone(), None, socket, |_| {}).unwrap();
        assert!(!actor.state().helper_lost);

        helper.kill().unwrap();
        let deadline = Instant::now() + TIMEOUT;
        while actor.state().failure.is_none() {
            assert!(Instant::now() < deadline, "its end went unnoticed");
            thread::sleep(Duration::from_millis(1));
        }
        assert!(process.is_current(), "nothing has reaped it");
        assert!(actor.state().helper_lost);
        helper.wait().unwrap();
    });
}

/// It gave this attachment up for a newer one.
#[test]
fn a_helper_that_hangs_up_and_runs_on_is_not_lost() {
    let actor = RemoteActor::fixture();
    actor.publish_hung_up("Retained actor readiness connection closed");
    assert!(actor.state().failure.is_some());
    assert!(!actor.state().helper_lost);
    assert!(actor.state().attachment_lost, "nobody can say what it does");
}

#[test]
fn readiness_registration_coalesces_and_replacing_it_hangs_up_the_old_reader() {
    let watcher = push::Watcher::default();
    let first = watcher.subscribe().unwrap();
    first.set_nonblocking(true).unwrap();
    let mut byte = [0];
    use std::io::Read;
    assert_eq!(
        (&first).read(&mut byte).unwrap(),
        1,
        "registration missed earlier publications"
    );
    for _ in 0..100_000 {
        watcher.notify();
    }
    let second = watcher.subscribe().unwrap();
    push::drain(&first);
    assert_eq!((&first).read(&mut byte).unwrap(), 0);
    watcher.clear();
    second.set_nonblocking(true).unwrap();
    push::drain(&second);
    assert_eq!((&second).read(&mut byte).unwrap(), 0);
}

#[test]
fn binary_presentation_requires_the_current_epoch_and_wire_version() {
    let (mut server, _root) = tests::resident_server(Some("answer λ".into()));
    let invoke = |epoch, version| Invocation {
        proof: server.proof.clone(),
        epoch: Some(epoch),
        method: "presentation_binary".into(),
        args: json!([version, server.source.id, null]),
    };
    let stale = invoke(uuid::Uuid::new_v4(), crate::terminal_ipc::PROTOCOL_VERSION);
    let old_codec = invoke(server.epoch, crate::terminal_ipc::PROTOCOL_VERSION - 1);
    let valid = invoke(server.epoch, crate::terminal_ipc::PROTOCOL_VERSION);
    assert!(
        server
            .binary_presentation(stale)
            .unwrap_err()
            .contains("superseded")
    );
    assert!(
        server
            .binary_presentation(old_codec)
            .unwrap_err()
            .contains("matching wire")
    );
    let response = server.binary_presentation(valid).unwrap();
    assert!(
        matches!(response, crate::terminal_ipc::ServerResponse::ChatSnapshot { snapshot: Some(ref snapshot), .. } if !snapshot.items.is_empty())
    );
    server.actor.close().unwrap();
}

#[test]
#[ignore = "fw16 retained presentation measurement"]
fn retained_presentation_cost() {
    isolated("CAGENTS_RETAINED_PRESENTATION_COST", || {
        use crate::terminal_ipc::{
            FrameCodec, MAX_FRAME_BYTES, PROTOCOL_VERSION, PreparedResponse, ServerEnvelope,
            ServerMessage, ServerResponse,
        };
        let mut proof = RemoteActor::fixture().0.proof.clone();
        let _lease = leased_proof(&mut proof);
        let body = "Paragraph λ with **formatting** and `code`.\n\n".repeat(25_000);
        let proxy = Proxy::start_with_body(&proof, Some(body), |_| {});
        settled(&proxy);
        for binary in [false, true] {
            let mut samples = Vec::new();
            let mut bytes = Vec::new();
            let mut codec = FrameCodec::new(MAX_FRAME_BYTES);
            for _ in 0..25 {
                bytes.clear();
                let started = Instant::now();
                let response = if binary {
                    proxy
                        .actor
                        .presentation_wire(proxy.actor.0.source.id, None)
                        .unwrap()
                } else {
                    let response: Option<ServerResponse> = proxy
                        .actor
                        .call("presentation", json!([proxy.actor.0.source.id, null]))
                        .unwrap();
                    PreparedResponse::Decoded(response.unwrap())
                };
                match response {
                    PreparedResponse::Decoded(response) => codec
                        .write(
                            &mut bytes,
                            &ServerEnvelope {
                                version: PROTOCOL_VERSION,
                                request_id: Some(1),
                                proof: proof.clone(),
                                message: ServerMessage::Response { response },
                            },
                        )
                        .unwrap(),
                    PreparedResponse::EncodedChat { bytes: encoded, .. } => codec
                        .write_encoded_response(
                            &mut bytes,
                            PROTOCOL_VERSION,
                            Some(1),
                            &proof,
                            &encoded,
                        )
                        .unwrap(),
                }
                samples.push(started.elapsed());
            }
            samples.sort();
            eprintln!(
                "retained full presentation binary={binary} wire_bytes={} end_to_end_us median={} p95={}",
                bytes.len(),
                samples[12].as_micros(),
                samples[23].as_micros()
            );
        }
    });
}

#[test]
fn a_matching_helper_sends_its_transcript_as_an_encoded_response() {
    isolated("CAGENTS_RETAINED_BINARY_RELAY_TEST", || {
        use crate::terminal_ipc::{PreparedResponse, ServerResponse};
        let mut proof = RemoteActor::fixture().0.proof.clone();
        let _lease = leased_proof(&mut proof);
        let body = "A retained answer λ\n\n**Keep its bytes.**";
        let proxy = Proxy::start_with_body(&proof, Some(body.into()), |_| {});
        let response = proxy
            .actor
            .presentation_wire(proxy.actor.0.source.id, None)
            .unwrap();
        assert!(
            matches!(response, PreparedResponse::EncodedChat { .. }),
            "matching helpers must not fall back to JSON"
        );
        let ServerResponse::ChatSnapshot {
            snapshot: Some(snapshot),
            ..
        } = response.decode().unwrap()
        else {
            panic!("missing snapshot");
        };
        assert!(snapshot.items.iter().any(
            |item| matches!(&item.content, chat::ItemContent::Text { text, .. } if text == body)
        ));
    });
}

#[test]
fn input_recovery_waits_only_for_work_with_a_retry_deadline() {
    let actor = RemoteActor::fixture();
    assert_eq!(actor.retry_after(false), None);
    let identity = InputIdentity {
        sequence: 1,
        id: uuid::Uuid::new_v4(),
        hash: [0; 32],
    };
    let (reply, _receiver) = crossbeam_channel::bounded(1);
    actor.0.pending.lock().unwrap().push(Pending {
        identity: identity.clone(),
        payload: Value::Null,
        bytes: 0,
        reply: Some(reply),
    });
    assert_eq!(
        actor.retry_after(false),
        None,
        "accepted input awaits its helper publication"
    );
    *actor.0.uncertain_input.lock().unwrap() = Some(UncertainInput {
        identity: identity.clone(),
        acknowledgement_deadline: Instant::now() + ACKNOWLEDGEMENT_WAIT,
        retransmit: Some(Retransmit {
            next: Instant::now() + TIMEOUT,
            delay: RETRANSMIT_DELAY,
        }),
        refusal: None,
        settle_failures: 0,
        settling_since: None,
        unsettleable: false,
    });
    assert!(
        actor
            .retry_after(false)
            .is_some_and(|wait| wait > Duration::from_secs(4))
    );
    actor.stop_settling(&identity, "fixture exhausted recovery");
    assert_eq!(
        actor.retry_after(false),
        None,
        "exhausted recovery must not poll forever"
    );
    assert_eq!(actor.retry_after(true), Some(Duration::from_millis(50)));
}

#[test]
fn semantic_metadata_wakes_after_confirmation_without_hidden_body_ticks() {
    use crate::chat::protocol::{Adapter, Step};
    struct MetadataEcho(usize);
    impl Adapter for MetadataEcho {
        fn initialize(&mut self) -> Result<Step, String> {
            Ok(Step::default())
        }
        fn command(&mut self, command: Command) -> Result<Step, String> {
            Ok(Step {
                writes: vec![json!({"body": matches!(command, Command::SetModel { .. })})],
                ..Default::default()
            })
        }
        fn receive(&mut self, frame: Value) -> Result<Step, String> {
            let events = if frame["body"] == true {
                vec![
                    chat::Event::Session {
                        id: format!("identity-{}", self.0),
                        title: None,
                    },
                    chat::Event::TextDelta {
                        id: "body".into(),
                        role: chat::Role::Assistant,
                        thinking: false,
                        delta: "hidden text".into(),
                    },
                    chat::Event::SubagentTextDelta {
                        id: "child".into(),
                        item_id: "child-body".into(),
                        role: chat::Role::Assistant,
                        thinking: false,
                        delta: "hidden child text".into(),
                    },
                ]
            } else {
                self.0 += 1;
                vec![
                    chat::Event::Session {
                        id: format!("identity-{}", self.0),
                        title: None,
                    },
                    chat::Event::Subagent {
                        id: "child".into(),
                        kind: "worker".into(),
                        description: "known child".into(),
                        status: None,
                        background: Some(false),
                        model: None,
                        waiting: None,
                        detail: None,
                    },
                ]
            };
            Ok(Step {
                events,
                ..Default::default()
            })
        }
    }
    let root = tempfile::tempdir_in("/var/tmp").unwrap();
    let recipe = crate::model::LaunchRecipe {
        program: "/bin/cat".into(),
        arguments: vec![],
        working_directory: root.path().into(),
        environment: BTreeMap::new(),
        unset_environment: Default::default(),
    };
    let spec = ProcessSpec::from(&recipe);
    let mut adapter: Box<dyn Adapter> = Box::new(MetadataEcho(0));
    let mut initial = adapter.initialize().unwrap();
    let store = crate::chat::runtime::preflight(&spec, &mut initial).unwrap();
    let watched = Arc::new(std::sync::OnceLock::<
        std::sync::Weak<crate::chat::runtime::Inner>,
    >::new());
    let target = watched.clone();
    let (sent, received) = crossbeam_channel::unbounded();
    let handle = LocalHandle::start_with_scope(
        None,
        spec,
        adapter,
        initial,
        store,
        None,
        None,
        None,
        Some(RetainedObserver {
            changed: Box::new(move || {
                if let Some(inner) = target.get().and_then(std::sync::Weak::upgrade) {
                    let id = inner.confirmed_session.lock().unwrap().clone();
                    sent.send(id).unwrap();
                }
            }),
            connected: Box::new(|| true),
        }),
        Default::default(),
        |_, _| {},
    )
    .unwrap();
    watched.set(Arc::downgrade(&handle.0)).unwrap();
    handle.command(Command::Refresh).unwrap();
    assert_eq!(
        received.recv_timeout(TIMEOUT).unwrap().as_deref(),
        Some("identity-1")
    );
    handle
        .command(Command::SetModel {
            model: "body".into(),
            reasoning: None,
        })
        .unwrap();
    handle.command(Command::Refresh).unwrap();
    assert_eq!(
        received.recv_timeout(TIMEOUT).unwrap().as_deref(),
        Some("identity-2"),
        "hidden text must not publish semantic metadata, and identity must already be confirmed"
    );
    assert!(received.try_recv().is_err());
    handle.close().unwrap();
}

#[test]
fn repeated_watch_registrations_deliver_live_readiness_descriptors() {
    use std::io::Read;
    isolated("CAGENTS_RETAINED_REPEATED_WATCH_TEST", || {
        let mut proof = RemoteActor::fixture().0.proof.clone();
        let _lease = leased_proof(&mut proof);
        let proxy = Proxy::start(&proof, |_| {});
        settled(&proxy);
        for round in 0..30 {
            let watch = proxy
                .actor
                .watch()
                .unwrap_or_else(|error| panic!("round {round} watch failed: {error}"))
                .expect("helper must return a readiness socket");
            let mut byte = [0_u8; 1];
            watch
                .set_nonblocking(false)
                .expect("watch must accept blocking mode");
            watch
                .set_read_timeout(Some(TIMEOUT))
                .expect("watch must accept read timeout");
            let read = (&watch)
                .read(&mut byte)
                .unwrap_or_else(|error| panic!("round {round} watch read failed: {error}"));
            assert_eq!(
                read, 1,
                "round {round} readiness socket arrived hung up instead of delivering its initial wake byte"
            );
            assert_eq!(byte, [1]);
        }
    });
}
