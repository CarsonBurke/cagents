//! Actual registered-client Resolve -> Attach over an execed retained helper.
//! Source-only until admitted with a matched CAGENTS_TEST_RETAINED_ACTOR_HELPER.
use super::*;
use crate::{
    daemon::holder_registry::Record as HolderRecord, host::fixture_test, process::CommandSpec,
};
use std::{
    fs,
    path::{Path, PathBuf},
};

fn wait(mut predicate: impl FnMut() -> bool, reason: &str) {
    let deadline = Instant::now() + Duration::from_secs(15);
    while !predicate() {
        assert!(Instant::now() < deadline, "{reason}");
        thread::sleep(Duration::from_millis(10));
    }
}

pub(in crate::host) fn stop_fixture_process(process: &crate::daemon::holder_registry::Process) {
    if process.pid == std::process::id() as i32 || !process.is_current() {
        return;
    }
    #[cfg(target_os = "linux")]
    // SAFETY: this is a recorded fixture process in its private runtime.
    unsafe {
        libc::kill(process.pid, libc::SIGKILL);
    }
    #[cfg(target_os = "macos")]
    if let Ok(pin) = crate::daemon::PinnedProcess::open(process.pid as u32)
        && process.is_current()
        && pin.signal(libc::SIGKILL).unwrap_or(false)
    {
        let deadline = Instant::now() + Duration::from_secs(2);
        while Instant::now() < deadline && !pin.exited().unwrap_or(true) {
            thread::sleep(Duration::from_millis(10));
        }
    }
}

fn cleanup_discoveries(directory: &Path) {
    let Ok(entries) = fs::read_dir(directory) else {
        return;
    };
    for entry in entries.flatten() {
        let Ok(kind) = entry.file_type() else {
            continue;
        };
        if kind.is_dir() {
            cleanup_discoveries(&entry.path());
        } else if kind.is_file()
            && entry.path().extension().is_some_and(|v| v == "json")
            && let Ok(bytes) = fs::read(entry.path())
            && let Ok(owner) = serde_json::from_slice::<HolderRecord>(&bytes)
        {
            for process in [&owner.root, &owner.holder] {
                stop_fixture_process(process);
            }
        }
    }
}

/// Same bounded isolated-subprocess pattern as retained_admission_tests; the
/// parent retains its directory until the exact child exits and cleans only
/// discovery records under that child's private runtime on failure.
pub(super) fn isolated() -> Option<PathBuf> {
    const MODE: &str = "CAGENTS_RETAINED_HOST_CLAUDE_TEST";
    let test = thread::current().name().unwrap().to_owned();
    if std::env::var(MODE).as_deref() == Ok(test.as_str()) {
        return Some(PathBuf::from(
            std::env::var_os("CAGENTS_HOLDER_ROOT").unwrap(),
        ));
    }
    let directory = fixture_test::root(".tmp", Path::new("/var/tmp"));
    let root = directory.path();
    for child in ["home/.claude", "bin", "project"] {
        fs::create_dir_all(root.join(child)).unwrap();
    }
    let command = fixture_test::exact(CommandSpec::new(std::env::current_exe().unwrap()), &test);
    let command = fixture_test::retain_env(command, fixture_test::RETAINED_ENV);
    let command = fixture_test::private_paths(command, root, &root.join("run"))
        .env(MODE, &test)
        .env(
            fixture_test::MATCHED_HELPER,
            retained_actor_tests::retained_helper_executable(),
        )
        .env("CAGENTS_RETAINED_ACTOR_FIXTURE", "1")
        .env("CAGENTS_HOLDER_ROOT", root)
        .env("CLAUDE_CONFIG_DIR", root.join("home/.claude"))
        .env(
            "PATH",
            format!("{}:/usr/bin:/bin", root.join("bin").display()),
        )
        .timeout(Duration::from_secs(90));
    let output = fixture_test::run_logged(&command, root, "test.stdout", "test.stderr");
    cleanup_discoveries(&root.join("run"));
    output.assert_passed(&command);
    None
}

struct Fixture {
    root: PathBuf,
    host: SharedHost,
    lease: Option<crate::daemon::HostLease>,
    broker: Option<super::super::notifications::Broker>,
    original: Session,
    identity: chat::runtime::ActorIdentity,
}

impl Fixture {
    fn new(root: PathBuf) -> Self {
        Self::with_provider(root, None)
    }

    /// Extends the same offline provider's actual wire protocol. A fresh
    /// provider UUID is learned only after its explicit reset event; no HOST
    /// source, alias map or helper journal is fabricated.
    fn with_reset(root: PathBuf) -> Self {
        Self::with_provider(
            root,
            Some((
                "        (root/'provider-done').write_text('done')",
                r#"        (root/'provider-done').write_text('done')
        deadline=time.monotonic()+30
        while not (root/'reset-now').exists():
            if time.monotonic()>=deadline: raise RuntimeError('reset gate timed out')
            time.sleep(0.01)
        send({'type':'conversation_reset'})
        (root/'reset-sent').write_text('sent')
        deadline=time.monotonic()+30
        while not (root/'identity-now').exists():
            if time.monotonic()>=deadline: raise RuntimeError('identity gate timed out')
            time.sleep(0.01)
        import uuid
        session=str(uuid.uuid4())
        send({'type':'system','subtype':'init','session_id':session})
        (root/'reset-id.tmp').write_text(session)
        (root/'reset-id.tmp').replace(root/'reset-id')"#,
            )),
        )
    }

    /// Starts the offline provider with one exact fragment of its script replaced.
    fn with_provider(root: PathBuf, edit: Option<(&str, &str)>) -> Self {
        Self::launched(root, edit, &[])
    }

    /// As [`Self::with_provider`], launched with `options` too.
    fn launched(root: PathBuf, edit: Option<(&str, &str)>, options: &[&str]) -> Self {
        let provider = root.join("bin/claude");
        retained_actor_tests::install_provider(&provider);
        if let Some((anchor, replacement)) = edit {
            let script = fs::read_to_string(&provider).unwrap();
            assert_eq!(script.matches(anchor).count(), 1);
            fs::write(&provider, script.replace(anchor, replacement)).unwrap();
        }
        let proof = HostSessionProof {
            host_session_id: "resolution-fixture".into(),
            boot_id: crate::daemon::read_boot_id().unwrap(),
            host_incarnation: "first".into(),
        };
        let paths = crate::daemon::RuntimePaths::discover().unwrap();
        let lease = Some(crate::daemon::HostLease::acquire(&paths, &proof).unwrap());
        let mut state = HostState::new(proof);
        state.register_client(0);
        state.install_model(
            super::super::model::Registry::at(&root.join("registry.sqlite3")).unwrap(),
        );
        let host = Arc::new(HostLock::new(state));
        let broker = super::super::notifications::Broker::start(
            &host,
            crate::notifications::Application::Cagents,
        )
        .unwrap();
        host.services().set_notifications(Some(broker.handle()));
        let mut source = chat::fresh_session(
            Provider::Claude,
            TerminalId::new(),
            root.join("project"),
            &crate::account::Account::system(Provider::Claude),
        )
        .unwrap();
        let arguments = &mut source.launch.recipe.arguments;
        arguments.extend(options.iter().map(|option| (*option).to_owned()));
        let id = source.id;
        start_execution(
            &host,
            0,
            source,
            Arc::new(chat::protocol::ExecutionContext::capture(&root.join("project")).unwrap()),
        )
        .unwrap();
        let handle = host.lock().unwrap().chats[&id].handle();
        let identity = handle
            .actor_identity()
            .expect("actual remote helper required");
        let startup_deadline = Instant::now() + Duration::from_secs(15);
        loop {
            let snapshot = handle.attachment_snapshot();
            if snapshot.ready {
                break;
            }
            if snapshot.exited || Instant::now() >= startup_deadline {
                let listener = crate::daemon::holder_registry::socket(
                    &crate::daemon::holder_registry::directory(
                        crate::daemon::holder_registry::Kind::Native,
                    )
                    .unwrap(),
                    id,
                );
                let record = crate::daemon::holder_registry::execution_record(&listener);
                let image = record
                    .as_ref()
                    .ok()
                    .and_then(Option::as_ref)
                    .map(|owner| owner.root.executable());
                panic!(
                    "offline provider failed readiness: {:?}; holder {record:?}; image {image:?}; fixture trace {:?}",
                    snapshot.error,
                    fs::read_to_string(root.join("provider-trace.jsonl"))
                );
            }
            thread::sleep(Duration::from_millis(10));
        }
        let original = host.lock().unwrap().chats[&id].session();
        assert!(original.launch.session_id.is_none());
        assert!(matches!(
            original.native_continuity,
            chat::NativeContinuity::RetainedClaudeActor { protocol: 2 }
        ));
        Self {
            root,
            host,
            lease,
            broker: Some(broker),
            original,
            identity,
        }
    }

    fn handle(&self) -> Handle {
        self.host.lock().unwrap().chats[&self.original.id]
            .handle()
            .clone()
    }

    fn rotate_host_without_discovery(&mut self) {
        let ended = self.handle().is_completed();
        let mut proof = self.host.lock().unwrap().proof().clone();
        proof.host_incarnation = format!("{}-successor", proof.host_incarnation).into();
        let mut state = HostState::new(proof.clone());
        state.install_model(
            super::super::model::Registry::at(&self.root.join("registry.sqlite3")).unwrap(),
        );
        let successor = Arc::new(HostLock::new(state));
        drop(self.broker.take());
        drop(std::mem::replace(&mut self.host, successor));
        drop(self.lease.take());
        assert!(self.identity.record.holder.is_current());
        assert_ne!(self.identity.record.root.is_current(), ended);
        let paths = crate::daemon::RuntimePaths::discover().unwrap();
        self.lease = Some(crate::daemon::HostLease::acquire(&paths, &proof).unwrap());
        let broker = super::super::notifications::Broker::start(
            &self.host,
            crate::notifications::Application::Cagents,
        )
        .unwrap();
        self.host
            .services()
            .set_notifications(Some(broker.handle()));
        self.broker = Some(broker);
        assert_ne!(self.original.proof.as_ref(), Some(&proof));
        for client in [11, 12] {
            self.host.lock().unwrap().register_client(client);
        }
    }

    fn rotate_host(&mut self) {
        self.rotate_host_without_discovery();
        restore_orphaned_native(&self.host, &[]).unwrap();
        assert_eq!(self.handle().actor_identity(), Some(self.identity.clone()));
    }

    fn resolve(&self, client: ClientId, source: &Session) -> Result<Session, ProtocolError> {
        let (response, _, _) = super::super::client::process_request(
            &self.host,
            client,
            ClientRequest::ResolveUpgradeChat {
                source: source.clone(),
            },
        )?;
        let ServerResponse::UpgradeChatResolved { session } = response else {
            panic!("wrong public resolution response")
        };
        Ok(session)
    }

    fn attach(&self, client: ClientId, session: &Session) -> Result<ServerResponse, ProtocolError> {
        process(
            &self.host,
            client,
            ClientRequest::ChatAttach {
                session: session.clone(),
            },
        )
    }

    fn publicly_attached_identity(&self, expected: Option<&str>, reason: &str) -> Session {
        let deadline = Instant::now() + Duration::from_secs(15);
        let listed = loop {
            assert!(
                Instant::now() < deadline,
                "{reason}: metadata deadline exhausted"
            );
            // ChatList reads cached resident metadata; do not issue a blocking
            // helper RPC inside the absolute identity-publication deadline.
            let (response, _, _) =
                super::super::client::process_request(&self.host, 0, ClientRequest::ChatList)
                    .expect("public ChatList must remain available");
            let ServerResponse::ChatListed { sessions } = response else {
                panic!("wrong public ChatList response")
            };
            let current = sessions
                .into_iter()
                .find(|session| session.id == self.original.id)
                .expect("the public roster must retain the original actor");
            let confirmed = self.handle().confirmed_session_id();
            let matched = current.launch.session_id.is_some()
                && current.launch.session_id == confirmed
                && expected
                    .is_none_or(|expected| current.launch.session_id.as_deref() == Some(expected));
            assert!(
                Instant::now() < deadline,
                "{reason}: public_id={:?} confirmed_id={confirmed:?} issued_id={:?} provider_done={}",
                current.launch.session_id,
                self.original.launch.session_id,
                self.root.join("provider-done").exists()
            );
            if matched {
                break current;
            }
            thread::sleep(
                Duration::from_millis(10).min(deadline.saturating_duration_since(Instant::now())),
            );
        };
        // Exercise the actual attachment/snapshot projection separately from
        // the bounded metadata wait. Do not mutate Record.session or manually
        // update the helper source to manufacture historical authority.
        let (response, _, _) = super::super::client::process_request(
            &self.host,
            0,
            ClientRequest::ChatAttach {
                session: listed.clone(),
            },
        )
        .expect("public attachment must preserve the published identity");
        let ServerResponse::ChatAttached { session, snapshot } = response else {
            panic!("wrong public ChatAttach response")
        };
        assert_eq!(session.launch.session_id, listed.launch.session_id);
        assert_eq!(snapshot.session_id, listed.launch.session_id);
        assert_eq!(snapshot.native_continuity, session.native_continuity);
        assert_eq!(
            self.handle().confirmed_session_id(),
            session.launch.session_id
        );
        session
    }

    /// Holds the provider after its third frame and starts one turn.
    fn prompt_held_turn(&self) {
        fs::write(
            self.root.join("lease-third-frame-gate"),
            b"hold actual turn",
        )
        .unwrap();
        self.handle()
            .command(chat::Command::Prompt {
                text: "One explicit turn survives the application reconnecting".into(),
                attachments: Vec::new(),
                mode: chat::PromptMode::Send,
            })
            .unwrap();
    }

    /// The provider records each frame only after writing it, so its count
    /// can include a frame the helper's actor has yet to read or parse.
    fn provider_recorded_third_frame(&self) -> bool {
        fs::read_to_string(self.root.join("produced")).is_ok_and(|text| text.lines().count() >= 3)
    }

    /// Whether the actor itself has applied the provider's third frame.
    fn actor_applied_third_frame(&self) -> bool {
        self.handle().snapshot(None).is_some_and(|snapshot| {
            serde_json::to_string(&snapshot.items)
                .unwrap()
                .contains("FRAME_002|")
        })
    }

    fn spent(&self, client: ClientId) -> bool {
        matches!(
            self.host.lock().unwrap().chat_resolutions.get(&client),
            Some(upgrade_resolution::Attempt::Spent(_))
        )
    }

    fn no_prompt(&self) {
        assert!(
            !self.root.join("prompts").exists(),
            "recovery must not synthesize provider input"
        );
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        let handle = self
            .host
            .lock()
            .unwrap()
            .chats
            .get(&self.original.id)
            .map(|r| r.handle());
        if let Some(handle) = handle
            && handle.close().is_ok()
            && handle.finish_retained_close().is_ok()
        {
            return;
        }
        // Failure containment only, not a successful retirement oracle.
        for process in [&self.identity.record.root, &self.identity.record.holder] {
            stop_fixture_process(process);
        }
    }
}

#[test]
fn ordinary_shutdown_settles_a_wait_with_an_already_acknowledged_helper_outbox() {
    #[cfg(target_os = "linux")]
    if crate::retained_fixture::run_isolated() {
        return;
    }
    let Some(root) = isolated() else { return };
    let mut fixture = Fixture::new(root);
    let handle = fixture.handle();
    // A published waiting notice can outlast its helper's acknowledged
    // outbox. Seed that durable half of the boundary while leaving the real
    // retained owner responsive to an ordinary close.
    let notifications = fixture.broker.as_ref().unwrap().handle();
    let receipt = notifications
        .record_committed(crate::notifications::Event::session(
            fixture.original.id,
            Provider::Claude,
            fixture.root.join("project"),
            crate::notifications::Evidence {
                key: "previously published waiting request".into(),
                kind: crate::notifications::Kind::Waiting,
            },
        ))
        .unwrap();
    receipt
        .recv_timeout(Duration::from_secs(5))
        .unwrap()
        .unwrap();
    let unread_wait = || {
        notifications.snapshot().notices.into_iter().find(|notice| {
            notice.event.source_session() == Some(fixture.original.id)
                && notice.event.evidence.kind == crate::notifications::Kind::Waiting
                && !notice.acknowledged
        })
    };
    wait(
        || unread_wait().is_some(),
        "the waiting notice did not publish",
    );
    let notice = unread_wait().unwrap();
    assert!(handle.uncommitted_outcomes().unwrap().is_empty());
    fixture.host.lock().unwrap().graceful_shutdown();
    super::super::finish_chat_shutdown(&fixture.host).unwrap();
    drop(fixture.broker.take());

    let path = crate::instance::project_dirs()
        .unwrap()
        .data_dir()
        .join("agent-attention.sqlite3");
    let (_, mut reopened) = super::super::notifications::JournalTestBridge::new(&path).unwrap();
    assert!(
        reopened
            .list()
            .unwrap()
            .into_iter()
            .any(|stored| stored.id == notice.id && stored.acknowledged)
    );
}

#[test]
fn real_helper_resolution_adopts_an_unregistered_retained_owner_without_launching() {
    #[cfg(target_os = "linux")]
    if crate::retained_fixture::run_isolated() {
        return;
    }
    let Some(root) = isolated() else { return };
    let mut fixture = Fixture::new(root);
    fixture.rotate_host_without_discovery();
    assert!(fixture.host.lock().unwrap().chats.is_empty());
    let mut changed = fixture.original.clone();
    changed
        .launch
        .recipe
        .arguments
        .push("--different-account-or-options".into());
    assert!(fixture.resolve(11, &changed).is_err());
    assert!(fixture.host.lock().unwrap().chats.is_empty());
    assert!(fixture.spent(11));
    assert!(fixture.identity.record.root.is_current());
    assert!(fixture.identity.record.holder.is_current());
    let resolved = fixture.resolve(11, &fixture.original).unwrap();
    assert_eq!(
        fixture.handle().actor_identity(),
        Some(fixture.identity.clone())
    );
    assert_eq!(resolved.id, fixture.original.id);
    assert_eq!(resolved.launch.recipe, fixture.original.launch.recipe);
    assert_ne!(resolved.proof, fixture.original.proof);
    {
        let state = fixture.host.lock().unwrap();
        let record = &state.chats[&fixture.original.id];
        assert!(
            !record.has_subscribers(),
            "Resolve authenticates but must not subscribe before Attach"
        );
        assert!(record.stream().observations.is_empty());
    }
    let response = fixture.attach(11, &resolved).unwrap();
    let ServerResponse::ChatAttached { session, snapshot } = response else {
        panic!("expected actual hydrated attachment")
    };
    assert_eq!(session, resolved);
    assert!(snapshot.ready);
    assert_eq!(snapshot.session_id, session.launch.session_id);
    assert!(
        fixture.attach(11, &resolved).is_err(),
        "resolution grant is single-use"
    );
    fixture.no_prompt();
    assert!(fixture.identity.record.root.is_current());
    assert!(fixture.identity.record.holder.is_current());
}

#[test]
#[cfg_attr(
    target_os = "macos",
    ignore = "the retained fixture adopts escaped descendants as a subreaper, which Darwin lacks (#4045)"
)]
fn real_failed_cleanup_attachment_recovers_the_same_provider_without_closing_it() {
    if crate::retained_fixture::run_isolated() {
        return;
    }
    let Some(root) = isolated() else { return };
    let mut fixture = Fixture::new(root);
    fixture.rotate_host_without_discovery();
    let proof = fixture.host.lock().unwrap().proof().clone();
    // Exercise the actual authenticated cleanup adoption, stopping before any
    // provider close. This is the state a refused cleanup preflight leaves.
    retained_actor::restore_cleanup_for_test(
        &fixture.host,
        &fixture.original,
        &proof,
        fixture.identity.record.clone(),
    )
    .unwrap();
    assert!(fixture.handle().is_close_only());
    // Old119 also mislabeled this exact cleanup state as a terminal return.
    fixture
        .host
        .lock()
        .unwrap()
        .chats
        .get_mut(&fixture.original.id)
        .unwrap()
        .set_returning_terminal(true);
    let mut other_account = fixture.original.clone();
    other_account.launch.recipe.environment.insert(
        "CLAUDE_CONFIG_DIR".into(),
        fixture
            .root
            .join("other-account")
            .to_string_lossy()
            .into_owned(),
    );
    assert!(fixture.resolve(11, &other_account).is_err());
    assert!(fixture.handle().is_close_only());
    let resolved = fixture.resolve(12, &fixture.original).unwrap();
    let ServerResponse::ChatAttached { session, snapshot } = fixture.attach(12, &resolved).unwrap()
    else {
        panic!("expected exact restored attachment")
    };
    assert_eq!(session, resolved);
    assert!(snapshot.ready);
    assert!(!fixture.handle().is_close_only());
    assert!(!fixture.host.lock().unwrap().chats[&resolved.id].returning_terminal());
    assert_eq!(
        fixture.handle().actor_identity(),
        Some(fixture.identity.clone())
    );
    assert!(fixture.identity.record.holder.is_current());
    assert!(fixture.identity.record.root.is_current());
    fixture.no_prompt();

    // Preserve an actual acknowledgement from this same registered connection.
    // The following setup recreates the legacy failed-close proxy using only
    // its existing subscriber bookkeeping, never a provider/proof/receipt.
    process(
        &fixture.host,
        12,
        ClientRequest::ChatAcknowledge {
            chat_id: resolved.id,
            epoch: 7,
        },
    )
    .unwrap();
    fixture.host.lock().unwrap().register_client(13);
    for preview in [false, true] {
        let previous = fixture
            .host
            .lock()
            .unwrap()
            .chats
            .remove(&resolved.id)
            .unwrap();
        retained_actor::restore_cleanup_for_test(
            &fixture.host,
            &resolved,
            &proof,
            fixture.identity.record.clone(),
        )
        .unwrap();
        {
            let mut state = fixture.host.lock().unwrap();
            let cleanup = state.chats.get_mut(&resolved.id).unwrap();
            let (prev_subscribers, prev_observations) = {
                let prev = previous.stream();
                (
                    prev.subscribers.clone(),
                    prev.observations
                        .iter()
                        .map(|(&k, v)| {
                            (
                                k,
                                Observation {
                                    epoch: v.epoch,
                                    after_generation: v.after_generation,
                                    notified: v.notified,
                                },
                            )
                        })
                        .collect(),
                )
            };
            {
                let mut next = cleanup.stream();
                next.subscribers = prev_subscribers;
                next.observations = prev_observations;
            }
        }
        assert!(fixture.handle().is_close_only());
        if preview {
            let impact = super::super::state::update::inspect(
                &fixture.host,
                crate::update::impact::Policy::WhenIdle,
                true,
            )
            .unwrap();
            assert!(
                impact.ready(),
                "recovered cleanup must be checkpointable: {impact:?}"
            );
        }
        let attached = fixture.attach(13, &resolved).unwrap();
        assert!(matches!(attached, ServerResponse::ChatAttached { .. }));
        assert!(!fixture.handle().is_close_only());
        assert_eq!(
            fixture.host.lock().unwrap().chats[&resolved.id]
                .stream()
                .observations[&12]
                .epoch,
            7
        );
    }
    fixture.no_prompt();
}

#[test]
#[cfg_attr(
    target_os = "macos",
    ignore = "the retained fixture adopts escaped descendants as a subreaper, which Darwin lacks (#4045)"
)]
fn real_retained_claude_update_preview_preserves_pre_id_and_active_turns() {
    if crate::retained_fixture::run_isolated() {
        return;
    }
    let Some(root) = isolated() else { return };
    let mut fixture = Fixture::new(root);
    let inspect = |host: &SharedHost| {
        super::super::state::update::inspect(host, crate::update::impact::Policy::WhenIdle, true)
            .unwrap()
    };
    // The actual installed helper is ready before its first provider UUID.
    // Keeping its reducer and pipes requires no launch/resume recipe.
    assert!(fixture.original.launch.session_id.is_none());
    // Simulate a lagging presentation cache only. The actual helper, its
    // acknowledged capability, proof and source receipts are untouched.
    fixture
        .host
        .lock()
        .unwrap()
        .chats
        .get_mut(&fixture.original.id)
        .unwrap()
        .with_session_mut(|session| {
            session.native_continuity = chat::NativeContinuity::ReconnectOnly;
        });
    let unnamed = inspect(&fixture.host);
    assert!(unnamed.ready(), "pre-ID retained owner: {unnamed:?}");
    assert!(
        unnamed
            .sessions
            .iter()
            .any(|session| session.id == fixture.original.id
                && session.disposition == crate::update::impact::Disposition::Continues)
    );
    fixture.no_prompt();
    fixture.prompt_held_turn();
    // Output the actor has read but not yet parsed makes readiness
    // legitimately Unready, which is not the held turn this test previews.
    wait(
        || {
            fixture.provider_recorded_third_frame()
                && fixture.handle().attachment_snapshot().busy
                && fixture.actor_applied_third_frame()
        },
        "the actor did not apply the provider's third frame at its busy gate",
    );
    assert_eq!(
        fixture.handle().check_update_readiness().unwrap(),
        chat::runtime::UpdateReadiness::Busy
    );
    let active = inspect(&fixture.host);
    assert!(
        active.ready(),
        "retained active turn must continue: {active:?}"
    );
    assert!(active.sessions.iter().all(|session| session.disposition
        == crate::update::impact::Disposition::Continues
        && session.interrupted_subagents.is_empty()));
    assert!(fixture.identity.record.root.is_current());
    fixture.rotate_host();
    let reconnected = inspect(&fixture.host);
    assert!(reconnected.ready());
    assert_eq!(
        fixture.handle().actor_identity(),
        Some(fixture.identity.clone())
    );
    assert!(fixture.handle().attachment_snapshot().busy);
    assert_eq!(
        fs::read_to_string(fixture.root.join("prompts")).unwrap(),
        "prompt\n"
    );
    // Let the genuine fixture provider finish normally; inspection/recovery
    // sent no interruption, replay or replacement launch.
    fs::write(fixture.root.join("lease-third-frame-release"), b"finish").unwrap();
    wait(
        || fixture.root.join("provider-done").exists(),
        "retained turn did not finish after reconnecting",
    );
    assert_eq!(
        fs::read_to_string(fixture.root.join("prompts")).unwrap(),
        "prompt\n"
    );
}

/// The provider writes its third frame in two halves and records it after the
/// first, as a frame spanning several reads looks to the actor. Only the
/// replaced lines differ from the ordinary fixture provider.
const SPLIT_THIRD_FRAME: (&str, &str) = (
    r#"            send({'type':'assistant','uuid':message_id,'message':{'id':message_id,'role':'assistant','content':[{'type':'text','text':f'FRAME_{index:03}|'}]}})
            with (root/'produced').open('a') as log: log.write(str(index)+'\n')"#,
    r#"            frame={'type':'assistant','uuid':message_id,'message':{'id':message_id,'role':'assistant','content':[{'type':'text','text':f'FRAME_{index:03}|'}]}}
            if index==2:
                line=json.dumps(frame)
                sys.stdout.write(line[:len(line)//2]); sys.stdout.flush()
                with (root/'produced').open('a') as log: log.write(str(index)+'\n')
                deadline=time.monotonic()+30
                while not (root/'third-frame-rest').exists():
                    if time.monotonic()>=deadline: raise RuntimeError('split third frame timed out')
                    time.sleep(0.01)
                print(line[len(line)//2:],flush=True)
            else:
                send(frame)
                with (root/'produced').open('a') as log: log.write(str(index)+'\n')"#,
);

/// Pins the busy-gate wait in the update preview test above. Output the
/// actor has read but not applied keeps readiness Unready, so the provider's
/// record and `busy` alone do not mean the held turn has settled.
#[test]
#[cfg_attr(
    target_os = "macos",
    ignore = "the retained fixture adopts escaped descendants as a subreaper, which Darwin lacks (#4045)"
)]
fn real_retained_update_readiness_settles_once_the_actor_applies_recorded_output() {
    if crate::retained_fixture::run_isolated() {
        return;
    }
    let Some(root) = isolated() else { return };
    let fixture = Fixture::with_provider(root, Some(SPLIT_THIRD_FRAME));
    let readiness = || fixture.handle().check_update_readiness();
    fixture.prompt_held_turn();
    wait(
        || {
            fixture.provider_recorded_third_frame()
                && fixture.handle().attachment_snapshot().busy
                && readiness() == Ok(chat::runtime::UpdateReadiness::Unready)
        },
        "the actor never held the provider's partial third frame",
    );
    assert!(!fixture.actor_applied_third_frame());
    fs::write(fixture.root.join("third-frame-rest"), b"rest").unwrap();
    wait(
        || fixture.actor_applied_third_frame(),
        "the actor did not apply the completed third frame",
    );
    assert_eq!(readiness(), Ok(chat::runtime::UpdateReadiness::Busy));
    fs::write(fixture.root.join("lease-third-frame-release"), b"finish").unwrap();
    wait(
        || fixture.root.join("provider-done").exists(),
        "the held turn did not finish",
    );
}

/// A provider still taking in output it accepted, as the last output of a
/// turn an update just interrupted, makes the confirmed preparation busy
/// rather than refused: nothing is prepared, and the update asks again once
/// it settles (#5767).
#[test]
#[cfg_attr(
    target_os = "macos",
    ignore = "the retained fixture adopts escaped descendants as a subreaper, which Darwin lacks (#4045)"
)]
fn a_confirmed_preparation_is_busy_while_a_provider_settles_accepted_output() {
    if crate::retained_fixture::run_isolated() {
        return;
    }
    let Some(root) = isolated() else { return };
    let fixture = Fixture::with_provider(root, Some(SPLIT_THIRD_FRAME));
    let reviewed = super::super::state::update::inspect(
        &fixture.host,
        crate::update::impact::Policy::WhenIdle,
        false,
    )
    .unwrap();
    assert!(reviewed.ready(), "{reviewed:?}");
    fixture.prompt_held_turn();
    wait(
        || {
            fixture.provider_recorded_third_frame()
                && fixture.handle().check_update_readiness()
                    == Ok(chat::runtime::UpdateReadiness::Unready)
        },
        "the actor never held the provider's partial third frame",
    );
    let confirmed = super::super::state::update::inspect(
        &fixture.host,
        crate::update::impact::Policy::WhenIdle,
        false,
    )
    .unwrap();
    let prepare = |impact| {
        super::super::client::process_request(
            &fixture.host,
            0,
            ClientRequest::PrepareConfirmedUpgrade {
                impact,
                relaunch_agents: false,
            },
        )
        .unwrap_err()
    };
    // Settling does not cover a change the person did not confirm.
    let mut changed = confirmed.clone();
    changed.sessions[0].identity.push_str(" replaced");
    assert_eq!(prepare(changed).code, ProtocolErrorCode::InvalidRequest);
    assert_eq!(
        prepare(confirmed),
        ProtocolError::daemon_busy(),
        "a settling provider refused the preparation"
    );
    fs::write(fixture.root.join("third-frame-rest"), b"rest").unwrap();
    fs::write(fixture.root.join("lease-third-frame-release"), b"finish").unwrap();
    wait(
        || fixture.root.join("provider-done").exists(),
        "the held turn did not finish",
    );
}

#[test]
fn real_helper_resolution_grant_is_single_use_and_connection_scoped() {
    #[cfg(target_os = "linux")]
    if crate::retained_fixture::run_isolated() {
        return;
    }
    let Some(root) = isolated() else { return };
    let mut fixture = Fixture::new(root);
    fixture.rotate_host();
    fixture.no_prompt();
    let resolved = fixture.resolve(11, &fixture.original).unwrap();
    assert!(resolved.launch.session_id.is_none());
    // Another registered connection's ordinary Attach cannot steal this grant.
    assert!(matches!(
        fixture.attach(12, &resolved),
        Ok(ServerResponse::ChatAttached { .. })
    ));
    assert!(matches!(
        fixture.host.lock().unwrap().chat_resolutions.get(&11),
        Some(upgrade_resolution::Attempt::Ready(_))
    ));
    assert!(matches!(
        fixture.attach(11, &resolved),
        Ok(ServerResponse::ChatAttached { .. })
    ));
    assert!(fixture.spent(11));
    assert!(fixture.attach(11, &resolved).is_err());
    assert!(fixture.spent(11));
    // Every attempted Attach consumes the grant, including a wrong descriptor.
    let resolved = fixture.resolve(11, &fixture.original).unwrap();
    let mut wrong = resolved.clone();
    wrong
        .launch
        .recipe
        .arguments
        .push("--foreign-recipe".into());
    assert!(fixture.attach(11, &wrong).is_err());
    assert!(fixture.spent(11));
    assert!(
        fixture.host.lock().unwrap().chats[&resolved.id]
            .stream()
            .subscribers
            .contains_key(&11),
        "failed grant must preserve a preexisting ordinary/successful subscription"
    );
    assert!(fixture.attach(11, &resolved).is_err());
    let retry = fixture.resolve(11, &fixture.original).unwrap();
    assert_eq!(retry, resolved);
    assert!(matches!(
        fixture.attach(11, &retry),
        Ok(ServerResponse::ChatAttached { .. })
    ));

    // Expiration is a deterministic counterfactual on a real issued grant;
    // no manufactured grant and no clock sleeps authorize the attachment.
    let expired = fixture.resolve(11, &fixture.original).unwrap();
    upgrade_resolution::expire_for_test(&fixture.host, 11);
    assert!(fixture.attach(11, &expired).is_err());
    assert!(fixture.spent(11));
    assert!(fixture.attach(11, &expired).is_err());
    let renewed = fixture.resolve(11, &fixture.original).unwrap();
    assert!(matches!(
        fixture.attach(11, &renewed),
        Ok(ServerResponse::ChatAttached { .. })
    ));
    // A failed fresh Resolve invalidates a prior ready grant as well.
    fixture.resolve(11, &fixture.original).unwrap();
    let mut wrong_source = fixture.original.clone();
    wrong_source.launch.recipe.program = "/foreign/claude".into();
    assert!(fixture.resolve(11, &wrong_source).is_err());
    assert!(fixture.spent(11));
    fixture.resolve(11, &fixture.original).unwrap();
    drop(fixture.host.lock().unwrap().unregister_client(11));
    assert!(
        !fixture
            .host
            .lock()
            .unwrap()
            .chat_resolutions
            .contains_key(&11)
    );
    assert!(fixture.resolve(11, &fixture.original).is_err());
    assert!(
        !fixture
            .host
            .lock()
            .unwrap()
            .chat_resolutions
            .contains_key(&11)
    );
    fixture.host.lock().unwrap().register_client(11);
    fixture.resolve(11, &fixture.original).unwrap();
    fixture.host.lock().unwrap().forget_client_delivery(11);
    assert!(
        !fixture
            .host
            .lock()
            .unwrap()
            .chat_resolutions
            .contains_key(&11)
    );
    assert!(fixture.resolve(11, &fixture.original).is_err());
    assert!(
        !fixture
            .host
            .lock()
            .unwrap()
            .chat_resolutions
            .contains_key(&11)
    );
    fixture.no_prompt();
    assert_eq!(
        fixture.handle().actor_identity(),
        Some(fixture.identity.clone())
    );
}

#[test]
fn real_helper_epoch_rotation_between_resolve_and_attach_rejects_old_proxy() {
    #[cfg(target_os = "linux")]
    if crate::retained_fixture::run_isolated() {
        return;
    }
    let Some(root) = isolated() else { return };
    let mut fixture = Fixture::new(root);
    fixture.rotate_host();
    let resolved = fixture.resolve(11, &fixture.original).unwrap();
    let old = fixture.handle();
    let proof = fixture.host.lock().unwrap().proof().clone();
    // Actual authenticated attach rotates the helper epoch without changing
    // the HOST record, actor UUID, provider process, source or execution ID.
    let replacement =
        Handle::adopt_remote(&fixture.identity.record, resolved.clone(), proof, |_| {}).unwrap();
    assert!(replacement.same_actor(&old));
    assert!(!replacement.same_attachment(&old));
    assert!(
        fixture.attach(11, &resolved).is_err(),
        "same actor UUID must not authorize a stale helper epoch"
    );
    assert!(fixture.spent(11));
    assert!(fixture.attach(11, &resolved).is_err());
    assert!(
        !fixture.host.lock().unwrap().chats[&resolved.id]
            .stream()
            .subscribers
            .contains_key(&11),
        "failed hydration must roll back its provisional subscription"
    );
    fixture
        .host
        .lock()
        .unwrap()
        .chats
        .get_mut(&resolved.id)
        .unwrap()
        .set_handle_for_test(replacement);
    let retry = fixture.resolve(11, &fixture.original).unwrap();
    assert!(matches!(
        fixture.attach(11, &retry),
        Ok(ServerResponse::ChatAttached { .. })
    ));
    fixture.no_prompt();
    assert_eq!(
        fixture.handle().actor_identity(),
        Some(fixture.identity.clone())
    );
}

#[test]
fn queue_recipient_scope_reports_the_live_actors_captured_account() {
    #[cfg(target_os = "linux")]
    if crate::retained_fixture::run_isolated() {
        return;
    }
    let Some(root) = isolated() else { return };
    let fixture = Fixture::new(root);
    fixture
        .handle()
        .command(chat::Command::Prompt {
            text: "Confirm this offline fixture conversation".into(),
            attachments: Vec::new(),
            mode: chat::PromptMode::Send,
        })
        .unwrap();
    wait(
        || fixture.root.join("provider-done").exists(),
        "offline turn did not finish",
    );
    let recipient = fixture.publicly_attached_identity(None, "queue recipient was not confirmed");
    let captured = fixture.handle().launch_account_scope().cloned().unwrap();
    let ask = |session| {
        super::super::client::process_request(
            &fixture.host,
            0,
            ClientRequest::ChatQueueRecipientScope { session },
        )
        .map(|(response, _, _)| response)
    };
    let expected = ServerResponse::ChatQueueRecipientScope {
        source: recipient.id,
        account_scope: Some(captured.queue_fingerprint()),
    };
    assert_eq!(ask(recipient.clone()).unwrap(), expected);
    let mut wrong = recipient.clone();
    wrong
        .launch
        .recipe
        .arguments
        .push("--different-source".into());
    assert_eq!(
        ask(wrong.clone()).unwrap(),
        ServerResponse::ChatQueueRecipientScope {
            source: recipient.id,
            account_scope: None,
        }
    );
    wrong.proof.as_mut().unwrap().host_incarnation = "another-daemon".into();
    assert_eq!(
        ask(wrong).unwrap_err().code,
        ProtocolErrorCode::ProofMismatch
    );

    // Same argv, path and provider ID, different directory inode. The
    // running helper still owns the account it captured before the swap.
    let moved = fixture.root.join("original-account");
    fs::rename(&captured.canonical_home, &moved).unwrap();
    fs::create_dir(&captured.canonical_home).unwrap();
    assert!(captured.revalidate().is_err());
    assert_eq!(ask(recipient).unwrap(), expected);
    fs::remove_dir(&captured.canonical_home).unwrap();
    fs::rename(moved, &captured.canonical_home).unwrap();
}

#[test]
fn real_helper_resolution_learns_only_provider_confirmed_pre_id_identity() {
    #[cfg(target_os = "linux")]
    if crate::retained_fixture::run_isolated() {
        return;
    }
    let Some(root) = isolated() else { return };
    let mut fixture = Fixture::new(root);
    fixture.rotate_host();
    let before = fixture.resolve(11, &fixture.original).unwrap();
    assert!(before.launch.session_id.is_none());
    fixture.attach(11, &before).unwrap();
    fixture.no_prompt();
    let scope = fixture.handle().launch_account_scope().cloned().unwrap();

    fixture
        .handle()
        .command(chat::Command::Prompt {
            text: "One exact explicit identity confirmation".into(),
            attachments: Vec::new(),
            mode: chat::PromptMode::Send,
        })
        .unwrap();
    wait(
        || fixture.root.join("provider-done").exists(),
        "offline turn did not finish",
    );
    let published = fixture.publicly_attached_identity(
        None,
        "public descriptor never learned the provider-confirmed identity",
    );
    assert_eq!(published.launch.provider, fixture.original.launch.provider);
    assert_eq!(published.launch.recipe, fixture.original.launch.recipe);
    assert_eq!(
        published.proof.as_ref(),
        Some(fixture.host.lock().unwrap().proof())
    );
    assert_eq!(
        published.native_continuity,
        fixture.original.native_continuity
    );
    assert_eq!(
        fixture.handle().actor_identity(),
        Some(fixture.identity.clone())
    );
    assert_eq!(fixture.handle().launch_account_scope(), Ok(&scope));
    let resolved = fixture.resolve(11, &fixture.original).unwrap();
    let confirmed = fixture
        .handle()
        .confirmed_session_id()
        .expect("actual provider confirmation required");
    assert_eq!(
        published.launch.session_id.as_deref(),
        Some(confirmed.as_str())
    );
    assert_eq!(
        resolved.launch.session_id.as_deref(),
        Some(confirmed.as_str())
    );
    assert_eq!(resolved.launch.recipe, fixture.original.launch.recipe);
    assert!(chat::is_upgrade_identity_learning(
        &fixture.original,
        &resolved
    ));
    let ServerResponse::ChatAttached { session, snapshot } = fixture.attach(11, &resolved).unwrap()
    else {
        panic!("expected actual attachment snapshot")
    };
    assert_eq!(session, resolved);
    assert_eq!(snapshot.session_id.as_deref(), Some(confirmed.as_str()));
    assert_eq!(
        fs::read_to_string(fixture.root.join("prompts")).unwrap(),
        "prompt\n",
        "resolve/attach must not repeat the explicit prompt"
    );
    assert_eq!(
        fixture.handle().actor_identity(),
        Some(fixture.identity.clone())
    );
}

#[test]
fn real_helper_epoch_rotation_after_snapshot_rejects_cached_hydration() {
    #[cfg(target_os = "linux")]
    if crate::retained_fixture::run_isolated() {
        return;
    }
    let Some(root) = isolated() else { return };
    let mut fixture = Fixture::new(root);
    fixture.rotate_host();
    let resolved = fixture.resolve(11, &fixture.original).unwrap();
    let original_proxy = fixture.handle();
    let owner = fixture.identity.record.clone();
    let proof = fixture.host.lock().unwrap().proof().clone();
    let requested = resolved.clone();
    let captured = Arc::new(std::sync::Mutex::new(None));
    let hook_result = Arc::clone(&captured);
    // The seam runs after the actual snapshot returns, outside HostLock. Only
    // a real helper adoption rotates the epoch; HOST retains the original Arc.
    let _hook = upgrade_resolution::after_snapshot_for_test(move || {
        let replacement = Handle::adopt_remote(&owner, requested, proof, |_| {}).unwrap();
        *hook_result.lock().unwrap() = Some(replacement);
    });
    assert!(
        fixture.attach(11, &resolved).is_err(),
        "cached hydration must not certify a superseded epoch"
    );
    let replacement = captured
        .lock()
        .unwrap()
        .take()
        .expect("actual after-snapshot hook must run");
    assert!(replacement.same_actor(&original_proxy));
    assert!(!replacement.same_attachment(&original_proxy));
    assert!(
        fixture.handle().same_attachment(&original_proxy),
        "the HOST Arc was not replaced; the final authenticated helper check must reject"
    );
    assert!(fixture.spent(11));
    assert!(
        !fixture.host.lock().unwrap().chats[&resolved.id]
            .stream()
            .subscribers
            .contains_key(&11)
    );
    assert!(fixture.attach(11, &resolved).is_err());
    fixture
        .host
        .lock()
        .unwrap()
        .chats
        .get_mut(&resolved.id)
        .unwrap()
        .set_handle_for_test(replacement);
    let retry = fixture.resolve(11, &fixture.original).unwrap();
    assert!(matches!(
        fixture.attach(11, &retry),
        Ok(ServerResponse::ChatAttached { .. })
    ));
    fixture.no_prompt();
}

#[test]
fn real_helper_explicit_reset_resolves_known_a_to_b_from_authenticated_lineage() {
    #[cfg(target_os = "linux")]
    if crate::retained_fixture::run_isolated() {
        return;
    }
    let Some(root) = isolated() else { return };
    let mut fixture = Fixture::with_reset(root);
    fixture
        .handle()
        .command(chat::Command::Prompt {
            text: "One exact turn before provider reset".into(),
            attachments: Vec::new(),
            mode: chat::PromptMode::Send,
        })
        .unwrap();
    wait(
        || fixture.root.join("provider-done").exists(),
        "initial provider turn did not finish",
    );
    let issued_a =
        fixture.publicly_attached_identity(None, "HOST never published actual identity A");
    assert!(
        fixture.host.lock().unwrap().chats[&fixture.original.id]
            .session()
            .launch
            .session_id
            .is_none(),
        "issued startup descriptor remains immutable"
    );
    let a = issued_a.launch.session_id.clone().unwrap();
    assert_eq!(
        fixture.handle().confirmed_session_id().as_deref(),
        Some(a.as_str())
    );
    fs::write(fixture.root.join("reset-now"), b"provider reset").unwrap();
    wait(
        || fixture.root.join("reset-sent").exists(),
        "provider did not emit reset",
    );
    wait(
        || fixture.handle().confirmed_session_id().is_none(),
        "HOST did not observe reset before the next identity",
    );
    // The new identity arrives in a later frame, after the one-shot hidden
    // output observation has been consumed. No visibility/rearm/refresh may
    // be needed to learn semantic metadata from this frame.
    fs::write(fixture.root.join("identity-now"), b"next identity").unwrap();
    wait(
        || fixture.root.join("reset-id").exists(),
        "provider did not emit its explicit reset/new identity",
    );
    let b = fs::read_to_string(fixture.root.join("reset-id")).unwrap();
    assert_ne!(a, b);
    let issued_b =
        fixture.publicly_attached_identity(Some(&b), "HOST never published actual identity B");
    assert_eq!(issued_b.launch.session_id.as_deref(), Some(b.as_str()));
    fixture.rotate_host();
    let resolved = fixture
        .resolve(11, &issued_a)
        .expect("RETAINED_PUBLIC_ISSUED_A_MUST_RESOLVE_AFTER_RESET_AND_HOST_LOSS");
    assert_eq!(resolved.launch.session_id.as_deref(), Some(b.as_str()));
    assert_eq!(resolved.launch.recipe, issued_a.launch.recipe);
    assert!(
        !chat::is_upgrade_recovery(&issued_a, &resolved),
        "ordinary persistence predicate must stay strict for known A to B"
    );
    assert!(
        !chat::is_upgrade_identity_learning(&issued_a, &resolved),
        "this is not unnamed identity learning"
    );
    let ServerResponse::ChatAttached { session, snapshot } = fixture.attach(11, &resolved).unwrap()
    else {
        panic!("expected actual resolved attachment")
    };
    assert_eq!(session, resolved);
    assert_eq!(snapshot.session_id.as_deref(), Some(b.as_str()));
    assert_eq!(
        fixture.handle().actor_identity(),
        Some(fixture.identity.clone())
    );
    assert_eq!(
        fs::read_to_string(fixture.root.join("prompts")).unwrap(),
        "prompt\n",
        "recovery/reset must not resend or synthesize a prompt"
    );
}

#[test]
fn real_helper_snapshot_publication_rechecks_exact_host_binding() {
    #[cfg(target_os = "linux")]
    if crate::retained_fixture::run_isolated() {
        return;
    }
    let Some(root) = isolated() else { return };
    for replace_proxy in [false, true] {
        let mut fixture = Fixture::new(root.clone());
        fixture.rotate_host();
        let resolved = fixture.resolve(11, &fixture.original).unwrap();
        let original = fixture.handle();
        let host = Arc::clone(&fixture.host);
        let id = resolved.id;
        let owner = fixture.identity.record.clone();
        let proof = fixture.host.lock().unwrap().proof().clone();
        let requested = resolved.clone();
        let _hook = upgrade_resolution::after_snapshot_for_test(move || {
            // Deliberate published-binding counterfactual at the production
            // hydration boundary, not a claimed native interleaving. The proxy
            // replacement uses a real helper adoption/epoch; the other case
            // changes only HOST's execution instance to isolate that guard.
            let replacement = replace_proxy
                .then(|| Handle::adopt_remote(&owner, requested, proof, |_| {}).unwrap());
            let mut state = host.lock().unwrap();
            let record = state.chats.get_mut(&id).unwrap();
            if let Some(handle) = replacement {
                record.set_handle_for_test(handle);
            } else {
                record.set_execution_instance_for_test(uuid::Uuid::new_v4());
            }
        });
        assert!(
            fixture.attach(11, &resolved).is_err(),
            "changed HOST binding must not publish hydrated attachment"
        );
        assert!(fixture.spent(11));
        if replace_proxy {
            assert!(fixture.handle().same_actor(&original));
            assert!(!fixture.handle().same_attachment(&original));
        } else {
            assert!(fixture.handle().same_attachment(&original));
        }
        fixture.no_prompt();
    }
}

// Append inside the existing retained_resolution_tests module, where Fixture
// and isolated() retain their original bounded real-helper ownership mechanics.
#[test]
fn real_retirement_commit_failure_cannot_reinstall_a_completed_cleanup_owner() {
    #[cfg(target_os = "linux")]
    if crate::retained_fixture::run_isolated() {
        return;
    }
    let Some(root) = isolated() else { return };
    let mut fixture = Fixture::new(root);
    let original_scope = fixture.handle().launch_account_scope().unwrap().clone();
    assert!(fixture.original.launch.session_id.is_none());
    assert!(original_scope.revalidate().is_ok());
    fixture.rotate_host_without_discovery();
    assert!(fixture.host.lock().unwrap().chats.is_empty());

    // Same actual durable-commit failure as the existing unattached-cleanup
    // fixture: teardown succeeds, but its exact cleanup owner must remain
    // retryable until the Registry can record the real retirement receipt.
    let fault = rusqlite::Connection::open(fixture.root.join("registry.sqlite3")).unwrap();
    fault
        .execute_batch(
            "CREATE TRIGGER reject_reinstall_retirement BEFORE INSERT ON native_actor_retirements \
         BEGIN SELECT RAISE(ABORT, 'fixture reinstall retirement commit failure'); END;",
        )
        .unwrap();
    assert!(
        super::native_cleanup::close_from_pane(&fixture.host, &fixture.original)
            .is_err_and(|error| error.contains("fixture reinstall retirement commit failure"))
    );
    assert!(!fixture.identity.record.root.is_current());
    assert!(fixture.identity.record.holder.reaped());
    let cleanup_handle = fixture.handle();
    assert!(cleanup_handle.is_close_only());
    let cleanup_source = fixture.host.lock().unwrap().chats[&fixture.original.id]
        .session()
        .clone();
    let registry = super::super::agent_execution::registry(&fixture.host).unwrap();
    let ownership = registry
        .lock()
        .unwrap()
        .native_actor_ownership(fixture.identity.instance)
        .unwrap()
        .unwrap();
    assert_eq!(ownership.owner(), &fixture.identity.record);
    assert_eq!(ownership.scope(), Ok(&original_scope));
    assert!(
        registry
            .lock()
            .unwrap()
            .native_actor_retirement(fixture.identity.instance)
            .unwrap()
            .is_none()
    );

    // Exercise the real registered-client public Resolve path. No normal
    // installation or flag clearing is allowed to turn completed cleanup into
    // an input attachment, even though the requested pre-ID alias was issued.
    assert!(fixture.resolve(11, &fixture.original).is_err());
    assert!(fixture.spent(11));
    assert!(fixture.attach(11, &cleanup_source).is_err());
    {
        let state = fixture.host.lock().unwrap();
        let record = &state.chats[&fixture.original.id];
        assert!(record.handle().same_attachment(&cleanup_handle));
        assert!(record.handle().is_close_only());
        assert_eq!(record.session(), cleanup_source);
        assert_eq!(record.execution_instance(), fixture.identity.instance);
        assert!(!record.has_subscribers());
        assert!(state.chat_spawning.is_empty());
    }
    assert_eq!(
        registry
            .lock()
            .unwrap()
            .native_actor_ownership(fixture.identity.instance)
            .unwrap(),
        Some(ownership)
    );
    assert!(!fixture.identity.record.root.is_current());
    assert!(fixture.identity.record.holder.reaped());
    fixture.no_prompt();

    // Remove only this fixture's fault and finish the original cleanup retry;
    // no replacement provider or new launch recipe is involved.
    fault
        .execute_batch("DROP TRIGGER reject_reinstall_retirement;")
        .unwrap();
    drop(fault);
    super::native_cleanup::close_from_pane(&fixture.host, &fixture.original).unwrap();
    assert!(
        !fixture
            .host
            .lock()
            .unwrap()
            .chats
            .contains_key(&fixture.original.id)
    );
    let retirement = registry
        .lock()
        .unwrap()
        .native_actor_retirement(fixture.identity.instance)
        .unwrap()
        .unwrap();
    assert_eq!(retirement.owner(), &fixture.identity.record);
    assert_eq!(retirement.scope(), Ok(&original_scope));
    fixture.no_prompt();
}

/// How an agent came to have ended before the daemon that hosted it did.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Ended {
    Killed,
    ByItself,
    PausedForIdleness,
}

/// A chat whose agent ended while its helper stayed, under the daemon that an
/// `updates` updates started. Returns it with the descriptor its window saved
/// before the first.
fn ended_before_updates(root: PathBuf, how: Ended, updates: usize) -> (Fixture, Session) {
    ended_with(root, how, updates, &[], |_| {})
}

/// As [`ended_before_updates`], launched with `options` too, and where its
/// person had made `choices` in it.
fn ended_with(
    root: PathBuf,
    how: Ended,
    updates: usize,
    options: &[&str],
    choices: impl FnOnce(&Handle),
) -> (Fixture, Session) {
    fs::write(root.join("persist-history"), b"").unwrap();
    let mut fixture = Fixture::launched(
        root,
        Some((
            "        (root/'provider-done').write_text('done')",
            r#"        (root/'provider-done').write_text('done')
        if (root/'end-after-turn').exists(): sys.exit(0)"#,
        )),
        options,
    );
    fixture
        .handle()
        .command(chat::Command::Prompt {
            text: "A turn that finished before the update".into(),
            attachments: Vec::new(),
            mode: chat::PromptMode::Send,
        })
        .unwrap();
    wait(
        || fixture.root.join("provider-done").exists(),
        "the offline turn did not finish",
    );
    let saved = fixture.publicly_attached_identity(None, "the conversation was not confirmed");
    let handle = fixture.handle();
    choices(&handle);
    match how {
        Ended::Killed => stop_fixture_process(&fixture.identity.record.root),
        Ended::ByItself => {
            fs::write(fixture.root.join("end-after-turn"), b"").unwrap();
            handle
                .command(chat::Command::Prompt {
                    text: "A last turn".into(),
                    attachments: Vec::new(),
                    mode: chat::PromptMode::Send,
                })
                .unwrap();
        }
        Ended::PausedForIdleness => wait(
            || {
                handle
                    .try_retire_idle_provider(
                        handle.resident_generation(),
                        crate::daemon::owned_children::DetachedWork::Spare,
                    )
                    .unwrap_or(false)
            },
            "the idle agent was not paused",
        ),
    }
    wait(|| handle.is_completed(), "the agent did not end");
    assert_eq!(handle.provider_parked(), how == Ended::PausedForIdleness);
    drop(handle);
    for _ in 0..updates {
        if how == Ended::Killed {
            fixture.rotate_host();
            assert!(fixture.handle().is_completed());
        } else {
            // Nothing is left to answer for, so the daemon finishes the helper
            // as it starts.
            fixture.rotate_host_without_discovery();
            restore_orphaned_native(&fixture.host, &[]).unwrap();
            assert!(fixture.host.lock().unwrap().chats.is_empty(), "{how:?}");
            assert!(!fixture.identity.record.holder.is_current(), "{how:?}");
        }
    }
    (fixture, saved)
}

fn prepare_resume(fixture: &Fixture, source: &Session) -> Session {
    let ServerResponse::ChatResumePrepared { session } = process(
        &fixture.host,
        11,
        ClientRequest::ChatPrepareResume {
            source: source.clone(),
        },
    )
    .unwrap() else {
        panic!("wrong resume response")
    };
    session
}

/// Its window has the descriptor of the daemon before the update. The chat
/// opens with its messages, and continues once its helper is proved gone.
fn opens_and_continues_after(how: Ended, updates: usize) {
    let Some(root) = isolated() else { return };
    let (fixture, saved) = ended_before_updates(root, how, updates);
    let shown = if how == Ended::Killed {
        opens_from_its_helper(&fixture, &saved)
    } else {
        // Its window shows the saved conversation once it hears this.
        let refusal = super::upgrade_resolution::resolve_existing(&fixture.host, 11, &saved)
            .expect_err("no helper has the chat");
        assert_eq!(
            refusal.code,
            ProtocolErrorCode::TerminalNotFound,
            "{refusal:?}"
        );
        assert!(
            refusal.retryable,
            "a window asks to continue only such a chat"
        );
        saved.clone()
    };
    continues_once(&fixture, how, &saved, &shown);
}

fn launches(fixture: &Fixture) -> Vec<String> {
    fs::read_to_string(fixture.root.join("launches"))
        .unwrap()
        .lines()
        .map(str::to_owned)
        .collect()
}

/// The chat as the helper of its killed agent still has it.
fn opens_from_its_helper(fixture: &Fixture, saved: &Session) -> Session {
    // A window asks again whenever it is shown, and gets the same each time.
    let resolved = fixture.resolve(11, saved).unwrap();
    assert_eq!(fixture.resolve(11, saved).unwrap(), resolved);
    assert!(
        chat::is_upgrade_recovery(saved, &resolved),
        "a window takes only this for the chat it saved"
    );
    let ServerResponse::ChatAttached { session, snapshot } = fixture.attach(11, &resolved).unwrap()
    else {
        panic!("expected the ended chat's attachment")
    };
    assert_eq!(session.launch.session_id, saved.launch.session_id);
    assert!(
        serde_json::to_string(&snapshot.items)
            .unwrap()
            .contains("FRAME_000|"),
        "its messages are shown"
    );
    let mut foreign = saved.clone();
    foreign.launch.recipe.arguments.push("--foreign".into());
    assert!(fixture.resolve(12, &foreign).is_err());
    session
}

/// A message in the opened chat, `shown`, starts one agent on its conversation.
fn continues_once(fixture: &Fixture, how: Ended, saved: &Session, shown: &Session) {
    continues_as(fixture, how, saved, shown, |_| {});
}

/// As [`continues_once`], where the next agent is as `told` of the chat.
fn continues_as(
    fixture: &Fixture,
    how: Ended,
    saved: &Session,
    shown: &Session,
    told: impl FnOnce(&Handle),
) {
    assert_eq!(
        launches(fixture).len(),
        1,
        "{how:?}: opening it starts no agent"
    );

    let next = prepare_resume(fixture, shown);
    assert_ne!(next.id, saved.id, "{how:?}: a message starts a new agent");
    assert_eq!(next.launch.session_id, saved.launch.session_id);
    assert!(chat::is_retained_resume_successor(shown, &next));
    assert!(!fixture.identity.record.holder.is_current());
    assert!(
        super::super::agent_execution::registry(&fixture.host)
            .unwrap()
            .lock()
            .unwrap()
            .native_actor_retirement(fixture.identity.instance)
            .unwrap()
            .is_some(),
        "{how:?}: only once the ended helper is proved gone"
    );

    let start = || {
        process(
            &fixture.host,
            11,
            ClientRequest::ChatStart {
                session: next.clone(),
                source: None,
                terminate_source: false,
                execution_environment: Default::default(),
            },
        )
    };
    start().unwrap();
    let successor = fixture.host.lock().unwrap().chats[&next.id].handle();
    wait(
        || successor.attachment_snapshot().ready,
        "the successor did not start",
    );
    // Whatever a repeated request is answered, it starts nothing.
    let _ = start();
    assert_eq!(
        launches(fixture)[1..],
        [saved.launch.session_id.clone().unwrap()],
        "{how:?}: one agent resumes the conversation"
    );
    told(&successor);
    successor.close().unwrap();
    successor.finish_retained_close().unwrap();
}

/// The settings of a chat: its mode, its model and its effort.
type Has<'a> = (&'a str, &'a str, Option<&'a str>);

/// Whether the agent of `handle` has the settings `has`.
fn is_in(handle: &Handle, (mode, model, effort): Has) -> bool {
    handle.permission_mode().as_deref() == Some(mode)
        && handle.snapshot(None).is_some_and(|shown| {
            shown.selected_model.as_deref() == Some(model) && shown.reasoning.as_deref() == effort
        })
}

/// A chat launched with `options`, whose agent ended `how` after its person had
/// it go on with `chosen`, and that an update passed since.
fn ended_in(root: PathBuf, how: Ended, options: &[&str], chosen: Has) -> (Fixture, Session) {
    fs::write(
        root.join("models.json"),
        r#"[{"value":"default","displayName":"Default","supportsEffort":true,"supportedEffortLevels":["low","high"]},
            {"value":"opus","displayName":"Opus","supportsEffort":true,"supportedEffortLevels":["low","high"]}]"#,
    )
    .unwrap();
    ended_with(root, how, 1, options, |handle| {
        let (mode, model, effort) = chosen;
        handle.set_visible(true);
        for choice in [
            chat::Command::SetPermissionMode { mode: mode.into() },
            chat::Command::SetModel {
                model: model.into(),
                reasoning: effort.map(str::to_owned),
            },
        ] {
            handle.command(choice).unwrap();
        }
        wait(|| is_in(handle, chosen), "the choices were not taken");
    })
}

/// What a window that only reads the chat `saved` is told of its settings.
fn told(
    fixture: &Fixture,
    saved: &Session,
) -> super::super::agent_execution::continuation::GoesOnWith {
    let mut read = saved.clone();
    read.id = TerminalId::new();
    read.proof = None;
    super::super::agent_execution::continuation::goes_on_with(&fixture.host, &read)
}

/// What a chat's agent ended with is what the next one starts with, so a window
/// that only reads the chat meanwhile is told just that.
fn opens_with_what_it_ended_with(how: Ended, options: &[&str], chosen: Has) {
    let Some(root) = isolated() else { return };
    let (fixture, saved) = ended_in(root, how, options, chosen);
    let told = told(&fixture, &saved);
    let model = told.model.expect("the model is told");
    assert_eq!(
        (
            told.mode.as_deref(),
            model.id.as_str(),
            model.reasoning.as_deref()
        ),
        (Some(chosen.0), chosen.1, chosen.2),
        "{how:?}"
    );
    continues_as(&fixture, how, &saved, &saved, |successor| {
        successor.set_visible(true);
        wait(
            || is_in(successor, chosen),
            "the next agent has others than were told",
        );
    });
}

#[test]
fn a_chat_whose_agent_ended_by_itself_opens_with_the_settings_it_goes_on_with() {
    #[cfg(target_os = "linux")]
    if crate::retained_fixture::run_isolated() {
        return;
    }
    opens_with_what_it_ended_with(Ended::ByItself, &[], ("plan", "opus", Some("low")));
}

/// A model's default effort, and the default model, are choices too. What the
/// chat was launched with doesn't come back in their place.
#[test]
fn a_chat_paused_for_being_idle_opens_with_the_defaults_it_goes_on_with() {
    #[cfg(target_os = "linux")]
    if crate::retained_fixture::run_isolated() {
        return;
    }
    opens_with_what_it_ended_with(
        Ended::PausedForIdleness,
        &["--model=opus", "--effort=high"],
        ("plan", "default", None),
    );
}

/// The next agent can start with what an earlier one left, where the last never
/// got to go on with the conversation or left no proof. Then nothing is told
/// rather than what the chat was launched with.
#[test]
fn a_chat_whose_last_agent_left_nothing_is_not_said_to_have_other_settings() {
    #[cfg(target_os = "linux")]
    if crate::retained_fixture::run_isolated() {
        return;
    }
    let Some(root) = isolated() else { return };
    let chosen = ("plan", "opus", Some("low"));
    let options = ["--model=default", "--effort=high"];
    let (fixture, saved) = ended_in(root, Ended::PausedForIdleness, &options, chosen);
    let start = |source: &Session| {
        let next = prepare_resume(&fixture, source);
        let started = process(
            &fixture.host,
            11,
            ClientRequest::ChatStart {
                session: next.clone(),
                source: None,
                terminate_source: false,
                execution_environment: Default::default(),
            },
        );
        (next, started)
    };
    let handle_of = |id| {
        let state = fixture.host.lock().unwrap();
        state.chats.get(&id).map(|record| record.handle())
    };

    let refusal = fixture.root.join("home/.claude/refuse-start");
    fs::write(&refusal, "").unwrap();
    let (refused, _) = start(&saved);
    wait(
        || handle_of(refused.id).is_none_or(|handle| handle.is_completed()),
        "the agent that can't start did not end",
    );
    fs::remove_file(refusal).unwrap();
    let after_refusal = told(&fixture, &saved);

    let (next, started) = start(&saved);
    started.unwrap();
    let handle = handle_of(next.id).unwrap();
    handle.set_visible(true);
    wait(
        || handle.attachment_snapshot().ready && handle.snapshot(None).is_some(),
        "the next agent did not start",
    );
    let has = handle.snapshot(None).unwrap();
    let agrees = |told: super::super::agent_execution::continuation::GoesOnWith,
                  has: &chat::Snapshot| {
        let mode = told.mode.is_none() || told.mode == has.permission_mode;
        let model = told.model.as_ref().is_none_or(|model| {
            Some(&model.id) == has.selected_model.as_ref() && model.reasoning == has.reasoning
        });
        assert!(
            mode && model,
            "told {told:?} instead of {:?} {:?} {:?}",
            has.permission_mode,
            has.selected_model,
            has.reasoning
        );
    };
    agrees(after_refusal, &has);

    let helper = handle.actor_identity().unwrap().record;
    for process in [&helper.holder, &helper.root] {
        stop_fixture_process(process);
    }
    wait(|| handle.lost_helper(), "the loss was not noticed");
    let after_loss = told(&fixture, &saved);
    drop(handle);
    wait(
        || !super::retained_actor::settle_lost_helpers(&fixture.host),
        "the lost agent was not settled",
    );
    let (last, started) = start(&next);
    started.unwrap();
    let handle = handle_of(last.id).unwrap();
    handle.set_visible(true);
    wait(
        || handle.attachment_snapshot().ready && handle.snapshot(None).is_some(),
        "the last agent did not start",
    );
    agrees(after_loss, &handle.snapshot(None).unwrap());
    handle.close().unwrap();
    handle.finish_retained_close().unwrap();
}

#[test]
fn a_chat_whose_agent_was_killed_opens_and_continues_after_an_update() {
    #[cfg(target_os = "linux")]
    if crate::retained_fixture::run_isolated() {
        return;
    }
    opens_and_continues_after(Ended::Killed, 1);
}

#[test]
fn a_chat_whose_agent_ended_by_itself_opens_and_continues_after_an_update() {
    #[cfg(target_os = "linux")]
    if crate::retained_fixture::run_isolated() {
        return;
    }
    opens_and_continues_after(Ended::ByItself, 1);
}

#[test]
fn a_chat_paused_for_being_idle_opens_and_continues_after_an_update() {
    #[cfg(target_os = "linux")]
    if crate::retained_fixture::run_isolated() {
        return;
    }
    opens_and_continues_after(Ended::PausedForIdleness, 1);
}

/// One that an earlier update already left stuck: its window still has the
/// descriptor of the first daemon, and never saw the second.
#[test]
fn a_chat_stranded_by_an_earlier_update_opens_and_continues_after_the_next() {
    #[cfg(target_os = "linux")]
    if crate::retained_fixture::run_isolated() {
        return;
    }
    opens_and_continues_after(Ended::Killed, 2);
}

/// An older window, or a phone, continues it with the descriptor it saved
/// before the update.
#[test]
fn a_saved_descriptor_from_before_the_update_continues_an_ended_chat() {
    #[cfg(target_os = "linux")]
    if crate::retained_fixture::run_isolated() {
        return;
    }
    let Some(root) = isolated() else { return };
    let (fixture, saved) = ended_before_updates(root, Ended::Killed, 1);
    let mut foreign = saved.clone();
    foreign.launch.recipe.arguments.push("--foreign".into());
    assert!(
        !super::retained_actor::finish_exited_attachment_for_start(&fixture.host, &foreign)
            .unwrap(),
        "a descriptor this daemon can't prove ends nothing"
    );
    let next = prepare_resume(&fixture, &saved);
    assert_ne!(next.id, saved.id);
    assert_eq!(next.launch.session_id, saved.launch.session_id);
    assert!(!fixture.identity.record.root.is_current());
}
