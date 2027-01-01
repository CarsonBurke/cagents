use super::*;

#[test]
fn pre_pinning_startup_drains_old_receipts_and_keeps_legacy_seals() {
    use crate::agent_execution::mailbox::{FrameEvidence, FramedPrompt, Message, Party, State};

    let source = fixture_source();
    let (_, adapter) = chat::protocol::create(&source.launch).unwrap();
    let key = [17u8; 32];
    let startup = json!({
        "protocol": 2,
        "source": source,
        "program": "claude",
        "arguments": [],
        "prepared_identity": adapter.provider_metadata().prepared_claude_identity().unwrap(),
        "environment": {},
        "working_directory": "/",
        "directory_fd": null,
        "directory_identity": null,
        "mailbox_recognition": key,
        "mailbox_recipients": [crate::model::TerminalId::new()],
        "mailbox_batches": 2,
        "provider_directory_observed": false,
        "recovery_environment": {},
    });
    let (helper, daemon) = UnixStream::pair().unwrap();
    let batch = [FrameEvidence {
        digest: [23; 32],
        lengths: vec![16],
    }];
    send(&daemon, &startup, TIMEOUT).unwrap();
    send(&daemon, &batch, TIMEOUT).unwrap();
    send(&daemon, &batch, TIMEOUT).unwrap();
    send(&daemon, &"next request", TIMEOUT).unwrap();

    let startup: Startup = receive(&helper, TIMEOUT).unwrap();
    assert_eq!(startup.protocol, PROTOCOL);
    let recognition = startup
        .mailbox_recognition
        .unwrap()
        .into_recognizer(&helper, startup.mailbox_batches)
        .unwrap();
    assert!(!recognition.has_delivery_lookup());
    let message = Message {
        id: crate::model::MessageId::new(),
        from: Party::user(),
        to: Party::user(),
        reply_to: None,
        body: "legacy delivery".into(),
        wait_until_ms: None,
        state: State::Pending,
        created_ms: 0,
    };
    let prompt = |text| chat::Item {
        id: "courier".into(),
        role: chat::Role::User,
        content: chat::ItemContent::Text {
            text,
            thinking: false,
            phase: Default::default(),
        },
        started_at: None,
        at: None,
    };
    let sealed = Seal::new(key).seal(&message, 0);
    assert!(recognition.recognized(&prompt(sealed)).is_some());
    let recorded = FramedPrompt::batch([&message], 0);
    assert!(recognition.recognized(&prompt(recorded.text)).is_none());
    assert_eq!(receive::<String>(&helper, TIMEOUT).unwrap(), "next request");
}

#[test]
fn an_outcome_cannot_use_a_resident_marker_from_before_its_publication() {
    let actor = RemoteActor::fixture();
    {
        let mut state = actor.0.state.lock().unwrap();
        let state = Arc::make_mut(&mut state);
        state.outbox_latest = 41;
        state.attention_turn = Some((6, 40));
    }
    assert!(actor.attention_turn(Some(42)).is_err());
    {
        let mut state = actor.0.state.lock().unwrap();
        let state = Arc::make_mut(&mut state);
        state.outbox_latest = 42;
        state.attention_turn = Some((7, 41));
    }
    assert_eq!(actor.attention_turn(Some(42)).unwrap(), Some((7, 41)));
}

#[test]
fn a_late_resident_at_the_same_revision_cannot_erase_a_confirmed_turn() {
    let actor = RemoteActor::fixture();
    let stale = actor.0.state.lock().unwrap().as_ref().clone();
    let mut confirmed = stale.clone();
    confirmed.attention_turn = Some((7, 41));
    assert!(actor.publish_resident(confirmed));
    assert!(actor.publish_resident(stale));
    assert_eq!(actor.attention_turn(None).unwrap(), Some((7, 41)));
}

#[test]
fn required_scope_refusal_blocks_launch_and_unavailable_scope_allows_startup() {
    #[cfg(target_os = "linux")]
    if crate::retained_fixture::run_isolated() {
        return;
    }
    const CHILD: &str = "CAGENTS_RETAINED_SCOPE_POLICY_TEST";
    if std::env::var_os(CHILD).is_none() {
        let root = tempfile::tempdir_in("/var/tmp").unwrap();
        let test = thread::current().name().unwrap().to_owned();
        let output = ChildCommand::new(std::env::current_exe().unwrap())
            .args(["--exact", &test, "--nocapture"])
            .env(CHILD, "1")
            .env("XDG_RUNTIME_DIR", root.path())
            .env("XDG_DATA_HOME", root.path().join("data"))
            .env("XDG_CONFIG_HOME", root.path().join("config"))
            .env("XDG_CACHE_HOME", root.path().join("cache"))
            .env("HOME", root.path().join("home"))
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "stdout={} stderr={}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        return;
    }
    #[cfg(target_os = "macos")]
    crate::daemon::adopted_orphans::become_sweeper();
    let root = tempfile::tempdir_in("/var/tmp").unwrap();
    let cwd = root.path().join("cwd");
    let home = root.path().join("claude");
    std::fs::create_dir(&cwd).unwrap();
    std::fs::create_dir(&home).unwrap();
    let marker = root.path().join("initialized");
    let mut source = fixture_source();
    source.launch.recipe.working_directory = cwd.clone();
    source.launch.recipe.environment = BTreeMap::from([
        ("HOME".into(), root.path().to_string_lossy().into_owned()),
        (
            "CLAUDE_CONFIG_DIR".into(),
            home.to_string_lossy().into_owned(),
        ),
    ]);
    source.proof.as_mut().unwrap().boot_id = crate::daemon::read_boot_id().unwrap();
    let proof = source.proof.clone().unwrap();
    let paths = crate::daemon::RuntimePaths::discover().unwrap();
    let _lease = crate::daemon::HostLease::acquire(&paths, &proof).unwrap();
    let (control, parent) = UnixStream::pair().unwrap();
    // The real caller/lease gate is independent of optional cgroup setup.
    authorize(&control, &proof).unwrap();
    let mut wrong = proof.clone();
    wrong.host_incarnation = crate::model::HostIncarnation::new("another-owner");
    assert!(authorize(&control, &wrong).is_err());
    let startup = |protocol| {
        let (spec, adapter) = chat::protocol::create(&source.launch).unwrap();
        let session_id = spec
            .arguments
            .iter()
            .find_map(|argument| argument.strip_prefix("--session-id="))
            .expect("fresh Claude launch must issue a session ID")
            .to_owned();
        let prepared = adapter
            .provider_metadata()
            .prepared_claude_identity()
            .unwrap();
        Startup {
            protocol,
            source: source.clone(),
            program: "/bin/sh".into(),
            arguments: vec![
                "-c".into(),
                r#"IFS= read -r frame || exit 2
id=${frame#*\"request_id\":\"}
id=${id%%\"*}
printf initialized > "$2"
printf '{"type":"control_response","response":{"subtype":"success","request_id":"%s","response":{"current_permission_mode":"default"}}}\n' "$id"
printf '{"type":"system","subtype":"init","session_id":"%s"}\n' "$1"
printf '{"type":"assistant","uuid":"scope-output","message":{"id":"scope-output","role":"assistant","content":[{"type":"text","text":"scope fallback initialized"}]}}\n'
printf '{"type":"result","subtype":"success","is_error":false,"session_id":"%s"}\n' "$1"
"#
                .into(),
                "scope-fixture".into(),
                session_id,
                marker.to_string_lossy().into_owned(),
            ],
            prepared_identity: Some(prepared),
            launch: None,
            acp: None,
            environment: source.launch.recipe.environment.clone(),
            working_directory: cwd.clone(),
            directory_fd: None,
            directory_identity: None,
            mailbox_recognition: Some(StartupRecognition::Legacy([17; 32])),
            mailbox_batches: 0,
            provider_directory_observed: false,
            recovery_environment: BTreeMap::new(),
            opening: Vec::new(),
        }
    };
    let reject = || {
        assert!(
            !marker.exists(),
            "enrollment must precede provider creation"
        );
        let error =
            crate::daemon::process_scope::test_support::rejected_scope_request().unwrap_err();
        assert_eq!(
            error.to_string(),
            "user scope request failed: exit status: 1"
        );
        Err(error)
    };
    let error = Server::start(startup(0), &control, reject, || {})
        .err()
        .unwrap();
    assert!(error.contains("Incompatible retained actor launch"));
    let error = Server::start(startup(PROTOCOL), &control, reject, || {
        panic!("a required enrollment failure must prevent provider creation")
    })
    .err()
    .unwrap();
    assert!(error.contains("Cannot isolate hosted provider: user scope request failed"));
    assert!(!marker.exists());
    let server = Server::start(startup(PROTOCOL), &control, || Ok(()), || {}).unwrap();
    let socket = server.socket.clone();
    let record = server.identity.record.clone();
    // A key-only helper can verify legacy seals, but its daemon still needs
    // to handle receipt-backed prompts.
    use crate::agent_execution::mailbox::{EVIDENCE_CAPABILITY, FRAMES_CAPABILITY};
    assert!(!has_frame_capability(&record, FRAMES_CAPABILITY));
    assert!(!has_frame_capability(&record, EVIDENCE_CAPABILITY));
    // Every helper shows the prompts cagents sends as its notes itself.
    assert!(has_frame_capability(
        &record,
        crate::agent_execution::mailbox::INTERNAL_PROMPTS_CAPABILITY
    ));
    let record_path = registry::directory(Kind::Native)
        .unwrap()
        .join(format!("{}.json", record.terminal));
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        // Completion is published after the exit is applied, so a snapshot
        // taken once completion is seen includes it; one taken before may not.
        if server.actor.is_completed() {
            let snapshot = server.actor.snapshot(None).unwrap();
            assert!(snapshot.exited);
            assert!(snapshot.error.is_none(), "{:?}", snapshot.error);
            assert!(snapshot.items.iter().any(|item| matches!(
                &item.content,
                chat::ItemContent::Text { text, .. } if text == "scope fallback initialized"
            )));
            break;
        }
        assert!(
            Instant::now() < deadline,
            "finite native fixture did not exit"
        );
        thread::sleep(Duration::from_millis(10));
    }
    assert_eq!(std::fs::read(&marker).unwrap(), b"initialized");
    assert!(
        !record.root.is_current(),
        "original provider must be reaped"
    );
    assert!(socket.exists() && record_path.exists());
    struct Serving {
        parent: Option<UnixStream>,
        worker: Option<thread::JoinHandle<Result<(), String>>>,
    }
    impl Drop for Serving {
        fn drop(&mut self) {
            self.parent.take();
            if let Some(worker) = self.worker.take() {
                // The explicit success path checks the result below.
                // Still join on unwind without causing a double panic.
                let _ = worker.join();
            }
        }
    }
    let mut serving = Serving {
        parent: Some(parent),
        worker: Some(thread::spawn(move || {
            let mut server = server;
            server.serve(control, None)
        })),
    };
    let attached: Result<Attached, String> =
        receive(serving.parent.as_ref().unwrap(), TIMEOUT).unwrap();
    assert_eq!(attached.unwrap().identity.record, record);
    // No installation was committed: startup EOF performs the existing
    // normal actor cleanup and removes only its exact socket/record.
    serving.parent.take();
    serving.worker.take().unwrap().join().unwrap().unwrap();
    assert!(!socket.exists() && !record_path.exists());
}

#[cfg(target_os = "linux")] // Beneath a private subreaper, which only Linux has.
#[test]
fn serving_actor_reaps_adopted_orphans_as_they_exit_and_idles_without_a_file_watch() {
    if crate::retained_fixture::run_isolated() {
        return;
    }
    const CHILD: &str = "CAGENTS_RETAINED_ORPHAN_SWEEP_TEST";
    if std::env::var_os(CHILD).is_none() {
        let root = tempfile::tempdir_in("/var/tmp").unwrap();
        let test = thread::current().name().unwrap().to_owned();
        let mut command = ChildCommand::new(std::env::current_exe().unwrap());
        // As in the helper, every thread blocks SIGCHLD before the sweep
        // reads it, including libtest's own.
        // SAFETY: the hook runs only async-signal-safe sigprocmask.
        unsafe {
            std::os::unix::process::CommandExt::pre_exec(
                &mut command,
                crate::daemon::child_events::block_sigchld_for_exec,
            );
        }
        let output = command
            .args(["--exact", &test, "--nocapture"])
            .env(CHILD, "1")
            .env("XDG_RUNTIME_DIR", root.path())
            .env("XDG_DATA_HOME", root.path().join("data"))
            .env("XDG_CONFIG_HOME", root.path().join("config"))
            .env("XDG_CACHE_HOME", root.path().join("cache"))
            .env("HOME", root.path().join("home"))
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "stdout={} stderr={}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        return;
    }
    // This isolated process stands in for the helper: a subreaper that
    // adopts every orphan its provider's tools leave behind.
    assert_eq!(unsafe { libc::prctl(libc::PR_SET_CHILD_SUBREAPER, 1) }, 0);
    let state = |pid: i32| {
        let stat = std::fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
        stat[stat.rfind(')')? + 2..].chars().next()
    };
    let zombies = || {
        crate::daemon::owned_children::direct_children()
            .unwrap()
            .into_iter()
            .filter(|pid| state(*pid) == Some('Z'))
            .count()
    };
    let root = tempfile::tempdir_in("/var/tmp").unwrap();
    let cwd = root.path().join("cwd");
    let home = root.path().join("claude");
    std::fs::create_dir(&cwd).unwrap();
    std::fs::create_dir(&home).unwrap();
    let orphaned = root.path().join("orphaned");
    let mut source = fixture_source();
    source.launch.recipe.working_directory = cwd.clone();
    source.launch.recipe.environment = BTreeMap::from([
        ("HOME".into(), root.path().to_string_lossy().into_owned()),
        (
            "CLAUDE_CONFIG_DIR".into(),
            home.to_string_lossy().into_owned(),
        ),
    ]);
    source.proof.as_mut().unwrap().boot_id = crate::daemon::read_boot_id().unwrap();
    let proof = source.proof.clone().unwrap();
    let paths = crate::daemon::RuntimePaths::discover().unwrap();
    let _lease = crate::daemon::HostLease::acquire(&paths, &proof).unwrap();
    let (control, parent) = UnixStream::pair().unwrap();
    let (spec, adapter) = chat::protocol::create(&source.launch).unwrap();
    let session_id = spec
        .arguments
        .iter()
        .find_map(|argument| argument.strip_prefix("--session-id="))
        .unwrap()
        .to_owned();
    // A saved conversation, whose title the actor follows after its turn.
    // Claude names a project after its directory.
    let project = cwd
        .canonicalize()
        .unwrap()
        .to_str()
        .unwrap()
        .replace(|character: char| !character.is_ascii_alphanumeric(), "-");
    let history = home.join("projects").join(project);
    std::fs::create_dir_all(&history).unwrap();
    std::fs::write(
        history.join(format!("{session_id}.jsonl")),
        format!(
            "{}\n",
            serde_json::json!({"type":"custom-title","sessionId":session_id,"cwd":cwd.canonicalize().unwrap(),"customTitle":"Saved"})
        ),
    )
    .unwrap();
    // After initializing, the provider's tools orphan 600 grandchildren in
    // bursts that exit together after their parents, so their SIGCHLDs
    // coalesce. One more orphaned daemon shares the provider's stdin, so
    // both stay alive until the actor, or this process, closes it.
    let startup = Startup {
        protocol: PROTOCOL,
        source: source.clone(),
        program: "/bin/sh".into(),
        arguments: vec![
            "-c".into(),
            r#"IFS= read -r frame || exit 2
id=${frame#*\"request_id\":\"}
id=${id%%\"*}
printf '{"type":"control_response","response":{"subtype":"success","request_id":"%s","response":{"current_permission_mode":"default"}}}\n' "$id"
printf '{"type":"system","subtype":"init","session_id":"%s"}\n' "$1"
printf '{"type":"result","subtype":"success","is_error":false,"session_id":"%s"}\n' "$1"
exec 3<&0
for burst in 1 2 3 4 5 6; do
  i=0
  while [ $i -lt 100 ]; do (/bin/sleep 0.2 &); i=$((i + 1)); done
done
(/bin/cat <&3 >/dev/null & echo $! > "$2")
while IFS= read -r frame; do :; done
"#
            .into(),
            "orphan-fixture".into(),
            session_id,
            orphaned.to_string_lossy().into_owned(),
        ],
        prepared_identity: adapter.provider_metadata().prepared_claude_identity(),
        launch: None,
        acp: None,
        environment: source.launch.recipe.environment.clone(),
        working_directory: cwd.clone(),
        directory_fd: None,
        directory_identity: None,
        mailbox_recognition: None,
        mailbox_batches: 0,
        provider_directory_observed: false,
        recovery_environment: BTreeMap::new(),
        opening: Vec::new(),
    };
    let server = Server::start(startup, &control, || Ok(()), || {}).unwrap();
    let provider = server.identity.record.root.clone();
    let actor = server.actor.clone();
    let mut parent = Some(parent);
    let (serving, serving_thread) = std::sync::mpsc::channel();
    let worker = thread::spawn(move || {
        // SAFETY: gettid has no preconditions.
        serving.send(unsafe { libc::gettid() }).unwrap();
        // Its owner's thread creates and drops it, as the helper's does.
        let children = ChildEvents::new().expect("every fixture thread blocks SIGCHLD");
        let mut server = server;
        server.serve(control, Some(children))
    });
    let serving_thread = serving_thread.recv().unwrap();
    let attached: Result<Attached, String> = receive(parent.as_ref().unwrap(), TIMEOUT).unwrap();
    attached.unwrap();
    let deadline = Instant::now() + Duration::from_secs(20);
    let live: i32 = loop {
        if let Some(pid) = std::fs::read_to_string(&orphaned)
            .ok()
            .and_then(|pid| pid.trim().parse().ok())
        {
            break pid;
        }
        assert!(Instant::now() < deadline, "provider tools did not finish");
        thread::sleep(Duration::from_millis(10));
    };
    // Every exited orphan is reaped within a bound while both the actor
    // and its provider keep running.
    let bound = Instant::now() + Duration::from_secs(5);
    loop {
        let remaining = zombies();
        if remaining == 0 {
            break;
        }
        assert!(
            Instant::now() < bound,
            "{remaining} exited adopted orphans were not reaped while serving"
        );
        thread::sleep(Duration::from_millis(20));
    }
    assert!(provider.is_current(), "the provider must keep running");
    assert!(!worker.is_finished(), "the actor must keep serving");
    // Idle, the actor sleeps until a child exits or a client calls. Its only
    // timer checks for a new title, each time after twice as long.
    let titled = Instant::now() + Duration::from_secs(5);
    while actor.title().as_deref() != Some("Saved") {
        assert!(Instant::now() < titled, "the actor never read its title");
        thread::sleep(Duration::from_millis(20));
    }
    let switches = || {
        let mut total = 0;
        for task in std::fs::read_dir("/proc/self/task").unwrap() {
            let task = task.unwrap().path();
            let name = std::fs::read_to_string(task.join("comm")).unwrap_or_default();
            let tid: i32 = task.file_name().unwrap().to_str().unwrap().parse().unwrap();
            if tid != serving_thread && name.trim() != "cagents-chat" {
                continue;
            }
            let status = std::fs::read_to_string(task.join("status")).unwrap();
            total += status
                .lines()
                .filter_map(|line| line.strip_prefix("voluntary_ctxt_switches:"))
                .map(|count| count.trim().parse::<u64>().unwrap())
                .sum::<u64>();
        }
        total
    };
    // Only the provider and the live daemon remain to exit.
    let settle = Instant::now() + Duration::from_secs(5);
    while crate::daemon::owned_children::direct_children()
        .unwrap()
        .len()
        > 2
    {
        assert!(Instant::now() < settle, "short-lived tools did not finish");
        thread::sleep(Duration::from_millis(20));
    }
    let before = switches();
    thread::sleep(Duration::from_secs(2));
    let woken = switches() - before;
    // A 250 ms sweep timer alone woke the serve loop eight times here. Title
    // checks wake the worker at most twice, within 1 s and 3 s of the turn.
    assert!(woken <= 3, "an idle actor woke {woken} times in 2 s");
    // A user has few inotify instances for all their apps, and every chat is
    // a process: 128 of them once held 256.
    let watches = std::fs::read_dir("/proc/self/fd")
        .unwrap()
        .filter_map(|entry| std::fs::read_link(entry.ok()?.path()).ok())
        .filter(|target| target.as_os_str() == "anon_inode:inotify")
        .count();
    assert_eq!(watches, 0, "an idle chat holds an inotify instance");
    // The live adopted daemon is still this actor's unsignalled child.
    assert_eq!(state(live), Some('S'));
    assert!(
        crate::daemon::owned_children::direct_children()
            .unwrap()
            .contains(&live)
    );
    // Startup EOF retires the actor through its existing cleanup.
    parent.take();
    worker.join().unwrap().unwrap();
    assert!(!provider.is_current(), "original provider must be reaped");
}

#[cfg(target_os = "linux")] // Beneath a private subreaper, which only Linux has.
#[test]
fn an_ordinary_close_leaves_what_the_provider_leaves() {
    if crate::retained_fixture::run_isolated() {
        return;
    }
    use crate::daemon::owned_children::test_support as children;
    // This isolated process stands in for the helper, which owns its
    // provider through a registration and adopts what the provider's
    // commands detach.
    assert_eq!(unsafe { libc::prctl(libc::PR_SET_CHILD_SUBREAPER, 1) }, 0);
    let root = tempfile::tempdir_in("/var/tmp").unwrap();
    let (mut provider, registration) = crate::daemon::adopted_orphans::spawn_owned(
        &mut children::provider_with_detached_work(root.path()),
    )
    .unwrap();
    let work = children::detached_work(root.path());
    // As the actor's ChildGuard ends the provider, then the close's reap.
    unsafe { libc::kill(-(provider.id() as i32), libc::SIGTERM) };
    provider.wait().unwrap();
    drop(registration);
    reap_orphans(DetachedWork::Spare, false).unwrap();
    assert!(
        children::ends(work.running, || {
            reap_orphans(DetachedWork::Spare, false).unwrap();
        }),
        "the provider stopped its own command as it quit, and it is reaped"
    );
    for pid in [work.detached, work.left] {
        assert!(
            children::alive(pid) && children::parent(pid) == Some(std::process::id() as i32),
            "what the provider leaves running keeps running"
        );
    }
    // A close that stops everything, as for an unattended agent, reaps
    // them too.
    reap_orphans(DetachedWork::Stop, false).unwrap();
    assert!(!children::exists(work.detached) && !children::exists(work.left));
}

/// An agent's `cagents` command starts the daemon when none runs.
#[cfg(target_os = "linux")] // Beneath a private subreaper, which only Linux has.
#[test]
fn stopping_everything_spares_the_daemon_and_the_sessions_it_hosts() {
    if crate::retained_fixture::run_isolated() {
        return;
    }
    use crate::daemon::owned_children::test_support as children;
    assert_eq!(unsafe { libc::prctl(libc::PR_SET_CHILD_SUBREAPER, 1) }, 0);
    let root = tempfile::tempdir_in("/var/tmp").unwrap();
    // SAFETY: this isolated process runs only this test.
    unsafe { std::env::set_var("XDG_RUNTIME_DIR", root.path()) };
    let hosted = crate::daemon::hosted_work::test_support::daemon_and_holder();
    let mut provider = children::provider_with_detached_work(root.path())
        .spawn()
        .unwrap();
    let work = children::detached_work(root.path());
    unsafe { libc::kill(-(provider.id() as i32), libc::SIGKILL) };
    provider.wait().unwrap();
    reap_orphans(DetachedWork::Stop, false).unwrap();
    assert!(!children::exists(work.detached) && !children::exists(work.left));
    for mut process in hosted {
        assert!(
            children::alive(process.id() as i32),
            "a hosted process was killed"
        );
        process.kill().unwrap();
        process.wait().unwrap();
    }
}

thread_local! {
    static INSPECT_SOURCES_CAPTURED: std::cell::RefCell<Option<Box<dyn FnOnce()>>> = const { std::cell::RefCell::new(None) };
}
pub(super) fn after_inspection_sources() {
    INSPECT_SOURCES_CAPTURED.with(|slot| {
        if let Some(cutpoint) = slot.borrow_mut().take() {
            cutpoint();
        }
    });
}
struct Fixture {
    server: Server,
    _root: tempfile::TempDir,
}
impl Drop for Fixture {
    fn drop(&mut self) {
        // No turn runs behind a state that a test left busy, so closing would
        // wait for one that never ends.
        self.server
            .actor
            .0
            .state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .busy = false;
        let _ = self.server.actor.close();
    }
}
fn resident_fixture() -> Fixture {
    resident_fixture_with_body(None)
}
fn resident_fixture_with_body(body: Option<String>) -> Fixture {
    let (server, root) = resident_server(body);
    Fixture {
        server,
        _root: root,
    }
}
/// A resident fixture's parts, for a test that moves the server into
/// [`Server::serve`], which closes its actor on the way out.
/// A helper that predates saying what restricts its conversation started it
/// with settings that its agent can have edited since.
#[test]
fn what_an_earlier_helper_does_not_say_is_read_from_the_settings() {
    use crate::agent::Provider;
    let (server, root) = resident_server(None);
    let mut resident = server.resident().unwrap();
    let mut source = fixture_source();
    let (account, project) = (root.path().join("account"), root.path().join("project"));
    std::fs::create_dir(&account).unwrap();
    std::fs::create_dir_all(project.join(".claude")).unwrap();
    let recipe = &mut source.launch.recipe;
    recipe.working_directory = project.clone();
    recipe.environment = [
        ("HOME", root.path()),
        ("CLAUDE_CONFIG_DIR", account.as_path()),
    ]
    .map(|(name, path)| (name.into(), path.display().to_string()))
    .into();
    let choose = |settings: &std::path::Path, enabled: bool| {
        let chosen = json!({"sandbox": {"enabled": enabled}});
        std::fs::write(settings, chosen.to_string()).unwrap();
    };
    choose(&account.join("settings.json"), true);
    choose(&project.join(".claude/settings.local.json"), false);

    // One that says it is believed.
    assert!(resident.delegation_restrictions.is_some());
    assert_eq!(untold_restrictions(&source, &resident), []);
    resident.delegation_restrictions = None;
    let sandbox = [Restriction::Sandbox];
    assert_eq!(untold_restrictions(&source, &resident), sandbox);
    choose(&account.join("settings.json"), false);
    assert_eq!(untold_restrictions(&source, &resident), []);
    // One from before a helper said its process has no sandbox says nothing of
    // that, which leaves the sandbox on, and a later one is understood.
    resident.sandbox_lifted = None;
    assert!(
        !serde_json::to_string(&resident)
            .unwrap()
            .contains("sandbox_lifted")
    );
    resident.sandbox_lifted = Some(true);
    let told = serde_json::to_string(&resident).unwrap();
    assert!(told.contains(r#""sandbox_lifted":true"#));
    resident.sandbox_lifted = None;
    // Nothing tells it of a provider that isn't Claude.
    source.launch.provider = Provider::Antigravity;
    let unread = [Restriction::UnreadableSettings];
    assert_eq!(untold_restrictions(&source, &resident), unread);
}

pub(super) fn resident_server(body: Option<String>) -> (Server, tempfile::TempDir) {
    use crate::chat::protocol::{Adapter, Step};
    struct Idle;
    impl Adapter for Idle {
        fn initialize(&mut self) -> Result<Step, String> {
            Ok(Step {
                events: vec![chat::Event::Ready(true)],
                ..Default::default()
            })
        }
        fn command(&mut self, _: Command) -> Result<Step, String> {
            Ok(Step::default())
        }
        fn receive(&mut self, _: Value) -> Result<Step, String> {
            Ok(Step::default())
        }
    }
    // Use the build gate's private TMPDIR when it provides one.
    let base = std::env::var_os("TMPDIR").unwrap_or_else(|| "/var/tmp".into());
    let root = tempfile::tempdir_in(base).unwrap();
    let remote = RemoteActor::fixture();
    let mut identity = remote.identity();
    let proof = remote.0.proof.clone();
    let recipe = crate::model::LaunchRecipe {
        program: "/bin/cat".into(),
        arguments: Vec::new(),
        working_directory: root.path().into(),
        environment: BTreeMap::new(),
        unset_environment: Default::default(),
    };
    let source = chat::Session {
        id: identity.record.terminal,
        launch: chat::Launch {
            provider: crate::agent::Provider::Claude,
            recipe: recipe.clone(),
            session_id: None,
            draft_model: None,
        },
        proof: Some(proof.clone()),
        terminal: None,
        owned_codex_listener: None,
        native_continuity: chat::NativeContinuity::ReconnectOnly,
    };
    let spec = ProcessSpec::from(&recipe);
    let mut adapter: Box<dyn Adapter> = Box::new(Idle);
    let mut initial = adapter.initialize().unwrap();
    if let Some(text) = body {
        // Readiness is the fixture's startup barrier. Publish its body
        // first so a ready reader cannot race an empty Copy source list.
        initial.events.insert(
            0,
            chat::Event::Item(chat::Item {
                id: "retained-body".into(),
                role: chat::Role::Assistant,
                content: chat::ItemContent::Text {
                    text,
                    thinking: false,
                    phase: Default::default(),
                },
                started_at: None,
                at: None,
            }),
        );
    }
    let store = super::super::super::preflight(&spec, &mut initial).unwrap();
    let actor = LocalHandle::start(spec, adapter, initial, store, None, |_| {}).unwrap();
    let deadline = Instant::now() + Duration::from_secs(2);
    while !actor.0.state.lock().unwrap().ready {
        assert!(Instant::now() < deadline);
        thread::yield_now();
    }
    identity.instance = uuid::Uuid::new_v4();
    let journal_directory = root.path().join("journal");
    std::fs::create_dir(&journal_directory).unwrap();
    let socket = root.path().join("fixture.sock");
    let listener = crate::descriptor::bind(&socket).unwrap();
    let metadata = std::fs::symlink_metadata(&socket).unwrap();
    (
        Server {
            actor,
            identity,
            source,
            lineage: Vec::new(),
            execution_console: None,
            paired_holder: None,
            proof,
            epoch: uuid::Uuid::new_v4(),
            installed: true,
            journal: Arc::new(Mutex::new(Journal::open(&journal_directory).unwrap())),
            changed: Arc::new(std::sync::atomic::AtomicU64::new(1)),
            watcher: Arc::new(push::Watcher::default()),
            state_reads: Arc::new(std::sync::atomic::AtomicU64::new(0)),
            #[cfg(test)]
            fail_state_reads: Arc::new(std::sync::atomic::AtomicU64::new(0)),
            prompt_revision: Arc::new(std::sync::atomic::AtomicU64::new(0)),
            pending: Vec::new(),
            account_reports: Arc::new(Mutex::new(Vec::new())),
            side_answers: Arc::new(Mutex::new(Vec::new())),
            environment: crate::terminal_ipc::ChatExecutionEnvironment(Default::default()),
            recovery_environment: BTreeMap::new(),
            listener,
            reads: None,
            socket,
            socket_identity: (metadata.dev(), metadata.ino()),
            _directory: None,
            closed_snapshot: None,
            closed_newest: None,
            retirement_published: false,
            published_exit_queue: None,
            session_stopping: false,
            attachment_preserved: false,
            close_only: false,
            detached: DetachedWork::Stop,
        },
        root,
    )
}
#[test]
fn retained_exit_queue_requires_authenticated_and_completed_provider() {
    let mut fixture = resident_fixture();
    let proof = fixture.server.proof.clone();
    let epoch = fixture.server.epoch;
    let request = |epoch| Invocation {
        proof: proof.clone(),
        epoch,
        method: "exit_recovery_queue".into(),
        args: Value::Null,
    };
    let refusal = fixture
        .server
        .invoke(request(Some(uuid::Uuid::new_v4())))
        .unwrap_err();
    assert!(refusal.contains("superseded"));
    let refusal = fixture.server.invoke(request(Some(epoch))).unwrap_err();
    assert!(refusal.contains("exit has not been proved"));
    assert!(fixture.server.published_exit_queue.is_none());
}

#[test]
fn continuity_loss_refuses_unchanged_presentation_without_mutating_source_or_copy() {
    let body = "Retained answer λ\n  preserve source and copy";
    let mut fixture = resident_fixture_with_body(Some(body.into()));
    let server = &mut fixture.server;
    let source = server.source.clone();
    let proof = server.proof.clone();
    let epoch = server.epoch;
    let id = source.id;
    let request = |method: &str, args| Invocation {
        proof: proof.clone(),
        epoch: Some(epoch),
        method: method.into(),
        args,
    };
    let before: Snapshot =
        serde_json::from_value(server.invoke(request("snapshot", json!([null]))).unwrap()).unwrap();
    assert!(before.ready);
    let copy = before.text_copy_sources.conversation[0].clone().unwrap();
    let before_page: chat::TextCopyPage = serde_json::from_value(
        server
            .invoke(request("text_copy", json!([copy, 0])))
            .unwrap(),
    )
    .unwrap();
    assert_eq!(before_page.text, body);
    let generation = before.generation;
    assert_eq!(
        server
            .invoke(request("presentation", json!([id, generation])))
            .unwrap(),
        Value::Null,
    );
    let loss = "Retained outcome journal commit failed; run outcome is unconfirmed";
    server.journal.lock().unwrap().record_loss(loss).unwrap();
    // FULL, matching, and lagged cursors all report the same loss before
    // the reducer can suppress reads or hydrate a transcript window.
    for after in [None, Some(generation), Some(generation.saturating_sub(1))] {
        assert_eq!(
            server
                .invoke(request("presentation", json!([id, after])))
                .unwrap_err(),
            loss,
        );
    }
    let after: Snapshot =
        serde_json::from_value(server.invoke(request("snapshot", json!([null]))).unwrap()).unwrap();
    assert_eq!(
        after.generation, generation,
        "loss invents no transcript revision"
    );
    assert_eq!(after.error.as_deref(), Some(loss));
    assert!(!after.ready);
    assert_eq!(after.items, before.items);
    assert_eq!(after.text_copy_sources, before.text_copy_sources);
    assert_eq!(after.session_id, before.session_id);
    assert_eq!(after.exited, before.exited);
    assert_eq!(server.source, source);
    assert!(server.actor.owns_work());
    assert!(!server.actor.is_completed());
    assert!(!server.session_stopping);
    assert!(server.closed_snapshot.is_none());
    let copied: chat::TextCopyPage = serde_json::from_value(
        server
            .invoke(request("text_copy", json!([copy, 0])))
            .unwrap(),
    )
    .unwrap();
    assert_eq!(copied, before_page);
}
#[cfg(target_os = "linux")] // Beneath a private subreaper, which only Linux has.
#[test]
fn removed_or_replaced_home_can_only_adopt_the_exact_helper_for_close() {
    if crate::retained_fixture::run_isolated() {
        return;
    }
    const CHILD: &str = "CAGENTS_RETAINED_CLOSE_ONLY_TEST";
    if std::env::var_os(CHILD).is_none() {
        let root = tempfile::tempdir_in("/var/tmp").unwrap();
        let test = thread::current().name().unwrap().to_owned();
        let output = ChildCommand::new(std::env::current_exe().unwrap())
            .args(["--exact", &test, "--nocapture"])
            .env(CHILD, "1")
            .env("XDG_RUNTIME_DIR", root.path())
            .env("XDG_DATA_HOME", root.path().join("data"))
            .env("XDG_CONFIG_HOME", root.path().join("config"))
            .env("XDG_CACHE_HOME", root.path().join("cache"))
            .env("HOME", root.path().join("home"))
            .env("CAGENTS_LOCAL_DEBUG", "0")
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "stdout={} stderr={}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        return;
    }
    struct Owner(RemoteActor);
    impl Drop for Owner {
        fn drop(&mut self) {
            let _ = self.0.close();
            let _ = self.0.finish_close();
        }
    }
    fn bypass_proxy(actor: &RemoteActor, method: &str, args: Value) -> Result<Value, String> {
        let control = registry::connect(&actor.0.socket).map_err(|error| error.to_string())?;
        verify_peer(&control, &actor.identity().record)?;
        send(
            &control,
            &Invocation {
                proof: actor.0.proof.clone(),
                epoch: Some(actor.0.epoch),
                method: method.into(),
                args,
            },
            TIMEOUT,
        )?;
        receive::<Result<Value, String>>(&control, TIMEOUT)?
    }
    for replaced in [false, true] {
        let root = tempfile::tempdir_in("/var/tmp").unwrap();
        let home = root.path().join("claude");
        let previous_home = root.path().join("previous-claude");
        let cwd = root.path().join("cwd");
        std::fs::create_dir(&home).unwrap();
        std::fs::create_dir(&cwd).unwrap();
        let mut source = fixture_source();
        source.launch.recipe = crate::model::LaunchRecipe {
            program: "/bin/sleep".into(),
            arguments: vec!["600".into()],
            working_directory: cwd.clone(),
            environment: BTreeMap::from([
                ("HOME".into(), root.path().to_string_lossy().into_owned()),
                (
                    "CLAUDE_CONFIG_DIR".into(),
                    home.to_string_lossy().into_owned(),
                ),
            ]),
            unset_environment: Default::default(),
        };
        source.proof.as_mut().unwrap().boot_id = crate::daemon::read_boot_id().unwrap();
        let proof = source.proof.clone().unwrap();
        let paths = crate::daemon::RuntimePaths::discover().unwrap();
        let _lease = crate::daemon::HostLease::acquire(&paths, &proof).unwrap();
        // This idle fake provider deliberately substitutes argv, while
        // obtaining its typed adapter identity from real preparation.
        // Fake provider argv is intentionally independent of Claude flags;
        // the adapter selection still comes from the real constructor.
        let (_, adapter) = chat::protocol::create(&source.launch).unwrap();
        let prepared = chat::protocol::Prepared::of(&source.launch, adapter.as_ref()).unwrap();
        let mut spec = ProcessSpec::from(&source.launch.recipe);
        spec.execution = Some(Arc::new(ExecutionContext::capture(&cwd).unwrap()));
        let original = Owner(
            RemoteActor::spawn(
                spec,
                source.clone(),
                prepared,
                BTreeMap::new(),
                Vec::new(),
                |_| {},
            )
            .unwrap(),
        );
        original.0.commit_installation().unwrap();
        let identity = original.0.identity();
        let captured_scope = original.0.launch_account_scope().unwrap().clone();
        if replaced {
            std::fs::rename(&home, &previous_home).unwrap();
            std::fs::create_dir(&home).unwrap();
        } else {
            std::fs::remove_dir(&home).unwrap();
        }
        std::fs::rename(&cwd, root.path().join("original-cwd")).unwrap();
        std::fs::create_dir(&cwd).unwrap();
        assert!(
            RemoteActor::adopt(&identity.record, source.clone(), proof.clone(), |_| {}).is_err()
        );
        let mut wrong_source = source.clone();
        wrong_source.launch.recipe.environment.insert(
            "CLAUDE_CONFIG_DIR".into(),
            root.path().join("foreign").to_string_lossy().into_owned(),
        );
        assert!(
            RemoteActor::adopt_for_close(&identity.record, wrong_source, proof.clone(), |_| {})
                .is_err()
        );
        let mut wrong_record = identity.record.clone();
        wrong_record.root.start = wrong_record.root.start.wrapping_add(1);
        assert!(
            RemoteActor::adopt_for_close(&wrong_record, source.clone(), proof.clone(), |_| {})
                .is_err()
        );
        let mut wrong_proof = proof.clone();
        wrong_proof.host_incarnation = crate::model::HostIncarnation::new("not-the-current-lease");
        assert!(
            RemoteActor::adopt_for_close(&identity.record, source.clone(), wrong_proof, |_| {})
                .is_err()
        );
        assert!(identity.record.root.is_current());
        let close = Owner(
            RemoteActor::adopt_for_close(&identity.record, source.clone(), proof.clone(), |_| {})
                .unwrap(),
        );
        assert!(close.0.is_close_only());
        assert_eq!(close.0.identity(), identity);
        assert_eq!(close.0.launch_account_scope(), Ok(&captured_scope));
        assert!(
            original.0.call::<()>("preserve", Value::Null).is_err(),
            "close attachment supersedes the old normal epoch"
        );
        assert!(matches!(
            close.0.submit(
                None,
                Command::Prompt {
                    text: "must never reach provider".into(),
                    attachments: Vec::new(),
                    mode: chat::PromptMode::Send
                }
            ),
            Err(Rejection::Refused(_))
        ));
        assert!(close.0.interrupt(None, true, true, None).is_err());
        assert!(close.0.preserve().is_err());
        assert!(close.0.commit_installation().is_err());
        assert!(
            close
                .0
                .call::<()>("file_query", json!([Command::Refresh]))
                .is_err()
        );
        for method in [
            "input",
            "file_query",
            "text_copy",
            "preserve",
            "commit",
            "restart",
        ] {
            assert!(
                bypass_proxy(&close.0, method, Value::Null)
                    .unwrap_err()
                    .contains("close-only"),
                "server must fence {method} independently of proxy"
            );
        }
        assert!(bypass_proxy(&close.0, "attach", json!([source, identity.record])).is_err());
        assert!(close.0.pending_inputs().is_empty());
        assert_eq!(close.0.state().next_input, 1);
        assert!(close.0.snapshot(None).is_some());
        close.0.refresh_state().unwrap();
        if replaced {
            std::fs::remove_dir(&home).unwrap();
            std::fs::rename(&previous_home, &home).unwrap();
            let normal = Owner(
                RemoteActor::adopt(&identity.record, source.clone(), proof.clone(), |_| {})
                    .unwrap(),
            );
            assert!(!normal.0.is_close_only());
            assert!(
                close.0.call::<()>("observe", Value::Null).is_err(),
                "normal adoption invalidates old close-only epoch"
            );
            assert_eq!(normal.0.identity(), identity);
            std::fs::rename(&home, &previous_home).unwrap();
            std::fs::create_dir(&home).unwrap();
            let final_close = Owner(
                RemoteActor::adopt_for_close(
                    &identity.record,
                    source.clone(),
                    proof.clone(),
                    |_| {},
                )
                .unwrap(),
            );
            assert!(normal.0.call::<()>("preserve", Value::Null).is_err());
            final_close.0.close().unwrap();
            final_close.0.finish_close().unwrap();
        } else {
            close.0.close().unwrap();
            close.0.finish_close().unwrap();
        }
        assert!(!identity.record.root.is_current());
        // The retirement proof sees the helper exit before its reaper
        // collects it.
        assert!(identity.record.holder.reaped());
        let retired = RemoteActor::retired_actor_receipt(&identity.record, &proof)
            .unwrap()
            .unwrap();
        assert_eq!(retired.identity, identity);
        assert_eq!(retired.launch_account_scope, Ok(captured_scope));
        assert!(retired.paired_holder.is_none());
    }
}
#[cfg(target_os = "linux")] // Beneath a private subreaper, which only Linux has.
#[test]
fn authenticated_directory_pin_keeps_original_after_replacement_and_epoch_change() {
    if crate::retained_fixture::run_isolated() {
        return;
    }
    const CHILD: &str = "CAGENTS_RETAINED_DIRECTORY_PIN_TEST";
    if std::env::var_os(CHILD).is_none() {
        let root = tempfile::tempdir().unwrap();
        let name = thread::current().name().unwrap().to_owned();
        let output = ChildCommand::new(std::env::current_exe().unwrap())
            .args(["--exact", &name, "--nocapture"])
            .env(CHILD, "1")
            .env("XDG_RUNTIME_DIR", root.path())
            .env("XDG_DATA_HOME", root.path().join("data"))
            .env("XDG_CONFIG_HOME", root.path().join("config"))
            .env("XDG_CACHE_HOME", root.path().join("cache"))
            .env("HOME", root.path().join("home"))
            .env("CAGENTS_LOCAL_DEBUG", "0")
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "stdout={} stderr={}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        return;
    }
    let root = tempfile::tempdir().unwrap();
    let cwd = root.path().join("cwd");
    std::fs::create_dir(&cwd).unwrap();
    std::fs::create_dir(root.path().join("claude")).unwrap();
    std::fs::write(cwd.join("marker"), "original").unwrap();
    use std::os::unix::fs::PermissionsExt;
    let provider = cwd.join("fixture-claude");
    std::fs::write(
        &provider,
        r#"#!/bin/sh
printf '%s\n' "$@" > arguments
session=
for argument do
    case "$argument" in --session-id=*) session=${argument#--session-id=} ;; esac
done
[ -n "$session" ] || exit 2
printf '%s' "$session" > session-id
/bin/cat marker > observed
IFS= read -r frame || exit 3
id=${frame#*\"request_id\":\"}
id=${id%%\"*}
printf '{"type":"control_response","response":{"subtype":"success","request_id":"%s","response":{"current_permission_mode":"default"}}}\n' "$id"
printf '{"type":"system","subtype":"init","session_id":"%s"}\n' "$session"
exec /bin/sleep 60
"#,
    )
    .unwrap();
    std::fs::set_permissions(&provider, std::fs::Permissions::from_mode(0o700)).unwrap();
    let expected =
        crate::agent_execution::DirectoryIdentity::from_metadata(&std::fs::metadata(&cwd).unwrap());
    let mut source = fixture_source();
    source.launch.recipe = crate::model::LaunchRecipe {
        program: provider.to_str().unwrap().to_owned(),
        arguments: Vec::new(),
        working_directory: cwd.clone(),
        environment: BTreeMap::from([
            ("HOME".into(), root.path().to_string_lossy().into_owned()),
            (
                "CLAUDE_CONFIG_DIR".into(),
                root.path().join("claude").to_string_lossy().into_owned(),
            ),
        ]),
        unset_environment: Default::default(),
    };
    source.proof.as_mut().unwrap().boot_id = crate::daemon::read_boot_id().unwrap();
    let proof = source.proof.clone().unwrap();
    let paths = crate::daemon::RuntimePaths::discover().unwrap();
    let _lease = crate::daemon::HostLease::acquire(&paths, &proof).unwrap();
    let (spec, adapter) = chat::protocol::create(&source.launch).unwrap();
    let issued_session = spec
        .arguments
        .iter()
        .find_map(|argument| argument.strip_prefix("--session-id="))
        .expect("real fresh Claude preparation must issue its exact session ID")
        .to_owned();
    uuid::Uuid::parse_str(&issued_session).unwrap();
    let public_arguments = spec.arguments.clone();
    assert!(spec.execution.is_none()); // ordinary, no inherited startup directory FD
    let prepared = chat::protocol::Prepared::of(&source.launch, adapter.as_ref()).unwrap();
    struct Owner(RemoteActor);
    impl Drop for Owner {
        fn drop(&mut self) {
            let _ = self.0.close();
            let _ = self.0.finish_close();
        }
    }
    let original = Owner(
        RemoteActor::spawn(
            spec,
            source.clone(),
            prepared,
            BTreeMap::new(),
            Vec::new(),
            |_| {},
        )
        .unwrap(),
    );
    original.0.commit_installation().unwrap();
    let record = original.0.identity().record;
    let deadline = Instant::now() + TIMEOUT;
    while std::fs::read_to_string(cwd.join("observed"))
        .ok()
        .as_deref()
        != Some("original")
    {
        assert!(Instant::now() < deadline);
        thread::sleep(Duration::from_millis(5));
    }
    assert_eq!(
        std::fs::read_to_string(cwd.join("arguments")).unwrap(),
        public_arguments.join("\n") + "\n",
        "the private executable receives the real adapter's complete public argv"
    );
    assert_eq!(
        std::fs::read_to_string(cwd.join("session-id")).unwrap(),
        issued_session
    );
    while original.0.state().session_id.as_deref() != Some(issued_session.as_str()) {
        assert!(
            Instant::now() < deadline,
            "prepared session identity was not observed"
        );
        original.0.refresh_state().unwrap();
        thread::sleep(Duration::from_millis(5));
    }
    std::fs::rename(&cwd, root.path().join("moved")).unwrap();
    std::fs::create_dir(&cwd).unwrap();
    std::fs::write(cwd.join("marker"), "replacement").unwrap();
    assert_eq!(original.0.pinned_launch_directory().unwrap().0, expected);
    let control = registry::connect(&original.0.0.socket).unwrap();
    let mut wrong = proof.clone();
    wrong.host_incarnation = crate::model::HostIncarnation::new("wrong-directory-query");
    send(
        &control,
        &Invocation {
            proof: wrong,
            epoch: Some(original.0.0.epoch),
            method: "pinned_directory".into(),
            args: Value::Null,
        },
        TIMEOUT,
    )
    .unwrap();
    let (refused, rights) = crate::descriptor_frame::receive_json_with_fds_until::<
        Result<crate::agent_execution::DirectoryIdentity, String>,
    >(
        &control,
        Instant::now() + TIMEOUT,
        MAX_FRAME,
        1,
        crate::descriptor_frame::FrameByteOrder::LittleEndian,
    )
    .unwrap();
    assert!(refused.is_err());
    assert!(rights.is_empty());
    let adopted =
        Owner(RemoteActor::adopt(&record, source.clone(), proof.clone(), |_| {}).unwrap());
    assert!(
        original.0.pinned_launch_directory().is_err(),
        "stale epoch cannot receive directory authority"
    );
    let (identity, pin) = adopted.0.pinned_launch_directory().unwrap();
    assert_eq!(identity, expected);
    let fd = unsafe {
        libc::openat(
            pin.as_raw_fd(),
            c"marker".as_ptr(),
            libc::O_RDONLY | libc::O_CLOEXEC,
        )
    };
    assert!(fd >= 0);
    let mut text = String::new();
    use std::io::Read;
    unsafe { File::from_raw_fd(fd) }
        .read_to_string(&mut text)
        .unwrap();
    assert_eq!(text, "original");
    assert_eq!(
        std::fs::read_to_string(cwd.join("marker")).unwrap(),
        "replacement"
    );
    let close = Owner(RemoteActor::adopt_for_close(&record, source, proof, |_| {}).unwrap());
    assert!(close.0.pinned_launch_directory().is_err());
    assert!(adopted.0.pinned_launch_directory().is_err());
    close.0.close().unwrap();
    close.0.finish_close().unwrap();
    assert!(!record.root.is_current());
}

#[test]
fn helper_control_rejects_regular_files_and_unconnected_listeners() {
    let root = tempfile::tempdir_in("/var/tmp").unwrap();
    let file = File::create(root.path().join("ordinary-file")).unwrap();
    assert!(crate::descriptor::validate_connected_unix_stream(file.as_raw_fd()).is_err());
    let listener = crate::descriptor::bind(root.path().join("listener.sock")).unwrap();
    assert!(crate::descriptor::validate_connected_unix_stream(listener.as_raw_fd()).is_err());
    let (client, server) = UnixStream::pair().unwrap();
    assert!(crate::descriptor::validate_connected_unix_stream(client.as_raw_fd()).is_ok());
    assert!(crate::descriptor::validate_connected_unix_stream(server.as_raw_fd()).is_ok());
}
#[cfg(target_os = "linux")] // Beneath a private subreaper, which only Linux has.
#[test]
fn helper_restores_descriptor_seal_before_any_provider_exec() {
    if crate::retained_fixture::run_isolated() {
        return;
    }
    const CHILD: &str = "CAGENTS_ACTOR_DESCRIPTOR_SEAL_TEST";
    if std::env::var_os(CHILD).is_none() {
        let isolated = tempfile::tempdir_in("/var/tmp").unwrap();
        let test = thread::current().name().unwrap().to_owned();
        let output = ChildCommand::new(std::env::current_exe().unwrap())
            .args(["--exact", &test, "--nocapture"])
            .env(CHILD, "1")
            .env("XDG_RUNTIME_DIR", isolated.path())
            .env("XDG_DATA_HOME", isolated.path().join("data"))
            .env("XDG_CONFIG_HOME", isolated.path().join("config"))
            .env("XDG_CACHE_HOME", isolated.path().join("cache"))
            .env("HOME", isolated.path().join("home"))
            .env("CAGENTS_LOCAL_DEBUG", "0")
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "stdout={} stderr={}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        return;
    }
    let root = tempfile::tempdir_in("/var/tmp").unwrap();
    std::fs::create_dir(root.path().join("claude")).unwrap();
    let mut source = fixture_source();
    source.launch.provider = crate::agent::Provider::Claude;
    source.launch.session_id = None;
    source.launch.recipe = crate::model::LaunchRecipe {
        program: "/bin/sleep".into(),
        arguments: vec!["600".into()],
        working_directory: root.path().into(),
        environment: BTreeMap::from([
            ("HOME".into(), root.path().to_string_lossy().into_owned()),
            (
                "CLAUDE_CONFIG_DIR".into(),
                root.path().join("claude").to_string_lossy().into_owned(),
            ),
        ]),
        unset_environment: Default::default(),
    };
    source.owned_codex_listener = None;
    source.terminal = None;
    source.native_continuity = chat::NativeContinuity::ReconnectOnly;
    source.proof.as_mut().unwrap().boot_id = crate::daemon::read_boot_id().unwrap();
    let paths = crate::daemon::RuntimePaths::discover().unwrap();
    let _lease = crate::daemon::HostLease::acquire(&paths, source.proof.as_ref().unwrap()).unwrap();
    let context = Arc::new(ExecutionContext::capture(root.path()).unwrap());
    let (_, adapter) = chat::protocol::create(&source.launch).unwrap();
    let prepared = chat::protocol::Prepared::of(&source.launch, adapter.as_ref()).unwrap();
    let mut spec = ProcessSpec::from(&source.launch.recipe);
    spec.execution = Some(context.clone());
    let limit = crate::descriptor_limit::test_support::raise_with_fixture_limit();
    // This execs the real retained-helper entry and its real provider
    // spawning path. Omitting the entry seal leaks both inherited FDs.
    let actor =
        RemoteActor::spawn(spec, source, prepared, BTreeMap::new(), Vec::new(), |_| {}).unwrap();
    struct Owner(RemoteActor);
    impl Drop for Owner {
        fn drop(&mut self) {
            let _ = self.0.close();
            let _ = self.0.finish_close();
        }
    }
    let owner = Owner(actor);
    let actor = &owner.0;
    actor.commit_installation().unwrap();
    let provider = actor.state().provider_process.clone().unwrap();
    assert!(provider.is_current());
    crate::descriptor_limit::test_support::assert_process_limit(provider.pid as u32, &limit);
    crate::descriptor_limit::test_support::assert_process_limit(
        actor.native_holder_record().holder.pid as u32,
        &limit,
    );
    crate::descriptor_limit::test_support::assert_daemon_limit_remains_raised(&limit);
    let inherited = std::fs::read_dir(format!("/proc/{}/fd", provider.pid))
        .unwrap()
        .filter_map(|entry| {
            let path = entry.unwrap().path();
            match std::fs::read_link(path) {
                Ok(target) => Some(target),
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => None,
                Err(error) => panic!("Cannot inspect exact fixture provider FD: {error}"),
            }
        })
        .collect::<Vec<_>>();
    actor.close().unwrap();
    actor.finish_close().unwrap();
    assert!(!provider.is_current());
    assert!(
        !inherited
            .iter()
            .any(|target| target.to_string_lossy().starts_with("socket:[")),
        "provider exec must not inherit the private helper startup control socket"
    );
    assert!(
        !inherited.iter().any(|target| target == root.path()),
        "provider exec must not retain the helper's approved-directory FD"
    );
    assert!(
        context
            .directory_descriptor()
            .unwrap()
            .metadata()
            .unwrap()
            .is_dir(),
        "the caller's approved pin remains usable"
    );
}

#[test]
fn stopped_provider_keeps_its_semantic_journal_until_outcome_and_loss_ack() {
    for installed in [false, true] {
        let mut fixture = resident_fixture();
        let server = &mut fixture.server;
        server.installed = installed;
        server.actor.close().unwrap();
        server.closed_snapshot = Some(Arc::new(server.actor.snapshot(None).unwrap()));
        server
            .journal
            .lock()
            .unwrap()
            .append(
                &Update::Attention(crate::notifications::Evidence {
                    key: "final-turn".into(),
                    kind: crate::notifications::Kind::Succeeded,
                }),
                None,
            )
            .unwrap();
        assert!(server.check_retirement().is_err());
        assert_eq!(
            server.journal.lock().unwrap().page(0).unwrap().len(),
            1,
            "provider teardown must not discard the uncommitted final outcome"
        );
        server.journal.lock().unwrap().ack(1).unwrap();
        server
            .journal
            .lock()
            .unwrap()
            .record_loss("fixture loss")
            .unwrap();
        assert!(server.check_retirement().is_err());
        let id = server
            .journal
            .lock()
            .unwrap()
            .continuity_loss()
            .unwrap()
            .unwrap()
            .id;
        server.journal.lock().unwrap().ack_loss(id).unwrap();
        assert!(server.check_retirement().is_ok());
    }
}
#[test]
fn courier_input_completion_persists_uncertainty_and_retains_affected_runs() {
    for uncertain in [false, true] {
        let mut fixture = resident_fixture();
        let server = &mut fixture.server;
        let identity = InputIdentity {
            sequence: 1,
            id: uuid::Uuid::new_v4(),
            hash: [8; 32],
        };
        let run = crate::model::RunId::new();
        server
            .journal
            .lock()
            .unwrap()
            .admit_with_run(&identity, Some(run))
            .unwrap();
        let (reply, response) = crossbeam_channel::bounded(1);
        let error = "fixture input failure".to_owned();
        reply
            .send(Err(if uncertain {
                Rejection::Unacknowledged(error.clone())
            } else {
                Rejection::Refused(error.clone())
            }))
            .unwrap();
        server.pending.push((
            identity.clone(),
            response,
            Some((
                run,
                Arc::new(std::sync::atomic::AtomicU8::new(if uncertain {
                    2
                } else {
                    1
                })),
            )),
        ));
        server.finish_inputs();
        assert!(server.pending.is_empty());
        let journal = server.journal.lock().unwrap();
        let receipt = journal.input(&identity).unwrap().unwrap();
        assert_eq!(
            receipt.state,
            if uncertain {
                InputState::Unknown(error)
            } else {
                InputState::Acknowledged(Err(error))
            }
        );
        assert_eq!(
            journal.retained_runs().unwrap(),
            if uncertain { vec![run] } else { vec![] }
        );
        // Helpers keep their Journal for one lifetime. An independent
        // read-only database connection checks the committed receipt;
        // reopening the actor Journal itself is intentionally refused.
        let persisted = rusqlite::Connection::open_with_flags(
            fixture._root.path().join("journal/actor-journal.sqlite"),
            rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY,
        )
        .unwrap();
        let bytes: Vec<u8> = persisted
            .query_row(
                "SELECT state FROM inputs WHERE sequence=?1",
                [identity.sequence],
                |row| row.get(0),
            )
            .unwrap();
        let state: InputState = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(state, receipt.state);
    }
}

#[test]
fn input_refusal_and_storage_failure_publish_new_resident_revisions() {
    for storage_failure in [false, true] {
        let mut fixture = resident_fixture();
        let server = &mut fixture.server;
        let run = crate::model::RunId::new();
        let identity = InputIdentity {
            sequence: 1,
            id: uuid::Uuid::new_v4(),
            hash: [9; 32],
        };
        {
            let mut journal = server.journal.lock().unwrap();
            journal.admit_with_run(&identity, Some(run)).unwrap();
            if storage_failure {
                journal.fail_input_storage();
            }
        }
        let before = server.resident().unwrap();
        assert_eq!(before.retained_runs, vec![run]);
        let (reply, response) = crossbeam_channel::bounded(1);
        reply
            .send(Err(Rejection::Refused("fixture refusal".to_owned())))
            .unwrap();
        server.pending.push((
            identity,
            response,
            Some((
                run,
                Arc::new(std::sync::atomic::AtomicU8::new(if storage_failure {
                    2
                } else {
                    1
                })),
            )),
        ));
        server.finish_inputs();
        let response = server
            .invoke(Invocation {
                proof: server.proof.clone(),
                epoch: Some(server.epoch),
                method: "state".into(),
                args: json!([before.changed]),
            })
            .unwrap();
        let next: Option<Resident> = serde_json::from_value(response).unwrap();
        let next = next.expect("consumed completions must invalidate an earlier resident token");
        if storage_failure {
            assert!(next.continuity_loss.is_some());
            assert_eq!(next.continuity_loss.unwrap().affected_runs, vec![run]);
        } else {
            assert!(next.retained_runs.is_empty());
            assert!(next.continuity_loss.is_none());
        }
    }
}
#[test]
fn retained_parent_accepts_prompts_while_background_children_keep_working() {
    let fixture = resident_fixture();
    {
        let mut state = fixture.server.actor.0.state.lock().unwrap();
        state.busy = false;
        state.subagents.push(chat::Subagent {
            id: "background-child".into(),
            kind: "fixture".into(),
            description: "Still running".into(),
            status: chat::ToolStatus::Running,
            model: None,
            waiting: false,
            detail: String::new(),
            background: true,
            items: Vec::new(),
        });
    }
    let resident = fixture.server.resident().unwrap();
    assert!(resident.working);
    assert!(!resident.busy);
    assert!(
        resident.idle,
        "parent admission is independent of aggregate child activity"
    );
    {
        let mut state = fixture.server.actor.0.state.lock().unwrap();
        state.busy = true;
    }
    assert!(!fixture.server.resident().unwrap().idle);
    fixture.server.actor.0.state.lock().unwrap().busy = false;
    let notify = fixture.server.notifier();
    notify(Update::PromptAvailable);
    let next = fixture.server.resident().unwrap();
    assert!(next.idle);
    assert_ne!(
        resident.prompt_revision, next.prompt_revision,
        "a coalesced parent busy/ready edge must remain observable across proxy polls"
    );
    let before = next.prompt_revision;
    notify(Update::Presentation);
    assert_eq!(fixture.server.resident().unwrap().prompt_revision, before);
}
#[test]
fn a_retained_helper_reports_what_the_person_queued_with_its_provider() {
    let fixture = resident_fixture();
    fixture.server.actor.0.state.lock().unwrap().busy = false;
    assert!(!fixture.server.resident().unwrap().queued_input);
    fixture
        .server
        .actor
        .0
        .state
        .lock()
        .unwrap()
        .queued_messages
        .push(chat::QueuedMessage::new("person-1".into(), "Next".into()));
    let resident = fixture.server.resident().unwrap();
    assert!(resident.queued_input);
    assert!(resident.idle, "the person may still send it");
    // A helper from before the field reports nothing queued.
    let mut older = serde_json::to_value(&resident).unwrap();
    older.as_object_mut().unwrap().remove("queued_input");
    assert!(
        !serde_json::from_value::<Resident>(older)
            .unwrap()
            .queued_input
    );
}

#[test]
fn a_helper_that_predates_named_holds_still_reports_its_background_work() {
    let mut resident = serde_json::to_value(RemoteActor::fixture().state().as_ref()).unwrap();
    let fields = resident.as_object_mut().unwrap();
    assert!(fields.remove("work_hold").is_some());
    fields.insert("background_subagents".into(), json!(["toolu_old"]));
    let older: Resident = serde_json::from_value(resident).unwrap();
    let hold = older.work_hold();
    assert!(!hold.turn);
    assert_eq!(
        hold.subagents,
        [chat::HeldSubagent {
            name: String::new(),
            waiting: false
        }]
    );
    assert_eq!(
        hold.subagents().detail(),
        "1 background subagent is still running."
    );
}
#[test]
fn protocol_one_attachment_is_refused_without_starting_or_retiring_its_owner() {
    let original = RemoteActor::fixture();
    let identity = original.identity();
    let proof = original.proof();
    let result = RemoteActor::from_attached(
        Attached {
            protocol: 1,
            close_only: false,
            identity: identity.clone(),
            epoch: uuid::Uuid::new_v4(),
            resident: original.state().as_ref().clone(),
            source: original.0.source.clone(),
            launch_account_scope: Err("legacy fixture".into()),
            execution_environment: Default::default(),
            recovery_environment: BTreeMap::new(),
        },
        proof,
        None,
        |_| panic!("an incompatible attachment cannot publish updates"),
    );
    assert!(result.err().unwrap().contains("incompatible"));
    assert_eq!(original.identity(), identity);
    assert!(original.state().owns_work);
    assert!(!original.0.stop.load(Ordering::Acquire));
    assert!(identity.record.root.is_current());
    assert!(original.pending_inputs().is_empty());
}
/// #2849 follow-up: each journaled outcome names the conversation the
/// provider had confirmed, and the daemon publishes that conversation
/// before committing it. After a reset replaces the conversation, the
/// helper must still recognize that projection while the outcome is
/// unacknowledged. A recognized projection stays a published alias, since the
/// census keeps naming it; an unrecognized one is not issued after the ack.
#[test]
fn an_unacknowledged_outcome_keeps_its_conversation_recognized_after_a_reset() {
    let mut fixture = resident_fixture();
    let followed = "aaaaaaaa-aaaa-4aaa-8aaa-aaaaaaaaaaaa";
    let current = "bbbbbbbb-bbbb-4bbb-8bbb-bbbbbbbbbbbb";
    let unrelated = "cccccccc-cccc-4ccc-8ccc-cccccccccccc";
    *fixture.server.actor.0.confirmed_session.lock().unwrap() = Some(followed.into());
    let notify = fixture.server.notifier();
    notify(Update::Execution {
        run: crate::model::RunId::new(),
        update: crate::agent_execution::Update::Finished {
            state: crate::agent_execution::State::Succeeded,
            result: Default::default(),
        },
    });
    *fixture.server.actor.0.confirmed_session.lock().unwrap() = Some(current.into());
    let page = fixture.server.journal.lock().unwrap().page(0).unwrap();
    assert_eq!(page.len(), 1);
    assert_eq!(page[0].confirmed_session.as_deref(), Some(followed));
    let continuity = chat::NativeContinuity::RetainedClaudeActor { protocol: PROTOCOL };
    let call = |server: &mut Server, method: &str, args: Value| {
        let (proof, epoch) = (server.proof.clone(), server.epoch);
        server.invoke(Invocation {
            proof,
            epoch: Some(epoch),
            method: method.into(),
            args,
        })
    };
    let recognize = |server: &mut Server, session| {
        let projected = published_source(&server.source, Some(session), &continuity);
        call(server, "recognize_sources", json!([[projected]]))
    };
    recognize(&mut fixture.server, followed).unwrap();
    assert!(recognize(&mut fixture.server, unrelated).is_err());
    call(&mut fixture.server, "ack_outbox", json!([page[0].sequence])).unwrap();
    // The daemon's census now names the followed projection. Republishing
    // the current conversation authenticates that row first.
    recognize(&mut fixture.server, followed).unwrap();
    // An outcome acknowledged without its projection ever being recognized
    // leaves nothing issued.
    *fixture.server.actor.0.confirmed_session.lock().unwrap() = Some(unrelated.into());
    notify(Update::Execution {
        run: crate::model::RunId::new(),
        update: crate::agent_execution::Update::Finished {
            state: crate::agent_execution::State::Succeeded,
            result: Default::default(),
        },
    });
    *fixture.server.actor.0.confirmed_session.lock().unwrap() = Some(current.into());
    let sequence = fixture.server.journal.lock().unwrap().latest().unwrap();
    call(&mut fixture.server, "ack_outbox", json!([sequence])).unwrap();
    assert!(
        recognize(&mut fixture.server, unrelated).is_err(),
        "an acknowledged outcome issues no further conversation"
    );
}
#[test]
fn inspection_commits_the_exact_captured_alias_before_a_concurrent_reset() {
    let mut fixture = resident_fixture();
    let a = "aaaaaaaa-aaaa-4aaa-8aaa-aaaaaaaaaaaa";
    let b = "bbbbbbbb-bbbb-4bbb-8bbb-bbbbbbbbbbbb";
    {
        let mut state = fixture.server.actor.0.state.lock().unwrap();
        state.session_id = Some(a.into());
        confirm_installed_snapshot(&mut state);
    }
    *fixture.server.actor.0.confirmed_session.lock().unwrap() = Some(a.into());
    let expected_a = published_source(
        &fixture.server.source,
        Some(a),
        &chat::NativeContinuity::RetainedClaudeActor { protocol: PROTOCOL },
    );
    let actor = fixture.server.actor.clone();
    INSPECT_SOURCES_CAPTURED.with(|slot| {
        *slot.borrow_mut() = Some(Box::new(move || {
            actor.0.state.lock().unwrap().session_id = Some(b.into());
            *actor.0.confirmed_session.lock().unwrap() = Some(b.into());
        }))
    });
    let response = fixture
        .server
        .invoke(Invocation {
            proof: fixture.server.proof.clone(),
            epoch: None,
            method: "inspect".into(),
            args: json!([]),
        })
        .unwrap();
    let inspection: ActorInspection = serde_json::from_value(response).unwrap();
    assert!(inspection.previous_sources.contains(&expected_a));
    assert_eq!(inspection.state.session_id.as_deref(), Some(b));
    let db = rusqlite::Connection::open_with_flags(
        fixture._root.path().join("journal/actor-journal.sqlite"),
        rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY,
    )
    .unwrap();
    let bytes: Vec<u8> = db
        .query_row(
            "SELECT value FROM metadata WHERE key='published_sources'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    let durable: Vec<chat::Session> = serde_json::from_slice(&bytes).unwrap();
    assert!(
        durable.contains(&expected_a),
        "the exact outgoing alias A must commit before resident B is sampled"
    );
}

pub(super) fn own_window(chat: crate::model::TerminalId, rows: u32) -> chat::own_window::Ask {
    chat::own_window::Ask {
        chat,
        rows,
        from: None,
        before: None,
        after: None,
        more: false,
        held: None,
    }
}

#[test]
fn public_identity_responses_commit_aliases_before_returning_and_skip_unchanged_writes() {
    for method in [
        "inspect",
        "state",
        "snapshot",
        "newest",
        "presentation",
        "own_window",
        "resolve_source",
    ] {
        let mut fixture = resident_fixture();
        let a = "aaaaaaaa-aaaa-4aaa-8aaa-aaaaaaaaaaaa";
        let b = "bbbbbbbb-bbbb-4bbb-8bbb-bbbbbbbbbbbb";
        {
            let mut state = fixture.server.actor.0.state.lock().unwrap();
            state.session_id = Some(a.into());
            confirm_installed_snapshot(&mut state);
        }
        *fixture.server.actor.0.confirmed_session.lock().unwrap() = Some(a.into());
        let source = fixture.server.source.clone();
        let expected_a = published_source(
            &source,
            Some(a),
            &chat::NativeContinuity::RetainedClaudeActor { protocol: PROTOCOL },
        );
        let path = fixture._root.path().join("journal/actor-journal.sqlite");
        let fault = rusqlite::Connection::open(&path).unwrap();
        fault.execute_batch("CREATE TRIGGER refuse_publication BEFORE INSERT ON metadata WHEN NEW.key='published_sources' BEGIN SELECT RAISE(ABORT,'fixture publication refusal'); END;").unwrap();
        let invoke = |server: &mut Server| {
            let args = match method {
                "inspect" | "newest" => json!([]),
                "state" => json!([0]),
                "snapshot" => json!([null]),
                "presentation" => json!([source.id, null]),
                "own_window" => json!([own_window(source.id, 256)]),
                "resolve_source" => json!([source]),
                _ => unreachable!(),
            };
            server.invoke(Invocation {
                proof: server.proof.clone(),
                epoch: Some(server.epoch),
                method: method.into(),
                args,
            })
        };
        assert!(
            invoke(&mut fixture.server)
                .unwrap_err()
                .contains("fixture publication refusal"),
            "no identity-bearing {method} response may precede the journal commit"
        );
        assert!(
            fixture
                .server
                .journal
                .lock()
                .unwrap()
                .published_sources()
                .is_empty()
        );
        fault
            .execute_batch("DROP TRIGGER refuse_publication;")
            .unwrap();
        invoke(&mut fixture.server).unwrap();
        let bytes: Vec<u8> = fault
            .query_row(
                "SELECT value FROM metadata WHERE key='published_sources'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        let durable: Vec<chat::Session> = serde_json::from_slice(&bytes).unwrap();
        assert!(
            durable.contains(&expected_a),
            "the returned {method} identity must already be durable"
        );
        fault.execute_batch("CREATE TRIGGER refuse_publication BEFORE INSERT ON metadata WHEN NEW.key='published_sources' BEGIN SELECT RAISE(ABORT,'unchanged publication wrote'); END; CREATE TRIGGER refuse_publication_update BEFORE UPDATE ON metadata WHEN NEW.key='published_sources' BEGIN SELECT RAISE(ABORT,'unchanged publication updated'); END;").unwrap();
        invoke(&mut fixture.server).expect("unchanged public identities must not write again");
        fault
            .execute_batch(
                "DROP TRIGGER refuse_publication; DROP TRIGGER refuse_publication_update;",
            )
            .unwrap();
        {
            let mut state = fixture.server.actor.0.state.lock().unwrap();
            state.session_id = Some(b.into());
            state.generation += 1;
        }
        *fixture.server.actor.0.confirmed_session.lock().unwrap() = Some(b.into());
        let resolved = fixture
            .server
            .invoke(Invocation {
                proof: fixture.server.proof.clone(),
                epoch: Some(fixture.server.epoch),
                method: "resolve_source".into(),
                args: json!([expected_a]),
            })
            .unwrap();
        let resolved: chat::Session = serde_json::from_value(resolved).unwrap();
        assert_eq!(resolved.launch.session_id.as_deref(), Some(b));
        assert!(fixture.server.published_sources().contains(&expected_a));
        assert!(fixture.server.published_sources().contains(&resolved));
    }
}

#[test]
fn source_resolution_checks_issued_membership_before_returning_current_thread() {
    let mut fixture = resident_fixture();
    let a = "aaaaaaaa-aaaa-4aaa-8aaa-aaaaaaaaaaaa";
    let b = "bbbbbbbb-bbbb-4bbb-8bbb-bbbbbbbbbbbb";
    fixture.server.source.launch.session_id = Some(a.into());
    let issued = fixture.server.source.clone();
    *fixture.server.actor.0.confirmed_session.lock().unwrap() = Some(b.into());
    let invoke = |server: &mut Server, source: &chat::Session| {
        server.invoke(Invocation {
            proof: server.proof.clone(),
            epoch: Some(server.epoch),
            method: "resolve_source".into(),
            args: json!([source]),
        })
    };
    let resolved: chat::Session =
        serde_json::from_value(invoke(&mut fixture.server, &issued).unwrap()).unwrap();
    assert_eq!(resolved.launch.session_id.as_deref(), Some(b));
    assert_eq!(resolved.launch.recipe, issued.launch.recipe);
    assert_eq!(resolved.proof, issued.proof);
    assert!(matches!(
        resolved.native_continuity,
        chat::NativeContinuity::RetainedClaudeActor { protocol: PROTOCOL }
    ));
    // A current projection is accepted too, without changing the issued
    // source or turning ordinary Ready/idle completion into process death.
    assert!(invoke(&mut fixture.server, &resolved).is_ok());
    for change in ["account", "cwd", "uuid", "erased", "proof", "listener"] {
        let mut foreign = issued.clone();
        match change {
            "account" => {
                foreign
                    .launch
                    .recipe
                    .environment
                    .insert("CLAUDE_CONFIG_DIR".into(), "/foreign/account".into());
            }
            "cwd" => foreign.launch.recipe.working_directory = "/foreign/project".into(),
            "uuid" => {
                foreign.launch.session_id = Some("cccccccc-cccc-4ccc-8ccc-cccccccccccc".into())
            }
            "erased" => foreign.launch.session_id = None,
            "proof" => {
                foreign.proof.as_mut().unwrap().host_incarnation =
                    crate::model::HostIncarnation::new("foreign")
            }
            "listener" => {
                foreign.owned_codex_listener = Some(chat::OwnedCodexListener {
                    socket: "/foreign/codex.sock".into(),
                    allocator: foreign.proof.clone().unwrap(),
                })
            }
            _ => unreachable!(),
        }
        assert!(
            invoke(&mut fixture.server, &foreign)
                .unwrap_err()
                .contains("exact issued descriptor"),
            "{change}"
        );
    }
    assert_eq!(fixture.server.source, issued);
    assert!(fixture.server.lineage.is_empty());
    assert!(fixture.server.pending.is_empty());
    assert_eq!(fixture.server.journal.lock().unwrap().latest().unwrap(), 0);
}
/// A daemon of another version repeats a chat's descriptor and its helper's
/// record without what it doesn't know of them.
#[test]
fn a_daemon_that_knows_less_of_a_chat_still_names_it() {
    let mut fixture = resident_fixture();
    let server = &mut fixture.server;
    server.source.launch.session_id = Some("aaaaaaaa-aaaa-4aaa-8aaa-aaaaaaaaaaaa".into());
    server.source.launch.draft_model = Some(Box::new(crate::model::ChatDraftModel {
        session: server.source.id,
        provider: server.source.launch.provider,
        model: Some("one-it-does-not-know-of".into()),
        reasoning: None,
    }));
    let own = server.source.clone();
    let mut repeated = own.clone();
    repeated.launch.draft_model = None;
    let mut record = server.identity.record.clone();
    record.build = None;
    // To close it, which needs no account home on the computer testing this.
    let attach = |server: &mut Server, source: &chat::Session, record: &Record| {
        server.invoke(Invocation {
            proof: server.proof.clone(),
            epoch: None,
            method: "attach_close".into(),
            args: json!([source, record]),
        })
    };
    let ask = |server: &mut Server, method: &str, args: Value| {
        server.invoke(Invocation {
            proof: server.proof.clone(),
            epoch: Some(server.epoch),
            method: method.into(),
            args,
        })
    };
    attach(server, &repeated, &record).unwrap();
    server.close_only = false;
    ask(server, "resolve_source", json!([repeated])).unwrap();
    ask(server, "update_source", json!([repeated, null, null])).unwrap();
    assert_eq!(
        server.source.launch.draft_model, own.launch.draft_model,
        "the helper keeps what only it knows"
    );

    // Another helper, or another chat, is still refused.
    let mut foreign = record.clone();
    foreign.terminal = crate::model::TerminalId::new();
    assert!(attach(server, &repeated, &foreign).is_err());
    let mut foreign = record.clone();
    foreign.boot = "another start of this computer".into();
    assert!(attach(server, &repeated, &foreign).is_err());
    let mut foreign = repeated.clone();
    foreign.launch.recipe.arguments.push("--another".into());
    assert!(attach(server, &foreign, &record).is_err());
    assert!(ask(server, "update_source", json!([foreign, null, null])).is_err());
}

#[test]
fn source_resolution_refuses_stale_cleanup_pending_and_process_completion() {
    for refusal in [
        "epoch",
        "proof",
        "close_only",
        "pending",
        "stopping",
        "closed",
        "completed",
    ] {
        let mut fixture = resident_fixture();
        let source = fixture.server.source.clone();
        let mut request = Invocation {
            proof: fixture.server.proof.clone(),
            epoch: Some(fixture.server.epoch),
            method: "resolve_source".into(),
            args: json!([source]),
        };
        match refusal {
            "epoch" => request.epoch = Some(uuid::Uuid::new_v4()),
            "proof" => request.proof.host_incarnation = crate::model::HostIncarnation::new("old"),
            "close_only" => fixture.server.close_only = true,
            "pending" => fixture.server.installed = false,
            "stopping" => fixture.server.session_stopping = true,
            "closed" => fixture.server.closed_snapshot = Some(Arc::new(Snapshot::default())),
            "completed" => fixture.server.actor.close().unwrap(),
            _ => unreachable!(),
        }
        let epoch = fixture.server.epoch;
        let error = fixture.server.invoke(request).unwrap_err();
        assert!(
            if matches!(refusal, "epoch" | "proof") {
                error.contains("superseded")
            } else if refusal == "close_only" {
                error.contains("close-only")
            } else {
                error.contains("live installed")
            },
            "{refusal}: {error}"
        );
        assert_eq!(fixture.server.epoch, epoch);
        assert_eq!(fixture.server.source, source);
        assert!(fixture.server.pending.is_empty());
    }
}
#[test]
fn source_resolution_uses_one_deadline_and_never_returns_a_cached_final_snapshot() {
    let root = tempfile::tempdir_in("/var/tmp").unwrap();
    let socket = root.path().join("resolve.sock");
    let listener = crate::descriptor::bind(&socket).unwrap();
    let mut actor = RemoteActor::fixture();
    Arc::get_mut(&mut actor.0).unwrap().socket = socket;
    let source = actor.0.source.clone();
    let epoch = actor.0.epoch;
    *actor.0.final_snapshot.lock().unwrap() = Some(Arc::new(Snapshot {
        exited: true,
        ..Default::default()
    }));
    let (release, wait) = crossbeam_channel::bounded(1);
    let peer = thread::spawn(move || {
        let (control, _) = crate::descriptor::accept(&listener).unwrap();
        let request: Invocation = receive(&control, TIMEOUT).unwrap();
        assert_eq!(request.method, "resolve_source");
        assert_eq!(request.epoch, Some(epoch));
        // Stall until the client has returned: a client that ignored its
        // deadline would never return.
        let _ = wait.recv();
    });
    let started = Instant::now();
    let (actor, error) = crate::test_timing::returns("source resolution", move || {
        let error = actor
            .resolve_source_until(&source, Instant::now() + Duration::from_millis(40))
            .unwrap_err();
        (actor, error)
    });
    let _ = release.send(());
    peer.join().unwrap();
    assert!(error.contains("deadline"), "{error}");
    // Sooner than the socket timeout an ignored deadline would fall back to.
    assert!(started.elapsed() < TIMEOUT);
    assert_eq!(actor.0.epoch, epoch);
    assert!(actor.pending_inputs().is_empty());
}
#[test]
fn close_only_discards_only_an_unowned_historical_terminal_view() {
    for actual_owner in ["none", "pair", "console"] {
        let mut fixture = resident_fixture();
        fixture.server.close_only = true;
        fixture.server.source.terminal = Some(Box::new(
            crate::terminal_ipc::TerminalDescriptor::relaunchable(
                fixture.server.source.id,
                fixture.server.source.launch.recipe.clone(),
                None,
            )
            .session,
        ));
        if actual_owner == "pair" {
            let mut pair = fixture.server.identity.record.clone();
            pair.kind = Kind::Terminal;
            fixture.server.paired_holder = Some(pair);
        } else if actual_owner == "console" {
            fixture.server.execution_console = Some(fixture.server.source.launch.recipe.clone());
        }
        let issued = fixture.server.source.clone();
        let mut cleared = issued.clone();
        cleared.terminal = None;
        let result = fixture.server.invoke(Invocation {
            proof: fixture.server.proof.clone(),
            epoch: Some(fixture.server.epoch),
            method: "update_source".into(),
            args: json!([
                cleared,
                fixture.server.execution_console,
                fixture.server.paired_holder
            ]),
        });
        if actual_owner == "none" {
            result.unwrap();
            assert!(fixture.server.source.terminal.is_none());
            assert!(fixture.server.lineage.contains(&issued));
        } else {
            assert!(
                result
                    .unwrap_err()
                    .contains("cannot change paired ownership")
            );
            assert_eq!(fixture.server.source, issued);
            assert!(fixture.server.lineage.is_empty());
        }
        assert!(!fixture.server.actor.is_completed());
    }
}
#[test]
fn resident_naming_does_not_need_a_helper_socket() {
    let actor = RemoteActor::fixture();
    assert_eq!(actor.conversation_title().unwrap(), (None, None));
    assert!(!actor.0.socket.exists());
}
/// Muse's own names and a title a provider withdrew were saved as the
/// channel's, which gives them up only when told there is none.
#[test]
fn a_helper_says_that_the_provider_withdrew_its_title() {
    let fixture = resident_fixture();
    let report = || {
        let reply = serde_json::to_value(fixture.server.resident().unwrap()).unwrap();
        serde_json::from_value::<Resident>(reply).unwrap()
    };
    assert!(!RemoteActor::naming_of(&report()).provider_cleared);
    fixture
        .server
        .actor
        .0
        .state
        .lock()
        .unwrap()
        .provider_title_cleared = true;
    let naming = RemoteActor::naming_of(&report());
    assert!(naming.provider_cleared && naming.provider.is_none());

    let mut older = serde_json::to_value(report()).unwrap();
    older
        .as_object_mut()
        .unwrap()
        .remove("provider_title_cleared");
    let older = serde_json::from_value::<Resident>(older).unwrap();
    assert!(!RemoteActor::naming_of(&older).provider_cleared);
}
/// The daemon asks for this state after every update of a conversation, so
/// wording notices for it would read the response's Markdown each time.
#[test]
fn a_state_reply_words_no_notice() {
    use crate::notifications::Kind;

    let fixture = resident_fixture();
    {
        let mut state = fixture.server.actor.0.state.lock().unwrap();
        Arc::make_mut(&mut state.notification_preview).observe(&chat::Event::Item(chat::Item {
            id: "answer".into(),
            role: chat::Role::Assistant,
            at: None,
            started_at: None,
            content: chat::ItemContent::Text {
                text: "The **answer**".into(),
                thinking: false,
                phase: chat::Phase::default(),
            },
        }));
        assert_eq!(
            chat::notification::notification_content(&state, Kind::Succeeded).preview,
            "The answer"
        );
    }
    let reply = serde_json::to_value(fixture.server.resident().unwrap()).unwrap();
    // Present, because released daemons require the field.
    assert_eq!(reply["notification_content"], json!([]));
}
#[test]
fn a_delayed_waiting_sample_cannot_undo_an_exact_resolution() {
    use super::super::journal::WaitingAttention;
    use crate::agent::ActivityState;
    use crate::chat::runtime::RetainedWaiting;

    let fixture = resident_fixture();
    let actor = RemoteActor::fixture();
    *actor.0.state.lock().unwrap() = Arc::new(fixture.server.resident().unwrap());

    let append = |update| {
        // Stop at the journal publication, before the notification callback
        // advances the helper's general revision.
        fixture
            .server
            .journal
            .lock()
            .unwrap()
            .append(&update, None)
            .unwrap();
        fixture.server.resident().unwrap()
    };
    let open = |key: &str| {
        append(Update::Attention(crate::notifications::Evidence {
            key: key.into(),
            kind: crate::notifications::Kind::Waiting,
        }))
    };
    let working = Update::Activity {
        state: ActivityState::Working,
        generation: 0,
        background: None,
    };
    let initial = fixture.server.resident().unwrap();
    assert_eq!(initial.waiting_attention, Some(WaitingAttention::Unknown));
    assert!(actor.publish_resident(append(working.clone())));
    assert!(actor.publish_resident(initial));
    assert_eq!(
        actor.waiting_resolution(None),
        Some(RetainedWaiting::Resolved)
    );

    let earlier = open("first request");
    let sequence = earlier.outbox_latest;
    assert!(actor.publish_resident(earlier.clone()));
    assert_eq!(
        actor.waiting_resolution(Some(sequence)),
        Some(RetainedWaiting::Current)
    );

    let settled = append(working);
    assert_eq!(settled.changed, earlier.changed);
    assert_eq!(settled.generation, earlier.generation);
    assert_eq!(settled.outbox_latest, sequence);
    assert!(actor.publish_resident(settled));
    assert!(actor.publish_resident(earlier));
    assert_eq!(
        actor.waiting_resolution(Some(sequence)),
        Some(RetainedWaiting::Resolved)
    );

    let later = open("next request");
    let next_sequence = later.outbox_latest;
    assert!(next_sequence > sequence);
    assert!(actor.publish_resident(later));
    assert_eq!(
        actor.waiting_resolution(Some(sequence)),
        Some(RetainedWaiting::Superseded)
    );
    assert_eq!(
        actor.waiting_resolution(Some(next_sequence)),
        Some(RetainedWaiting::Current)
    );
}

#[test]
fn an_old_helper_can_settle_a_wait_without_publishing_another_outcome() {
    use crate::agent::ActivityState;
    use crate::chat::runtime::RetainedWaiting;

    let actor = RemoteActor::fixture();
    let mut older = actor.state().as_ref().clone();
    older.waiting_attention = None;
    older.completed = false;
    older.activity = ActivityState::Waiting;
    older.waiting = true;
    older.outbox_latest = 3;
    assert!(actor.publish_resident(older.clone()));
    assert_eq!(
        actor.waiting_resolution(Some(3)),
        Some(RetainedWaiting::Current)
    );

    let mut working = older.clone();
    working.activity = ActivityState::Working;
    working.waiting = false;
    working.changed += 1;
    assert!(actor.publish_resident(working.clone()));
    assert_eq!(
        actor.waiting_resolution(Some(3)),
        Some(RetainedWaiting::Current)
    );
    assert!(actor.publish_resident_inner(working.clone(), false, Some(&working)));
    assert!(actor.state().legacy_waiting_settled);
    assert_eq!(actor.state().waiting_attention, None);
    assert_eq!(
        actor.waiting_resolution(Some(3)),
        Some(RetainedWaiting::Resolved)
    );

    // The old transport may have copied Working just before another wait
    // advanced the journal. That mixed sample cannot clear the new request.
    working.changed += 1;
    working.outbox_latest = 4;
    assert!(actor.publish_resident(working));
    assert_eq!(
        actor.waiting_resolution(Some(4)),
        Some(RetainedWaiting::Current)
    );
    older.changed += 3;
    older.outbox_latest = 4;
    assert!(actor.publish_resident(older));
    assert_eq!(
        actor.waiting_resolution(Some(4)),
        Some(RetainedWaiting::Current)
    );
}

#[test]
fn older_legacy_replies_cannot_confirm_a_wait_opened_after_they_were_requested() {
    use crate::agent::ActivityState;
    use crate::chat::runtime::RetainedWaiting;

    let actor = RemoteActor::fixture();
    let mut initial = actor.state().as_ref().clone();
    initial.waiting_attention = None;
    initial.completed = false;
    initial.activity = ActivityState::Working;
    initial.waiting = false;
    initial.outbox_latest = 2;
    assert!(actor.publish_resident(initial.clone()));

    let mut newest = initial.clone();
    newest.activity = ActivityState::Waiting;
    newest.waiting = true;
    newest.outbox_latest = 3;
    assert!(actor.publish_resident(newest.clone()));

    let mut delayed = initial.clone();
    delayed.outbox_latest = 3;
    // Two readers copied Working before the outbox received the new wait.
    for _ in 0..2 {
        assert!(actor.publish_resident_inner(delayed.clone(), false, Some(&initial)));
        assert_eq!(
            actor.waiting_resolution(Some(3)),
            Some(RetainedWaiting::Current)
        );
    }
    // Re-reading after the first publication sees the current Waiting.
    assert!(actor.publish_resident_inner(newest, false, Some(&delayed)));
    assert_eq!(
        actor.waiting_resolution(Some(3)),
        Some(RetainedWaiting::Current)
    );
}

#[test]
fn an_idle_legacy_attachment_fetches_a_full_state_at_the_same_revision() {
    let mut fixture = resident_fixture();
    fixture.server.actor.0.state.lock().unwrap().ready = true;
    fixture.server.journal.lock().unwrap().waiting_attention = None;
    let revision = fixture.server.revision();
    let proof = fixture.server.proof.clone();
    let epoch = fixture.server.epoch;
    let state = |after| Invocation {
        proof: proof.clone(),
        epoch: Some(epoch),
        method: "state".into(),
        args: json!([after]),
    };
    let ordinary = state(revision);
    assert!(fixture.server.invoke(ordinary).unwrap().is_null());
    let actor = RemoteActor::fixture();
    let mut initial = fixture.server.resident().unwrap();
    assert!(initial.legacy_activity_is_settled());
    initial.generation = initial.generation.max(actor.state().generation);
    initial.changed = initial.changed.max(actor.state().changed);
    assert!(actor.publish_resident(initial));
    let before = actor.state();
    let after = before.waiting_state_cursor();
    assert_ne!(after, revision);
    let forced = state(after);
    let next: Option<Resident> =
        serde_json::from_value(fixture.server.invoke(forced).unwrap()).unwrap();
    let mut next = next.expect("unchanged revision still carries the authenticated state");
    next.generation = actor.state().generation;
    next.changed = actor.state().changed;
    assert!(actor.publish_resident_inner(next, false, Some(&before)));
    assert_eq!(
        actor.waiting_resolution(None),
        Some(crate::chat::runtime::RetainedWaiting::Resolved)
    );
}

#[test]
fn a_wait_appended_after_active_metadata_was_sampled_is_still_open() {
    use super::super::journal::WaitingAttention;

    let fixture = resident_fixture();
    let open = Update::Attention(crate::notifications::Evidence {
        key: "wait-after-copy".into(),
        kind: crate::notifications::Kind::Waiting,
    });
    let first = fixture
        .server
        .resident_after_copy(|| {
            let mut journal = fixture.server.journal.lock().unwrap();
            journal.append(&open, None).unwrap();
        })
        .unwrap();
    assert!(!first.activity.waits_on_user());
    assert_eq!(
        first.waiting_attention,
        Some(WaitingAttention::Open(first.outbox_latest))
    );
    let sequence = first.outbox_latest;
    let proxy = RemoteActor::fixture();
    *proxy.0.state.lock().unwrap() = Arc::new(first);
    assert_eq!(
        proxy.waiting_resolution(Some(sequence)),
        Some(crate::chat::runtime::RetainedWaiting::Current)
    );
}
#[test]
fn resident_samples_finished_at_failure_and_subagents_coherently_with_busy_state() {
    let fixture = resident_fixture();
    {
        let mut state = fixture.server.actor.0.state.lock().unwrap();
        state.ready = true;
        state.busy = false;
        state.turn_generation = 2;
        state.finished_at = Some(1_700_000_000_500);
        state.error = Some("usage limit reached".into());
        state.capabilities.interrupt_stops_background = true;
        state.subagents.push(crate::chat::Subagent {
            id: "bg-1".into(),
            kind: "Explore".into(),
            description: "Running task".into(),
            status: crate::chat::ToolStatus::Running,
            background: true,
            model: None,
            waiting: false,
            detail: String::new(),
            items: Vec::new(),
        });
    }
    let sampled = fixture
        .server
        .resident_after_copy(|| {
            // Simulate a subsequent turn starting after `resident_inner` drops
            // `state.lock()`: `finished_at`, `error`, and `subagents` all move
            // on, but the sampled `Resident` must stay coherent with the
            // idle/finished state it already copied.
            let mut state = fixture.server.actor.0.state.lock().unwrap();
            state.busy = true;
            state.turn_generation = 3;
            state.finished_at = None;
            state.error = None;
            state.subagents.clear();
        })
        .unwrap();
    assert!(!sampled.busy);
    assert_eq!(sampled.close.turn_generation, 2);
    assert_eq!(sampled.finished_at, Some(1_700_000_000_500));
    assert_eq!(sampled.failure.as_deref(), Some("usage limit reached"));
    assert_eq!(sampled.background_subagents, vec!["bg-1".to_string()]);
    assert_eq!(sampled.interrupt_subagents, vec!["bg-1".to_string()]);
}

#[test]
fn concurrent_ready_publication_cannot_be_hidden_by_a_new_revision_on_old_metadata() {
    let mut fixture = resident_fixture();
    fixture.server.actor.0.state.lock().unwrap().ready = false;
    let first = fixture
        .server
        .resident_after_copy(|| {
            let mut state = fixture.server.actor.0.state.lock().unwrap();
            state.ready = true;
            state.generation += 1;
            drop(state);
            fixture.server.changed.fetch_add(1, Ordering::Release);
        })
        .unwrap();
    assert!(!first.ready);
    assert_ne!(first.changed, fixture.server.revision());
    let response = fixture
        .server
        .invoke(Invocation {
            proof: fixture.server.proof.clone(),
            epoch: Some(fixture.server.epoch),
            method: "state".into(),
            args: json!([first.changed]),
        })
        .unwrap();
    let next: Option<Resident> = serde_json::from_value(response).unwrap();
    assert!(
        next.unwrap().ready,
        "the next real state RPC must fetch the raced Ready transition"
    );
}
#[test]
fn read_only_inspection_of_a_stalled_exact_peer_obeys_one_budget_without_actor_changes() {
    let fixture = resident_fixture();
    let mut record = fixture.server.identity.record.clone();
    record.boot = crate::daemon::read_boot_id().unwrap();
    record
        .build
        .as_mut()
        .unwrap()
        .capabilities
        .push(CAPABILITY.into());
    let socket = fixture._root.path().join("deadline-inspect.sock");
    let listener = crate::descriptor::bind(&socket).unwrap();
    listener.set_nonblocking(true).unwrap();
    // The listener authenticates as this process and the kernel queues the
    // connection and request. Leaving them queued stalls the response without
    // a peer thread that could block forever if the client never connects.
    let epoch = fixture.server.epoch;
    let source = fixture.server.source.clone();
    let proof = fixture.server.proof.clone();
    let started = Instant::now();
    let error = crate::test_timing::returns("the stalled inspection", move || {
        RemoteActor::inspect_at_until(
            &record,
            proof,
            &socket,
            Instant::now() + Duration::from_millis(250),
        )
        .err()
        .expect("stalled inspection must time out")
    });
    assert_eq!(
        error,
        interrupted_request(
            "inspect",
            crate::chat::failure::actor_transport::DEADLINE.into()
        ),
    );
    let (control, _) =
        crate::descriptor::accept(&listener).expect("inspection must reach the peer");
    let request: Invocation = receive(&control, TIMEOUT).expect("inspection must send its request");
    assert_eq!(request.method, "inspect");
    assert!(request.epoch.is_none());
    assert!(started.elapsed() < TIMEOUT);
    assert_eq!(fixture.server.epoch, epoch);
    assert_eq!(fixture.server.source, source);
    assert!(!fixture.server.actor.is_completed());
    assert!(fixture.server.pending.is_empty());
    assert_eq!(fixture.server.journal.lock().unwrap().latest().unwrap(), 0);
}

#[test]
fn proved_close_wins_over_delayed_live_metadata_and_disconnection_publications() {
    let actor = RemoteActor::fixture();
    let delayed = actor.state().as_ref().clone();
    let snapshot = Snapshot {
        generation: 42,
        exited: true,
        ..Default::default()
    };
    actor.publish_closed(snapshot.clone());
    assert!(
        !actor.publish_resident(delayed),
        "the actual worker publication rechecks the stop fence under the state lock"
    );
    actor.publish_unavailable("late socket failure");
    let state = actor.state();
    assert!(state.completed);
    assert!(!state.owns_work);
    assert!(state.failure.is_none());
    assert_eq!(actor.snapshot(None), Some(snapshot));
}
#[test]
fn proved_close_keeps_exact_final_publication_without_a_live_socket() {
    let actor = RemoteActor::fixture();
    let snapshot = Snapshot {
        generation: 42,
        session_id: Some("final-session".into()),
        title: Some("final-title".into()),
        exited: true,
        ..Default::default()
    };
    *actor.0.final_snapshot.lock().unwrap() = Some(Arc::new(snapshot.clone()));
    assert_eq!(actor.snapshot(None), Some(snapshot));
    assert!(actor.snapshot(Some(42)).is_none());
    assert!(actor.owns_work());
    actor.0.preserved.store(true, Ordering::Release);
    assert!(!actor.owns_work());
    assert!(
        actor.state().owns_work,
        "detaching this proxy does not claim provider teardown"
    );
}
#[test]
fn commit_seals_exact_pre_id_capability_before_confirmation_race() {
    let mut fixture = resident_fixture();
    let server = &mut fixture.server;
    server.installed = false;
    let published = published_source(
        &server.source,
        None,
        &chat::NativeContinuity::RetainedClaudeActor { protocol: PROTOCOL },
    );
    *server.actor.0.confirmed_session.lock().unwrap() = Some(uuid::Uuid::new_v4().to_string());
    let commit = || Invocation {
        proof: server.proof.clone(),
        epoch: Some(server.epoch),
        method: "commit".into(),
        args: Value::Null,
    };
    let request = commit();
    server.invoke(request).unwrap();
    assert!(server.installed);
    assert!(server.lineage.contains(&published));
    assert!(published.launch.session_id.is_none());
    let before = serde_json::to_vec(&server.lineage).unwrap();
    let request = Invocation {
        proof: server.proof.clone(),
        epoch: Some(server.epoch),
        method: "commit".into(),
        args: Value::Null,
    };
    server.invoke(request).unwrap();
    assert_eq!(
        serde_json::to_vec(&server.lineage).unwrap(),
        before,
        "lost commit ACK must permit idempotent repeat"
    );
    let stale = Invocation {
        proof: server.proof.clone(),
        epoch: Some(uuid::Uuid::new_v4()),
        method: "commit".into(),
        args: Value::Null,
    };
    assert!(server.invoke(stale).unwrap_err().contains("superseded"));
    assert_eq!(serde_json::to_vec(&server.lineage).unwrap(), before);
    let request = Invocation {
        proof: server.proof.clone(),
        epoch: Some(server.epoch),
        method: "update_source".into(),
        args: json!([published, null, null]),
    };
    server.invoke(request).unwrap();
    assert_eq!(server.source, published);
    let mut forged = published;
    forged.launch.session_id = Some(uuid::Uuid::new_v4().to_string());
    let request = Invocation {
        proof: server.proof.clone(),
        epoch: Some(server.epoch),
        method: "update_source".into(),
        args: json!([forged, null, null]),
    };
    assert!(
        server.invoke(request).is_err(),
        "commit must not admit invented thread IDs"
    );
}
#[test]
fn visibility_does_not_survive_preserve_or_reattachment() {
    let mut fixture = resident_fixture();
    let server = &mut fixture.server;
    let action = |server: &Server, method: &str, args: Value| Invocation {
        proof: server.proof.clone(),
        epoch: Some(server.epoch),
        method: method.into(),
        args,
    };
    server
        .invoke(action(server, "visible", json!([true])))
        .unwrap();
    assert!(server.actor.0.visible.load(Ordering::Acquire));
    server
        .invoke(action(server, "preserve", json!([])))
        .unwrap();
    server
        .invoke(action(server, "visible", json!([true])))
        .unwrap();
    assert!(!server.actor.0.visible.load(Ordering::Acquire));

    // An unexpected disconnect can leave the old visibility bit set. The
    // next attached daemon has to publish its own subscriber visibility.
    server.actor.set_visible(true);
    let attach = Invocation {
        proof: server.proof.clone(),
        epoch: None,
        method: "attach_close".into(),
        args: json!([server.source, server.identity.record]),
    };
    server.invoke(attach).unwrap();
    assert!(!server.actor.0.visible.load(Ordering::Acquire));
}

#[test]
fn conditional_idle_close_refuses_stale_or_preserved_attachment_without_stopping_provider() {
    for refusal in ["epoch", "proof", "preserved"] {
        let mut fixture = resident_fixture();
        let server = &mut fixture.server;
        let generation = server.actor.snapshot(None).unwrap().generation;
        let mut request = Invocation {
            proof: server.proof.clone(),
            epoch: Some(server.epoch),
            method: "try_close_if_idle".into(),
            args: json!([generation]),
        };
        match refusal {
            "epoch" => request.epoch = Some(uuid::Uuid::new_v4()),
            "proof" => request.proof.host_incarnation = crate::model::HostIncarnation::new("old"),
            "preserved" => server.attachment_preserved = true,
            _ => unreachable!(),
        }
        assert!(server.invoke(request).is_err(), "{refusal}");
        assert!(!server.actor.is_completed(), "{refusal}");
        assert!(server.closed_snapshot.is_none(), "{refusal}");
        assert_eq!(server.actor.snapshot(None).unwrap().generation, generation);
    }
}

/// A daemon tells a stale generation, which it retries, from a refusal by
/// this exact text, so the helper must keep answering with it.
#[test]
fn idle_resume_close_reports_a_stale_generation_as_the_retryable_refusal() {
    let mut fixture = resident_fixture();
    let server = &mut fixture.server;
    let generation = server.actor.snapshot(None).unwrap().generation;
    let request = Invocation {
        proof: server.proof.clone(),
        epoch: Some(server.epoch),
        method: "close_if_idle_for_resume".into(),
        args: json!([generation.wrapping_add(1), false]),
    };
    assert_eq!(server.invoke(request).unwrap_err(), IDLE_CLOSE_CHANGED);
    assert!(!server.actor.is_completed());
    assert!(server.closed_snapshot.is_none());
    assert_eq!(server.actor.snapshot(None).unwrap().generation, generation);
}

#[test]
fn conditional_idle_close_keeps_provider_owned_queued_input() {
    let fixture = resident_fixture();
    let actor = &fixture.server.actor;
    let generation = {
        let mut state = actor.0.state.lock().unwrap();
        state.queued_messages.push(chat::QueuedMessage {
            id: "queued".into(),
            text: "Send when ready".into(),
            editable: true,
            delivery: chat::QueueDelivery::NextTurn,
            attachments: Vec::new(),
        });
        state.generation
    };
    let refused = actor
        .try_stop_if_idle(generation, DetachedWork::Spare)
        .unwrap_err();
    assert!(refused.contains("queued messages"), "{refused}");
    assert!(!actor.is_completed());
}

/// The caller learns at once that nobody answered, and whoever keeps the chat
/// reserved lets input in only once the helper can't act on the request.
#[test]
fn an_unanswered_retirement_returns_before_its_request_expires() {
    let actor = RemoteActor::fixture();
    let mut unconfirmed = actor
        .try_retire_idle_provider(0, DetachedWork::Spare)
        .unwrap_err();
    assert!(!actor.retirement_unconfirmed());
    let (_, expires) = unconfirmed.pending.as_mut().unwrap();
    *expires = Instant::now();
    unconfirmed.wait();
    assert!(actor.retirement_unconfirmed());
}

#[test]
fn retirement_refusal_leaves_provider_and_generation_unchanged() {
    let mut fixture = resident_fixture();
    let server = &mut fixture.server;
    let request = |server: &Server, generation, expires_at| Invocation {
        proof: server.proof.clone(),
        epoch: Some(server.epoch),
        method: "try_retire_idle_provider".into(),
        args: json!([generation, true, expires_at]),
    };
    let generation = server.actor.snapshot(None).unwrap().generation;
    let expired = crate::process::clock::since_boot().unwrap();
    let reply = server.invoke(request(server, generation, expired)).unwrap();
    assert!(matches!(
        serde_json::from_value::<ConditionalClosePublication>(reply).unwrap(),
        ConditionalClosePublication::Changed
    ));
    assert_eq!(server.actor.snapshot(None).unwrap().generation, generation);

    // Only the actor sees this queue at the point of close admission.
    server
        .actor
        .0
        .state
        .lock()
        .unwrap()
        .queued_messages
        .push(chat::QueuedMessage {
            id: "queued".into(),
            text: "Send when ready".into(),
            editable: true,
            delivery: chat::QueueDelivery::NextTurn,
            attachments: Vec::new(),
        });
    let reply = server
        .invoke(request(
            server,
            generation,
            expired + Duration::from_secs(5),
        ))
        .unwrap();
    assert!(matches!(
        serde_json::from_value::<ConditionalClosePublication>(reply).unwrap(),
        ConditionalClosePublication::Changed
    ));
    assert_eq!(server.actor.snapshot(None).unwrap().generation, generation);
    assert!(!server.actor.is_completed());
    assert!(!server.resident().unwrap().provider_parked);
}

#[test]
fn retirement_is_visible_when_close_publication_is_missing() {
    let fixture = resident_fixture();
    let actor = &fixture.server.actor;
    let generation = actor.snapshot(None).unwrap().generation;
    let expires_at = crate::process::clock::since_boot().unwrap() + TIMEOUT;
    assert_eq!(
        actor
            .claim_idle_close(
                generation,
                IdleClose::Retirement {
                    detached: DetachedWork::Spare,
                    expires_at,
                },
            )
            .unwrap(),
        IdleCloseOutcome::Granted
    );
    actor.close().unwrap();
    assert!(fixture.server.closed_snapshot.is_none());
    assert!(fixture.server.resident().unwrap().provider_parked);
}

#[test]
fn commit_alias_capacity_refuses_before_installation_or_lineage_mutation() {
    for byte_capacity in [false, true] {
        let mut fixture = resident_fixture();
        let server = &mut fixture.server;
        server.installed = false;
        let mut alias = server.source.clone();
        if byte_capacity {
            alias
                .launch
                .recipe
                .environment
                .insert("FIXTURE_METADATA".into(), "x".repeat(4 * 1024 * 1024));
            server.lineage.push(alias);
        } else {
            for _ in 0..1024 {
                alias.launch.session_id = Some(uuid::Uuid::new_v4().to_string());
                server.lineage.push(alias.clone());
            }
        }
        let before = serde_json::to_vec(&server.lineage).unwrap();
        let continuity = server
            .actor
            .0
            .state
            .lock()
            .unwrap()
            .native_continuity
            .clone();
        let request = Invocation {
            proof: server.proof.clone(),
            epoch: Some(server.epoch),
            method: "commit".into(),
            args: Value::Null,
        };
        assert!(
            server
                .invoke(request)
                .unwrap_err()
                .contains("lineage capacity")
        );
        assert!(!server.installed);
        assert_eq!(
            server.actor.0.state.lock().unwrap().native_continuity,
            continuity
        );
        assert_eq!(serde_json::to_vec(&server.lineage).unwrap(), before);
    }
}

#[test]
fn published_source_retains_issued_recipe_and_exact_account_identity() {
    let source = chat::Session {
        id: crate::model::TerminalId::new(),
        launch: chat::Launch {
            provider: crate::agent::Provider::Claude,
            recipe: crate::model::LaunchRecipe {
                program: "claude".into(),
                arguments: vec!["--session-id".into(), "issued".into()],
                working_directory: "/var/tmp".into(),
                environment: BTreeMap::from([("CLAUDE_CONFIG_DIR".into(), "/account-a".into())]),
                unset_environment: Default::default(),
            },
            session_id: None,
            draft_model: None,
        },
        proof: None,
        terminal: None,
        owned_codex_listener: None,
        native_continuity: chat::NativeContinuity::ReconnectOnly,
    };
    let continuity = chat::NativeContinuity::RetainedClaudeActor { protocol: PROTOCOL };
    let published = published_source(&source, Some("confirmed"), &continuity);
    assert_eq!(published.launch.recipe, source.launch.recipe);
    assert_eq!(published.launch.session_id.as_deref(), Some("confirmed"));
    let mut invented = published.clone();
    invented.launch.session_id = Some("invented".into());
    assert_ne!(published, invented);
    invented = published.clone();
    invented
        .launch
        .recipe
        .environment
        .insert("CLAUDE_CONFIG_DIR".into(), "/account-b".into());
    assert_ne!(published, invented);
    assert!(validate_pair(&source, None, None, None).is_ok());
    assert!(validate_pair(&source, Some(&source.launch.recipe), None, None).is_err());
}
#[test]
fn attachment_metadata_and_observation_are_local_and_body_free() {
    let actor = RemoteActor::fixture();
    actor.set_visible(false);
    actor.set_visible(true);
    assert_eq!(actor.observe_next_update(), 1);
    assert_eq!(*actor.0.desired_visible.lock().unwrap(), Some(true));
    assert!(actor.0.desired_observe.load(Ordering::Acquire));
    let snapshot = actor.attachment_snapshot();
    assert_eq!(snapshot.generation, 1);
    assert!(snapshot.ready);
    assert!(snapshot.items.is_empty());
}
#[test]
fn confirmed_install_updates_full_publication_once_and_is_idempotent() {
    let mut snapshot = Snapshot::default();
    assert_eq!(
        snapshot.native_continuity,
        chat::NativeContinuity::ReconnectOnly
    );
    confirm_installed_snapshot(&mut snapshot);
    assert!(matches!(
        snapshot.native_continuity,
        chat::NativeContinuity::RetainedClaudeActor { protocol: PROTOCOL }
    ));
    let generation = snapshot.generation;
    confirm_installed_snapshot(&mut snapshot);
    assert_eq!(snapshot.generation, generation);
}
#[test]
fn installed_actor_publications_preserve_valid_continuity_before_provider_id() {
    let fixture = resident_fixture();
    let server = &fixture.server;
    let resident = server.resident().unwrap();
    assert_eq!(
        resident.native_continuity,
        chat::NativeContinuity::RetainedClaudeActor { protocol: PROTOCOL }
    );
    let mut snapshot = server.actor.snapshot(None).unwrap();
    confirm_installed_snapshot(&mut snapshot);
    assert_eq!(snapshot.native_continuity, resident.native_continuity);
    let source = published_source(&server.source, None, &resident.native_continuity);
    assert!(source.launch.session_id.is_none());
    assert!(source.has_valid_native_continuity());
    assert!(
        !source.is_unstarted(),
        "installed pre-ID helper must never become an editable unstarted draft"
    );
    let mut invalid = source.clone();
    invalid.launch.provider = crate::agent::Provider::Codex;
    assert!(!invalid.has_valid_native_continuity());
    invalid = source;
    invalid.native_continuity = chat::NativeContinuity::RetainedClaudeActor {
        protocol: PROTOCOL + 1,
    };
    assert!(!invalid.has_valid_native_continuity());
}

#[test]
fn missing_install_commit_cannot_advertise_durable_continuity() {
    let actor = RemoteActor::fixture();
    actor.0.installed.store(false, Ordering::Release);
    {
        let mut state = actor.0.state.lock().unwrap();
        let state = Arc::make_mut(&mut state);
        state.installed = false;
        state.native_continuity = chat::NativeContinuity::ReconnectOnly;
    }
    assert!(actor.commit_installation().is_err());
    assert!(!actor.state().installed);
    assert_eq!(
        actor.state().native_continuity,
        chat::NativeContinuity::ReconnectOnly
    );
}

#[test]
fn a_failed_fresh_installation_retains_the_exact_reaper_and_allows_cancellation() {
    for (committed, superseded, refused) in [
        (true, false, false),
        (false, false, false),
        (true, true, false),
        (false, false, true),
    ] {
        let mut fixture = resident_fixture();
        fixture.server.installed = false;
        let mut actor = RemoteActor::fixture_at(fixture.server.socket.clone());
        let remote = Arc::get_mut(&mut actor.0).unwrap();
        remote.identity = fixture.server.identity.clone();
        remote.proof = fixture.server.proof.clone();
        remote.epoch = fixture.server.epoch;
        remote.installed.store(false, Ordering::Release);
        *remote.state.get_mut().unwrap() = Arc::new(fixture.server.resident().unwrap());
        let (control, startup_peer) = UnixStream::pair().unwrap();
        let owner = Arc::new(StartupOwner {
            terminal: crate::model::TerminalId::new(),
            control: Mutex::new(None),
            cancelled: AtomicBool::new(false),
            progress: Mutex::new(StartupProgress {
                outcome: chat::protocol::LaunchOutcome::Uncertain,
                ..Default::default()
            }),
            finished: std::sync::Condvar::new(),
            #[cfg(target_os = "linux")]
            observed: None,
        });
        *remote.startup.get_mut().unwrap() = Some(StartupConnection {
            control: Some(control),
            owner: owner.clone(),
            committing: false,
        });

        let result = thread::scope(|scope| {
            let helper = scope.spawn(|| {
                let server = &mut fixture.server;
                let (control, _) = crate::descriptor::accept(&server.listener).unwrap();
                let request: Invocation = receive(&control, TIMEOUT).unwrap();
                assert_eq!(request.method, "commit");
                chat::protocol::LaunchCleanup::request_startup_cancel(&actor);
                assert!(!disconnected(&startup_peer).unwrap());
                if refused {
                    send(
                        &control,
                        &Err::<Value, _>("Fixture refused installation"),
                        TIMEOUT,
                    )
                    .unwrap();
                    return;
                }
                if committed {
                    server.invoke(request).unwrap();
                }
                if superseded {
                    server.epoch = uuid::Uuid::new_v4();
                }
                // Drop the ACK even though the real helper may have applied the commit.
                control.shutdown(std::net::Shutdown::Both).unwrap();

                let mut ready = libc::pollfd {
                    fd: server.listener.as_raw_fd(),
                    events: libc::POLLIN,
                    revents: 0,
                };
                // SAFETY: the listener and initialized pollfd live through this call.
                let readable =
                    unsafe { libc::poll(&mut ready, 1, (TIMEOUT * 2).as_millis() as i32) };
                assert_eq!(readable, 1, "the proxy never asked the helper for proof");
                let (control, _) = crate::descriptor::accept(&server.listener).unwrap();
                let request: Invocation = receive(&control, TIMEOUT).unwrap();
                assert_eq!(request.method, "state", "never resend the commit");
                send(&control, &server.invoke(request), TIMEOUT).unwrap();
            });
            let result = actor.commit_installation();
            helper.join().unwrap();
            result
        });
        assert!(owner.cancelled.load(Ordering::Acquire));
        assert!(disconnected(&startup_peer).unwrap());
        let proved = committed && !superseded;
        assert_eq!(result.is_ok(), proved, "{result:?}");
        assert_eq!(actor.state().installed, proved);
        owner.progress.lock().unwrap().reaped = true;
        assert!(chat::protocol::LaunchCleanup::startup_reaped(&actor));
        assert_eq!(
            chat::protocol::LaunchCleanup::startup_cleanup_proof(&actor),
            Some(chat::protocol::LaunchOutcome::Uncertain),
        );
        owner.progress.lock().unwrap().outcome = chat::protocol::LaunchOutcome::TeardownProved;
        assert_eq!(
            chat::protocol::LaunchCleanup::startup_cleanup_proof(&actor),
            Some(chat::protocol::LaunchOutcome::TeardownProved),
        );
    }
}

#[test]
fn ordinary_exit_releases_an_already_waiting_startup_cleanup_caller() {
    use chat::protocol::{LaunchCleanup, LaunchOutcome};
    let (control, peer) = UnixStream::pair().unwrap();
    let owner = StartupOwner {
        terminal: crate::model::TerminalId::new(),
        control: Mutex::new(Some(control)),
        cancelled: AtomicBool::new(false),
        progress: Mutex::new(StartupProgress {
            outcome: LaunchOutcome::Uncertain,
            ..Default::default()
        }),
        finished: std::sync::Condvar::new(),
        #[cfg(target_os = "linux")]
        observed: None,
    };
    thread::scope(|scope| {
        let cleanup = scope.spawn(|| owner.cleanup());
        peer.set_read_timeout(Some(TIMEOUT)).unwrap();
        assert_eq!(std::io::Read::read(&mut &peer, &mut [0]).unwrap(), 0);
        owner.request_startup_cancel();
        assert!(
            cleanup
                .join()
                .unwrap()
                .unwrap_err()
                .contains("Daemon shutdown")
        );
    });
    assert_eq!(
        owner.startup_cleanup_proof(),
        Some(LaunchOutcome::Uncertain)
    );
}

#[test]
fn acknowledged_install_cannot_be_reversed_by_an_inflight_precommit_observation() {
    let root = tempfile::tempdir_in("/var/tmp").unwrap();
    let socket = root.path().join("install.sock");
    let listener = crate::descriptor::bind(&socket).unwrap();
    let mut actor = RemoteActor::fixture();
    Arc::get_mut(&mut actor.0).unwrap().socket = socket;
    actor.0.installed.store(false, Ordering::Release);
    let before = {
        let mut state = actor.0.state.lock().unwrap();
        let state = Arc::make_mut(&mut state);
        state.installed = false;
        state.native_continuity = chat::NativeContinuity::ReconnectOnly;
        state.clone()
    };
    let proof = actor.0.proof.clone();
    let epoch = actor.0.epoch;
    let peer = thread::spawn(move || {
        let (control, _) = crate::descriptor::accept(&listener).unwrap();
        let request: Invocation = receive(&control, TIMEOUT).unwrap();
        assert_eq!(request.method, "commit");
        assert_eq!(request.proof, proof);
        assert_eq!(request.epoch, Some(epoch));
        send(&control, &Ok::<Value, String>(Value::Null), TIMEOUT).unwrap();
    });
    actor.commit_installation().unwrap();
    peer.join().unwrap();
    // This is the exact precommit response an already-issued observer
    // RPC can return. Equal revisions cannot revoke a successful ACK.
    assert!(!actor.publish_resident(before.clone()));
    let installed = actor.state();
    assert!(installed.installed);
    assert_eq!(installed.changed, before.changed);
    assert_eq!(installed.generation, before.generation);
    assert_eq!(installed.confirmed_session, before.confirmed_session);
    assert_eq!(
        installed.native_continuity,
        chat::NativeContinuity::RetainedClaudeActor { protocol: PROTOCOL }
    );
    let mut contradictory = installed.as_ref().clone();
    contradictory.changed += 1;
    contradictory.generation += 1;
    contradictory.native_continuity = chat::NativeContinuity::ReconnectOnly;
    assert!(!actor.publish_resident(contradictory));
    let mut next = installed.as_ref().clone();
    next.changed += 1;
    next.generation += 1;
    assert!(actor.publish_resident(next));
    assert_eq!(actor.state().generation, before.generation + 1);
    let final_snapshot = Snapshot {
        exited: true,
        ..Default::default()
    };
    actor.publish_closed_inner(final_snapshot.clone(), None, Some(before));
    assert!(actor.state().completed);
    assert!(actor.state().installed);
    assert_eq!(actor.state().native_continuity, installed.native_continuity);
    assert_eq!(actor.snapshot(None), Some(final_snapshot));
}
#[test]
fn retained_active_model_status_rejects_equal_clock_stale_revisions() {
    let mut actor = RemoteActor::fixture();
    let (published, publications) = crossbeam_channel::unbounded();
    Arc::get_mut(&mut actor.0).unwrap().notify = Arc::new(move |update| {
        let _ = published.send(update);
    });
    let model = |name: &str| chat::ActiveModel {
        id: name.into(),
        label: name.into(),
        reasoning: None,
        default_reasoning: None,
        aliases: Vec::new(),
    };
    let mut older = actor.state().as_ref().clone();
    older.active_model_revision = 5;
    older.active_model = Some(model("older"));
    let mut newer = older.clone();
    newer.active_model_revision = 6;
    newer.active_model = Some(model("newer"));
    assert_eq!(older.changed, newer.changed);
    assert_eq!(older.generation, newer.generation);
    assert!(actor.publish_resident(older.clone()));
    assert!(actor.publish_resident(newer.clone()));
    for revision in [5, 6] {
        assert!(matches!(publications.recv_timeout(TIMEOUT).unwrap(),
            Update::ActiveModel { revision: actual, .. } if actual == revision));
    }
    assert!(!actor.publish_resident(older.clone()));
    assert!(publications.try_recv().is_err());
    let attached = actor.state();
    assert_eq!(attached.active_model_revision, 6);
    assert_eq!(attached.active_model, newer.active_model);
    actor.publish_closed_inner(
        Snapshot {
            exited: true,
            ..Snapshot::default()
        },
        None,
        Some(older),
    );
    let closed = actor.state();
    assert!(closed.completed);
    assert_eq!(closed.active_model_revision, 6);
    assert_eq!(closed.active_model, newer.active_model);
}

#[test]
fn confirmation_wakes_durable_broker_without_semantic_outcomes() {
    let mut actor = RemoteActor::fixture();
    let (sent, received) = crossbeam_channel::unbounded();
    Arc::get_mut(&mut actor.0).unwrap().notify = Arc::new(move |update| {
        sent.send(update).unwrap();
    });
    let mut confirmed = actor.state().as_ref().clone();
    confirmed.confirmed_session = Some(uuid::Uuid::new_v4().to_string());
    assert_eq!(confirmed.outbox_latest, confirmed.outbox_ack);
    assert!(actor.publish_resident(confirmed.clone()));
    assert!(
        received
            .try_iter()
            .any(|update| matches!(update, Update::RetainedOutcomes))
    );
    assert!(actor.publish_resident(confirmed));
    assert!(
        received.try_iter().next().is_none(),
        "unchanged metadata must not churn the broker"
    );
}

#[test]
fn confirmed_completion_wakes_settlement_even_with_an_unchanged_wait_and_outbox() {
    use crate::chat::runtime::RetainedWaiting;
    let mut actor = RemoteActor::open_waiting_fixture();
    let (sent, received) = crossbeam_channel::unbounded();
    Arc::get_mut(&mut actor.0).unwrap().notify = Arc::new(move |update| {
        sent.send(update).unwrap();
    });
    let mut resident = actor.state().as_ref().clone();
    resident.outbox_ack = resident.outbox_latest;
    assert!(actor.publish_resident(resident.clone()));
    assert!(
        received
            .try_iter()
            .all(|update| !matches!(update, Update::RetainedOutcomes))
    );
    resident.completed = true;
    resident.owns_work = true;
    assert!(actor.publish_resident(resident.clone()));
    assert_eq!(
        actor.waiting_resolution(None),
        Some(RetainedWaiting::Current)
    );
    assert!(
        received
            .try_iter()
            .all(|update| !matches!(update, Update::RetainedOutcomes))
    );
    resident.owns_work = false;
    assert!(actor.publish_resident(resident.clone()));
    assert_eq!(
        actor.waiting_resolution(None),
        Some(RetainedWaiting::Resolved)
    );
    assert!(
        received
            .try_iter()
            .any(|update| matches!(update, Update::RetainedOutcomes))
    );
    assert!(actor.publish_resident(resident));
    assert!(
        received
            .try_iter()
            .all(|update| !matches!(update, Update::RetainedOutcomes))
    );
    actor.wake_outcomes();
    assert!(
        received
            .try_iter()
            .any(|update| matches!(update, Update::RetainedOutcomes))
    );
}

#[test]
fn synchronous_refresh_publishes_all_transitions_and_rejects_a_delayed_observer_response() {
    let root = tempfile::tempdir_in("/var/tmp").unwrap();
    let socket = root.path().join("refresh.sock");
    let listener = crate::descriptor::bind(&socket).unwrap();
    let fixture = RemoteActor::fixture();
    let mut old = fixture.state().as_ref().clone();
    old.ready = false;
    old.busy = true;
    old.idle = false;
    old.activity = crate::agent::ActivityState::Working;
    let mut next = old.clone();
    next.changed += 1;
    next.generation += 1;
    next.prompt_revision = 1;
    next.ready = true;
    next.busy = false;
    next.idle = true;
    next.activity = crate::agent::ActivityState::Idle;
    next.confirmed_session = Some("confirmed-after-refresh".into());
    next.outbox_latest = 1;
    let usage = Update::AccountUsage {
        report: crate::account::LiveReport::Claude(crate::account::claude::LiveUpdate {
            windows: Vec::new(),
            status: None,
        }),
        observed_at: 123,
    };
    next.account_reports.push(usage.clone());
    let addresses = vec![chat::AgentAddress {
        address: "a1892b93e88999a7d".into(),
        subagent: "toolu_relocate".into(),
    }];
    next.agent_addresses = addresses.clone();
    let schedule = chat::Schedule {
        jobs: Vec::new(),
        wakeup: Some(chat::Wakeup {
            at: 600_000,
            ..Default::default()
        }),
        ..Default::default()
    };
    next.schedule = schedule.clone();
    // A helper that predates them reports none.
    let mut predating = serde_json::to_value(&next).unwrap();
    predating.as_object_mut().unwrap().remove("agent_addresses");
    predating.as_object_mut().unwrap().remove("schedule");
    let predating = serde_json::from_value::<Resident>(predating).unwrap();
    assert!(predating.agent_addresses.is_empty());
    assert!(predating.schedule.is_empty());
    let delayed = old.clone();
    let expected = vec![
        Update::Observed {
            generation: next.generation,
        },
        Update::Presentation,
        Update::Activity {
            state: next.activity,
            generation: next.generation,
            background: None,
        },
        Update::Schedule {
            generation: next.generation,
            schedule,
        },
        Update::Ready,
        Update::PromptAvailable,
        Update::RetainedOutcomes,
        usage,
        Update::AgentAddresses(addresses),
    ];
    let (observed_poll, poll_started) = crossbeam_channel::bounded(1);
    let (release, wait_release) = crossbeam_channel::bounded(1);
    let (processed, poll_processed) = crossbeam_channel::bounded(1);
    let (stop, stopped) = crossbeam_channel::bounded(1);
    let peer = thread::spawn(move || {
        // This ordering fixture models an older helper without readiness.
        let (watch, _) = crate::descriptor::accept(&listener).unwrap();
        let request: Invocation = receive(&watch, TIMEOUT).unwrap();
        assert_eq!(request.method, "watch");
        send(&watch, &Err::<Value, _>(UNKNOWN_METHOD.to_owned()), TIMEOUT).unwrap();
        // Hold the observer's response to force refresh_state to publish
        // the new resident before that observer returns an unchanged poll.
        let (observer, _) = crate::descriptor::accept(&listener).unwrap();
        let request: Invocation = receive(&observer, TIMEOUT).unwrap();
        assert_eq!(request.method, "state");
        observed_poll.send(()).unwrap();
        let (refresh, _) = crate::descriptor::accept(&listener).unwrap();
        let request: Invocation = receive(&refresh, TIMEOUT).unwrap();
        assert_eq!(request.method, "state");
        send(
            &refresh,
            &Ok::<Value, String>(serde_json::to_value(Some(next)).unwrap()),
            TIMEOUT,
        )
        .unwrap();
        wait_release.recv_timeout(TIMEOUT).unwrap();
        send(
            &observer,
            &Ok::<Value, String>(serde_json::to_value(Some(delayed)).unwrap()),
            TIMEOUT,
        )
        .unwrap();
        let (observer, _) = crate::descriptor::accept(&listener).unwrap();
        let request: Invocation = receive(&observer, TIMEOUT).unwrap();
        assert_eq!(request.method, "state");
        send(&observer, &Ok::<Value, String>(Value::Null), TIMEOUT).unwrap();
        processed.send(()).unwrap();
        let _ = stopped.recv_timeout(TIMEOUT);
    });
    let (published, publications) = crossbeam_channel::unbounded();
    let actor = RemoteActor::from_attached_at(
        Attached {
            protocol: PROTOCOL,
            close_only: false,
            identity: fixture.identity(),
            epoch: uuid::Uuid::new_v4(),
            resident: old,
            source: fixture.0.source.clone(),
            launch_account_scope: Err("fixture".into()),
            execution_environment: Default::default(),
            recovery_environment: BTreeMap::new(),
        },
        fixture.0.proof.clone(),
        None,
        socket,
        move |update| {
            let _ = published.send(update);
        },
    )
    .unwrap();
    poll_started.recv_timeout(TIMEOUT).unwrap();
    actor.refresh_state().unwrap();
    for expected in expected {
        assert_eq!(publications.recv_timeout(TIMEOUT).unwrap(), expected);
    }
    release.send(()).unwrap();
    poll_processed.recv_timeout(TIMEOUT).unwrap();
    assert!(
        publications.try_recv().is_err(),
        "a delayed stale observer response must publish no transitions"
    );
    assert!(actor.state().ready);
    assert_eq!(
        actor.state().confirmed_session.as_deref(),
        Some("confirmed-after-refresh")
    );
    assert_eq!(actor.state().activity, crate::agent::ActivityState::Idle);
    actor.0.stop.store(true, Ordering::Release);
    stop.send(()).unwrap();
    peer.join().unwrap();
}
/// #2849: the helper confirms a conversation and then journals the run
/// outcome that follows it. An outcome read must leave the proxy holding
/// an identity at least as new as its page, so the daemon cannot settle
/// that run before publishing the conversation it requires.
#[test]
fn an_outcome_page_is_never_newer_than_the_identity_read_with_it() {
    let root = tempfile::tempdir_in("/var/tmp").unwrap();
    let socket = root.path().join("outcome-read.sock");
    let listener = crate::descriptor::bind(&socket).unwrap();
    let actor = RemoteActor::fixture_at(socket);
    let unconfirmed = actor.state().as_ref().clone();
    assert!(unconfirmed.confirmed_session.is_none());
    let mut confirmed = unconfirmed.clone();
    confirmed.changed += 1;
    confirmed.confirmed_session = Some("confirmed-before-outcome".into());
    confirmed.outbox_latest += 1;
    let finished = OutboxEntry {
        sequence: confirmed.outbox_latest,
        update: Update::Execution {
            run: crate::model::RunId::new(),
            update: crate::agent_execution::Update::Finished {
                state: crate::agent_execution::State::Succeeded,
                result: Default::default(),
            },
        },
        confirmed_session: None,
        turn: None,
    };
    // The helper confirms and journals the outcome right after answering
    // the first request of the read, whichever request that is.
    let peer = thread::spawn(move || {
        let mut published = false;
        for _ in 0..4 {
            let (stream, _) = crate::descriptor::accept(&listener).unwrap();
            let request: Invocation = receive(&stream, TIMEOUT).unwrap();
            let reply = match request.method.as_str() {
                "state" => {
                    serde_json::to_value(Some(if published { &confirmed } else { &unconfirmed }))
                }
                "outbox_unacked" => serde_json::to_value(if published {
                    vec![finished.clone()]
                } else {
                    Vec::new()
                }),
                method => panic!("unexpected outcome-read request {method}"),
            };
            send(&stream, &Ok::<Value, String>(reply.unwrap()), TIMEOUT).unwrap();
            published = true;
        }
    });
    for _ in 0..2 {
        let page = actor.uncommitted_outcomes().unwrap();
        assert!(
            page.is_empty() || actor.state().confirmed_session.is_some(),
            "the page holds an outcome that follows a confirmation the proxy has not read"
        );
    }
    assert_eq!(
        actor.state().confirmed_session.as_deref(),
        Some("confirmed-before-outcome")
    );
    peer.join().unwrap();
}
/// #2339: while a close drains the outbox, the outcome broker refreshes
/// the same closed actor. When its newer reply is published first, the
/// close's older reply is stale, not a failed close.
#[test]
fn a_closed_refresh_overtaken_by_a_newer_one_is_stale_not_a_failure() {
    let root = tempfile::tempdir_in("/var/tmp").unwrap();
    let socket = root.path().join("closed-refresh.sock");
    let listener = crate::descriptor::bind(&socket).unwrap();
    let actor = RemoteActor::fixture_at(socket);
    let mut older = actor.state().as_ref().clone();
    older.completed = true;
    older.close.completed = true;
    let mut newer = older.clone();
    newer.changed += 1;
    newer.outbox_ack = 1;
    newer.outbox_latest = 1;
    actor.publish_closed_inner(
        Snapshot {
            exited: true,
            ..Default::default()
        },
        None,
        Some(newer.clone()),
    );
    // Current, yet it contradicts the acknowledged installation.
    let mut contradictory = newer.clone();
    contradictory.installed = false;
    let replies = [older, contradictory];
    let peer = thread::spawn(move || {
        for reply in replies {
            let (stream, _) = crate::descriptor::accept(&listener).unwrap();
            let request: Invocation = receive(&stream, TIMEOUT).unwrap();
            assert_eq!(request.method, "state");
            send(
                &stream,
                &Ok::<Value, String>(serde_json::to_value(Some(reply)).unwrap()),
                TIMEOUT,
            )
            .unwrap();
        }
    });
    actor.refresh_state().unwrap();
    assert_eq!(actor.state().changed, newer.changed);
    assert_eq!(actor.state().outbox_ack, 1);
    assert_eq!(
        actor.refresh_state().unwrap_err(),
        "Closed actor metadata was superseded during refresh"
    );
    peer.join().unwrap();
}
#[test]
fn oversized_input_refusal_keeps_the_next_normal_input_admissible() {
    let actor = RemoteActor::fixture();
    // More than a complete wire frame, while still below the aggregate
    // pending-byte budget: this must fail before publishing any receipt.
    let result = actor.submit(
        None,
        Command::Prompt {
            text: "x".repeat(35 * 1024 * 1024),
            attachments: Vec::new(),
            mode: chat::PromptMode::Send,
        },
    );
    assert!(matches!(result, Err(Rejection::Refused(_))));
    assert!(actor.pending_inputs().is_empty());
    assert!(actor.0.uncertain_input.lock().unwrap().is_none());
    assert_eq!(*actor.0.input_sequence.lock().unwrap(), 1);
    // Missing fixture socket makes this normal input uncertain, but it is
    // admitted as the first exact envelope, proving the oversized refusal
    // did not permanently fence this actor.
    let reply = actor.enqueue(None, Command::Refresh).unwrap();
    assert_eq!(actor.pending_inputs()[0].sequence, 1);
    assert!(matches!(
        reply.try_recv(),
        Err(crossbeam_channel::TryRecvError::Empty)
    ));
}
#[test]
fn failed_input_call_is_retransmitted_then_settled_by_the_helper() {
    let directory = tempfile::tempdir_in("/var/tmp").unwrap();
    let socket = directory.path().join("actor.sock");
    let actor = RemoteActor::fixture_at(socket.clone());
    // The helper is unreachable, so the original `input` call fails and
    // its delivery is unknown: it may never have reached the helper.
    let response = actor.enqueue(None, Command::Refresh).unwrap();
    let identity = actor.pending_inputs().pop().unwrap();
    assert_eq!(
        actor.enqueue_now(Command::Refresh).unwrap_err(),
        UNSETTLED_INPUT
    );
    actor.resolve_uncertain_input();
    let retransmit = |actor: &RemoteActor| {
        let uncertain = actor.0.uncertain_input.lock().unwrap();
        let retransmit = uncertain.as_ref().unwrap().retransmit.as_ref();
        retransmit.map(|retransmit| (retransmit.next, retransmit.delay))
    };
    let (next, delay) = retransmit(&actor).expect("a failed call schedules retransmission");
    assert!(next > Instant::now() && delay > RETRANSMIT_DELAY);
    let listener = crate::descriptor::bind(&socket).unwrap();
    listener.set_nonblocking(true).unwrap();
    actor.resolve_uncertain_input();
    assert_eq!(
        crate::descriptor::accept(&listener).unwrap_err().kind(),
        std::io::ErrorKind::WouldBlock,
        "nothing is retransmitted before its backoff elapses"
    );
    listener.set_nonblocking(false).unwrap();
    let expected = identity.clone();
    let helper = thread::spawn(move || {
        let (stream, _) = crate::descriptor::accept(&listener).unwrap();
        let request: Invocation = receive(&stream, TIMEOUT).unwrap();
        assert_eq!(request.method, "input");
        let (identity, payload): (InputIdentity, Value) =
            serde_json::from_value(request.args).unwrap();
        assert_eq!(identity, expected, "the exact original identity");
        assert_eq!(
            payload_digest(&serde_json::to_vec(&payload).unwrap()),
            identity.hash,
            "the exact original envelope"
        );
        let receipt = InputReceipt {
            identity,
            state: InputState::Acknowledged(Ok(())),
        };
        send(
            &stream,
            &Ok::<Value, String>(serde_json::to_value(receipt).unwrap()),
            TIMEOUT,
        )
        .unwrap();
    });
    let backdate = |actor: &RemoteActor| {
        let mut uncertain = actor.0.uncertain_input.lock().unwrap();
        uncertain
            .as_mut()
            .unwrap()
            .retransmit
            .as_mut()
            .unwrap()
            .next = Instant::now();
    };
    backdate(&actor);
    actor.resolve_uncertain_input();
    helper.join().unwrap();
    assert!(actor.0.uncertain_input.lock().unwrap().is_none());
    assert_eq!(response.try_recv(), Ok(Ok(())));
    assert!(actor.pending_inputs().is_empty());

    // Once its caller stops waiting, the input is never sent again: the
    // helper settles it instead, so it cannot start after the caller was
    // told its outcome is unknown, and the fence lifts.
    std::fs::remove_file(&socket).unwrap();
    let unknown = actor.enqueue(None, Command::Refresh).unwrap();
    let expected = actor.pending_inputs().pop().unwrap();
    backdate(&actor);
    actor
        .0
        .uncertain_input
        .lock()
        .unwrap()
        .as_mut()
        .unwrap()
        .acknowledgement_deadline = Instant::now();
    let listener = crate::descriptor::bind(&socket).unwrap();
    let settle =
        |listener: &UnixListener, expected: &InputIdentity, answer: Result<Value, String>| {
            let (stream, _) = crate::descriptor::accept(listener).unwrap();
            let request: Invocation = receive(&stream, TIMEOUT).unwrap();
            assert_eq!(request.method, "abandon_input", "never the input itself");
            let (identity, reason): (InputIdentity, String) =
                serde_json::from_value(request.args).unwrap();
            assert_eq!(&identity, expected);
            assert_eq!(reason, UNCONFIRMED_INPUT);
            send(&stream, &answer, TIMEOUT).unwrap();
        };
    // A helper that cannot settle the input yet, such as on a busy
    // journal, leaves the fence in place, and the proxy asks again after
    // its backoff.
    let busy = thread::scope(|scope| {
        let helper = scope.spawn(|| settle(&listener, &expected, Err("database is locked".into())));
        actor.resolve_uncertain_input();
        helper.join().unwrap();
        retransmit(&actor)
    });
    assert!(busy.is_some(), "the input stays fenced");
    backdate(&actor);
    let settled = InputReceipt {
        identity: expected.clone(),
        state: InputState::Acknowledged(Err(UNCONFIRMED_INPUT.into())),
    };
    thread::scope(|scope| {
        let helper = scope.spawn(|| {
            settle(
                &listener,
                &expected,
                Ok(serde_json::to_value(&settled).unwrap()),
            )
        });
        actor.resolve_uncertain_input();
        helper.join().unwrap();
    });
    assert!(actor.0.uncertain_input.lock().unwrap().is_none());
    assert_eq!(
        unknown.try_recv(),
        Ok(Err(Rejection::Refused(UNCONFIRMED_INPUT.into())))
    );
    assert!(actor.pending_inputs().is_empty());

    // An older helper cannot settle inputs at all. The proxy stops asking
    // and refuses new input at once, saying how to recover, instead of
    // making each one wait for a fence that will not lift.
    std::fs::remove_file(&socket).unwrap();
    let stuck = actor.enqueue(None, Command::Refresh).unwrap();
    let expected = actor.pending_inputs().pop().unwrap();
    assert_eq!(expected.sequence, 3);
    backdate(&actor);
    actor
        .0
        .uncertain_input
        .lock()
        .unwrap()
        .as_mut()
        .unwrap()
        .acknowledgement_deadline = Instant::now();
    let listener = crate::descriptor::bind(&socket).unwrap();
    thread::scope(|scope| {
        let helper = scope.spawn(|| settle(&listener, &expected, Err(UNKNOWN_METHOD.into())));
        actor.resolve_uncertain_input();
        helper.join().unwrap();
    });
    assert!(
        retransmit(&actor).is_none(),
        "an older helper is not asked again"
    );
    // Refused at once, for the conversation: waiting on the fence would end
    // in UNSETTLED_INPUT, and trying later changes nothing.
    assert_eq!(
        actor.enqueue(None, Command::Refresh).unwrap_err(),
        UNRESOLVABLE_INPUT
    );
    // A receipt the helper reports on its own still lifts the fence.
    actor.apply_receipts(&[InputReceipt {
        identity: expected,
        state: InputState::Acknowledged(Ok(())),
    }]);
    assert_eq!(stuck.try_recv(), Ok(Ok(())));
    drop(listener);
    actor.enqueue_now(Command::Refresh).unwrap();
    let expected = actor.pending_inputs().pop().unwrap();
    assert_eq!(expected.sequence, 4);

    // A helper that refuses to settle an input for now, as a full or busy
    // journal does, stops new input waiting on it after `SETTLE_ATTEMPTS`
    // refusals, but is still asked: one that recovers settles it. A refusal
    // its journal gives for good, as for an input it retired, ends the
    // asking at once, and new input is refused for the conversation.
    std::fs::remove_file(&socket).unwrap();
    let listener = crate::descriptor::bind(&socket).unwrap();
    let refuse = |actor: &RemoteActor, refusal: &str| {
        backdate(actor);
        {
            let mut uncertain = actor.0.uncertain_input.lock().unwrap();
            let uncertain = uncertain.as_mut().unwrap();
            uncertain.acknowledgement_deadline = Instant::now();
            uncertain.retransmit.as_mut().unwrap().next = Instant::now();
        }
        thread::scope(|scope| {
            let helper = scope.spawn(|| settle(&listener, &expected, Err(refusal.into())));
            actor.resolve_uncertain_input();
            helper.join().unwrap();
        });
    };
    let unsettleable = |actor: &RemoteActor| {
        actor
            .0
            .uncertain_input
            .lock()
            .unwrap()
            .as_ref()
            .unwrap()
            .unsettleable
    };
    let busy =
        "Actor input receipt capacity reached; commit completed receipts before sending more";
    for attempt in 1..=SETTLE_ATTEMPTS {
        assert!(!unsettleable(&actor), "new input still waits at {attempt}");
        refuse(&actor, busy);
        assert!(retransmit(&actor).is_some(), "still asking at {attempt}");
    }
    assert!(unsettleable(&actor), "new input no longer waits");
    assert_eq!(
        actor.enqueue(None, Command::Refresh).unwrap_err(),
        UNSETTLEABLE_INPUT
    );
    refuse(&actor, super::super::journal::RETIRED_RECEIPT);
    assert!(
        retransmit(&actor).is_none(),
        "a final refusal ends the asking"
    );
    assert_eq!(
        actor.enqueue(None, Command::Refresh).unwrap_err(),
        UNRESOLVABLE_INPUT
    );
    drop(listener);
    // A receipt the helper reports on its own still lifts the fence.
    actor.apply_receipts(&[InputReceipt {
        identity: expected,
        state: InputState::Acknowledged(Err(UNCONFIRMED_INPUT.into())),
    }]);
    assert!(actor.0.uncertain_input.lock().unwrap().is_none());
    actor.enqueue_now(Command::Refresh).unwrap();
}
/// An admitted input the actor's queue will not take is refused as its
/// cause: a closing actor's for good, a full queue's as crowded.
#[test]
fn an_input_the_actor_queue_refuses_is_refused_as_its_cause() {
    assert_eq!(unrun_input_outcome(QueueRefusal::Closed), CLOSING_INPUT);
    assert_eq!(unrun_input_outcome(QueueRefusal::Full), CROWDED_INPUT);
}
/// A helper that does not answer requests to settle an input, whether
/// unreachable or wedged so each request times out, is not counted as
/// refusing them. After `SETTLE_LIMIT` new input stops waiting on it, but
/// it is still asked, so a helper that returns can still settle it.
#[test]
fn new_input_stops_waiting_on_a_helper_that_never_answers() {
    let directory = tempfile::tempdir_in("/var/tmp").unwrap();
    let socket = directory.path().join("actor.sock");
    let actor = RemoteActor::fixture_at(socket.clone());
    let unknown = actor.enqueue(None, Command::Refresh).unwrap();
    let expected = actor.pending_inputs().pop().unwrap();
    let settle_now = |actor: &RemoteActor| {
        let mut uncertain = actor.0.uncertain_input.lock().unwrap();
        let uncertain = uncertain.as_mut().unwrap();
        uncertain.acknowledgement_deadline = Instant::now();
        uncertain.retransmit.as_mut().unwrap().next = Instant::now();
    };
    let state = |actor: &RemoteActor| {
        let uncertain = actor.0.uncertain_input.lock().unwrap();
        let uncertain = uncertain.as_ref().unwrap();
        (
            uncertain.settling_since.is_some(),
            uncertain.settle_failures,
            uncertain.unsettleable,
            uncertain.retransmit.is_some(),
        )
    };
    // An unreachable helper.
    for attempt in 1..=SETTLE_ATTEMPTS * 2 {
        settle_now(&actor);
        actor.resolve_uncertain_input();
        assert_eq!(
            state(&actor),
            (true, 0, false, true),
            "asked to settle, uncounted, at {attempt}"
        );
    }
    // A wedged helper takes the request and never answers it.
    let listener = crate::descriptor::bind(&socket).unwrap();
    listener.set_nonblocking(true).unwrap();
    let accept = |listener: &UnixListener| {
        let deadline = Instant::now() + TIMEOUT;
        loop {
            match crate::descriptor::accept(listener) {
                Ok((stream, _)) => {
                    stream.set_nonblocking(false).unwrap();
                    return stream;
                }
                Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                    assert!(Instant::now() < deadline, "the proxy never asked");
                    thread::sleep(Duration::from_millis(5));
                }
                Err(error) => panic!("{error}"),
            }
        }
    };
    let wedged = |listener: &UnixListener| {
        let stream = accept(listener);
        let request: Invocation = receive(&stream, TIMEOUT).unwrap();
        assert_eq!(request.method, "abandon_input");
        // Hold the connection until the proxy gives up on the answer.
        let _ = stream.set_read_timeout(Some(TIMEOUT * 2));
        let _ = std::io::Read::read(&mut &stream, &mut [0; 1]);
    };
    settle_now(&actor);
    thread::scope(|scope| {
        let helper = scope.spawn(|| wedged(&listener));
        actor.resolve_uncertain_input();
        helper.join().unwrap();
    });
    assert_eq!(
        state(&actor),
        (true, 0, false, true),
        "a timeout is uncounted"
    );
    let delay = |actor: &RemoteActor| {
        let uncertain = actor.0.uncertain_input.lock().unwrap();
        uncertain
            .as_ref()
            .unwrap()
            .retransmit
            .as_ref()
            .unwrap()
            .delay
    };
    assert_eq!(delay(&actor), TIMEOUT, "asked as often until overdue");
    // Past the limit, new input is refused at once.
    *actor
        .0
        .uncertain_input
        .lock()
        .unwrap()
        .as_mut()
        .unwrap()
        .settling_since
        .as_mut()
        .unwrap() -= SETTLE_LIMIT;
    settle_now(&actor);
    thread::scope(|scope| {
        let helper = scope.spawn(|| wedged(&listener));
        actor.resolve_uncertain_input();
        helper.join().unwrap();
    });
    assert_eq!(state(&actor), (true, 0, true, true), "refused, still asked");
    assert!(delay(&actor) > TIMEOUT, "asked less often once overdue");
    // Refused at once: waiting on the fence would end in UNSETTLED_INPUT.
    assert_eq!(
        actor.enqueue(None, Command::Refresh).unwrap_err(),
        UNSETTLEABLE_INPUT
    );
    // A helper that returns still settles it, which lifts the fence.
    settle_now(&actor);
    let settled = InputReceipt {
        identity: expected.clone(),
        state: InputState::Acknowledged(Err(UNCONFIRMED_INPUT.into())),
    };
    thread::scope(|scope| {
        let helper = scope.spawn(|| {
            let stream = accept(&listener);
            let request: Invocation = receive(&stream, TIMEOUT).unwrap();
            assert_eq!(request.method, "abandon_input");
            send(
                &stream,
                &Ok::<Value, String>(serde_json::to_value(&settled).unwrap()),
                TIMEOUT,
            )
            .unwrap();
        });
        actor.resolve_uncertain_input();
        helper.join().unwrap();
    });
    assert!(actor.0.uncertain_input.lock().unwrap().is_none());
    assert_eq!(
        unknown.try_recv(),
        Ok(Err(Rejection::Refused(UNCONFIRMED_INPUT.into())))
    );
}
/// Pauses the first matching helper request until the test releases it.
struct MethodHold {
    method: &'static str,
    arrived: std::sync::mpsc::Sender<()>,
    release: std::sync::mpsc::Receiver<()>,
}
/// A proxy attached to the real helper request handling, served one
/// request at a time as the helper's serve loop runs them.
struct ServedHelper {
    actor: RemoteActor,
    fixture: Arc<Mutex<Fixture>>,
    requests: Arc<Mutex<Vec<(String, Value)>>>,
    /// A method the helper predates.
    lacks: Arc<Mutex<Option<&'static str>>>,
    stop: Arc<AtomicBool>,
    helper: Option<thread::JoinHandle<()>>,
}
impl ServedHelper {
    fn new(prepare: impl FnOnce(&mut Server)) -> Self {
        Self::with_hold(None, prepare)
    }
    fn with_hold(mut hold: Option<MethodHold>, prepare: impl FnOnce(&mut Server)) -> Self {
        let mut fixture = resident_fixture();
        prepare(&mut fixture.server);
        fixture.server.listener.set_nonblocking(true).unwrap();
        let attached = fixture.server.attached().unwrap();
        let proof = fixture.server.proof.clone();
        let socket = fixture.server.socket.clone();
        let fixture = Arc::new(Mutex::new(fixture));
        let requests = Arc::new(Mutex::new(Vec::<(String, Value)>::new()));
        let lacks = Arc::new(Mutex::new(None));
        let stop = Arc::new(AtomicBool::new(false));
        let helper = {
            let (fixture, requests, stop) = (fixture.clone(), requests.clone(), stop.clone());
            let lacks = lacks.clone();
            thread::spawn(move || {
                while !stop.load(Ordering::Acquire) {
                    let mut guard = fixture.lock().unwrap();
                    guard.server.finish_inputs();
                    let control = match crate::descriptor::accept(&guard.server.listener) {
                        Ok((control, _)) => control,
                        Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                            drop(guard);
                            thread::sleep(Duration::from_millis(5));
                            continue;
                        }
                        Err(error) => panic!("{error}"),
                    };
                    let request: Invocation = receive(&control, TIMEOUT).unwrap();
                    requests
                        .lock()
                        .unwrap()
                        .push((request.method.clone(), request.args.clone()));
                    if let Some(held) = hold.take_if(|held| request.method == held.method) {
                        drop(guard);
                        let _ = held.arrived.send(());
                        let _ = held.release.recv();
                        guard = fixture.lock().unwrap();
                    }
                    // This deliberately models a pre-readiness protocol-2 helper.
                    let response = if request.method == "watch"
                        || *lacks.lock().unwrap() == Some(request.method.as_str())
                    {
                        Err(UNKNOWN_METHOD.into())
                    } else if request.method == "own_window_binary" {
                        let window = guard.server.binary_own_window(request);
                        let _ = deadline_io::send_binary_until(
                            &control,
                            &window,
                            Instant::now() + TIMEOUT,
                        );
                        continue;
                    } else if request.method == "presentation_binary" {
                        let window = guard.server.binary_presentation(request);
                        let _ = deadline_io::send_binary_until(
                            &control,
                            &window,
                            Instant::now() + TIMEOUT,
                        );
                        continue;
                    } else {
                        guard.server.invoke(request)
                    };
                    let _ = send(&control, &response, TIMEOUT);
                }
            })
        };
        let actor = RemoteActor::from_attached_at(attached, proof, None, socket, |_| {}).unwrap();
        Self {
            actor,
            fixture,
            requests,
            lacks,
            stop,
            helper: Some(helper),
        }
    }
    /// The arguments of the first `input` request for `sequence`.
    fn input_request(&self, sequence: u64) -> Value {
        self.requests
            .lock()
            .unwrap()
            .iter()
            .find(|(method, args)| method == "input" && args[0]["sequence"] == sequence)
            .map(|(_, args)| args.clone())
            .unwrap()
    }
    /// Deliver `args` to the helper again, as a late copy of its frame.
    fn invoke_input(&self, args: Value) -> Result<Value, String> {
        let mut fixture = self.fixture.lock().unwrap();
        let server = &mut fixture.server;
        server.invoke(Invocation {
            proof: server.proof.clone(),
            epoch: Some(server.epoch),
            method: "input".into(),
            args,
        })
    }
}
impl Drop for ServedHelper {
    fn drop(&mut self) {
        self.actor.0.stop.store(true, Ordering::Release);
        self.stop.store(true, Ordering::Release);
        self.actor.0.wake.notify();
        self.actor.notify_input_settled();
        if let Some(helper) = self.helper.take() {
            let _ = helper.join();
        }
    }
}
/// The daemon is told what the provider has yet to record beside the
/// conversation. One that predates it says nothing and one that joined a turn
/// under way says it can't tell, neither of which is the same as none.
#[test]
fn the_newest_messages_come_with_what_the_provider_has_yet_to_record() {
    use chat::UnreadPrompts::{Known, Lost, Unsaid};
    let read = |unread: chat::UnreadPrompts| {
        let answer = newest_answer(Snapshot {
            unread_prompts: unread,
            ..Snapshot::default()
        })
        .unwrap();
        (
            answer.get("unread_prompts").cloned(),
            read_newest(answer).unwrap().unread_prompts,
        )
    };
    assert_eq!(read(Unsaid), (None, Unsaid));
    assert_eq!(read(Lost), (Some(json!(null)), Lost));
    assert_eq!(
        read(Known(Vec::new())),
        (Some(json!([])), Known(Vec::new()))
    );
    let steer = chat::QueuedMessage::new("steer".into(), "don't push".into());
    assert_eq!(read(Known(vec![steer.clone()])).1, Known(vec![steer]));
    let mut other = newest_answer(Snapshot::default()).unwrap();
    other["unread_prompts"] = json!("reworded");
    assert_eq!(read_newest(other).unwrap().unread_prompts, Lost);
}
/// A helper with 300 messages, whose readers are shown the earliest.
fn helper_shown_elsewhere() -> ServedHelper {
    ServedHelper::new(|server| {
        let mut store = server.actor.0.store.lock().unwrap();
        for n in 0..300 {
            store
                .apply(chat::Event::Item(chat::Item {
                    id: format!("message-{n}"),
                    role: chat::Role::Assistant,
                    content: chat::ItemContent::Text {
                        text: format!("Message {n}"),
                        thinking: false,
                        phase: Default::default(),
                    },
                    started_at: None,
                    at: None,
                }))
                .unwrap();
        }
        store.seek(50).unwrap();
    })
}
/// A reader keeps a window of its own beside the one a helper's readers
/// share, in both encodings a helper answers in.
#[test]
fn a_helper_gives_one_reader_a_window_of_its_own() {
    use chat::own_window::{Ask, Scope};
    for binary in [true, false] {
        let served = helper_shown_elsewhere();
        if !binary {
            // As a helper of another protocol version answers.
            served.actor.0.own_window_codec.set(Some(false)).unwrap();
        }
        let held = served.actor.snapshot(None).unwrap();
        assert!(held.has_later);
        let chat = served.actor.0.source.id;
        let read = |ask: &Ask| {
            let (scope, response) = served.actor.own_window(ask).unwrap();
            let crate::terminal_ipc::ServerResponse::ChatSnapshot {
                snapshot: Some(snapshot),
                ..
            } = response.decode().unwrap()
            else {
                panic!("a window of one's own is whole");
            };
            (scope, snapshot)
        };
        let (scope, own) = read(&Ask {
            after: Some(held.generation),
            ..own_window(chat, 128)
        });
        assert!(matches!(scope, Scope::Own { full: false, .. }));
        assert_eq!(own.items.len(), 128);
        assert_eq!(own.items.last().unwrap().id, "message-299");
        let (_, own) = read(&own_window(chat, 256));
        assert_eq!(own.items[0].id, "message-44");
        assert_eq!(own.items.last().unwrap().id, "message-299");
        // One that leaves out the newest is not sent again as it was.
        let moved = Ask {
            before: Some("message-200".into()),
            ..own_window(chat, 128)
        };
        let (scope, own) = read(&moved);
        let Scope::Own { rows, .. } = scope else {
            panic!("a window of one's own");
        };
        let last = own.items.last().unwrap().id.clone();
        assert_eq!(last, "message-199");
        let (scope, kept) = read(&Ask {
            held: Some(chat::own_window::Held { last, rows }),
            ..moved
        });
        assert_eq!(scope, Scope::Kept);
        assert_eq!(kept.generation, own.generation);
        assert!(kept.items.is_empty());
        assert!(kept.text_copy_sources.conversation.is_empty());
        assert_eq!(
            served.actor.snapshot(None).unwrap().items,
            held.items,
            "the readers' window stays where it is"
        );
        let methods: Vec<_> = served
            .requests
            .lock()
            .unwrap()
            .iter()
            .map(|(method, _)| method.clone())
            .filter(|method| method.starts_with("own_window"))
            .collect();
        assert_eq!(
            methods,
            if binary {
                [vec!["own_window_codec"], vec!["own_window_binary"; 4]].concat()
            } else {
                vec!["own_window"; 4]
            }
        );
    }
}
/// A helper that predates a reader's own window gives the shared one, and
/// says it is that, wherever it is.
#[test]
fn a_helper_without_own_windows_gives_the_one_its_readers_share() {
    let served = helper_shown_elsewhere();
    *served.lacks.lock().unwrap() = Some("own_window_codec");
    let held = served.actor.snapshot(None).unwrap();
    let ask = own_window(served.actor.0.source.id, 256);
    for _ in 0..2 {
        let (scope, response) = served.actor.own_window(&ask).unwrap();
        assert_eq!(scope, chat::own_window::Scope::SharedOnly);
        let crate::terminal_ipc::ServerResponse::ChatSnapshot {
            snapshot: Some(shown),
            ..
        } = response.decode().unwrap()
        else {
            panic!("the shared window");
        };
        assert_eq!(shown.items, held.items);
    }
    let asked = served
        .requests
        .lock()
        .unwrap()
        .iter()
        .filter(|(method, _)| method == "own_window_codec")
        .count();
    assert_eq!(asked, 1, "a helper is asked what it has once");
}
#[test]
fn the_newest_messages_are_read_from_a_helper_whose_window_is_elsewhere() {
    let served = helper_shown_elsewhere();
    let shown = || {
        let window = served.actor.snapshot(None).unwrap();
        assert!(window.has_later);
        window
            .items
            .iter()
            .map(|item| item.id.clone())
            .collect::<Vec<_>>()
    };
    let held = shown();
    let newest = served.actor.newest().unwrap();
    assert_eq!(newest.items.last().unwrap().id, "message-299");
    assert!(!newest.has_later);
    assert_eq!(shown(), held, "the readers' window stays where it is");

    // A helper that predates the read can give only the window its readers
    // share. That is the newest messages once they are back at the end.
    *served.lacks.lock().unwrap() = Some("newest");
    let failure = served.actor.newest().unwrap_err();
    assert!(!failure.transient, "{failure:?}");
    served
        .fixture
        .lock()
        .unwrap()
        .server
        .actor
        .0
        .store
        .lock()
        .unwrap()
        .latest();
    let newest = served.actor.newest().unwrap();
    assert_eq!(newest.items.last().unwrap().id, "message-299");
}
/// What a helper leaves holds the newest messages beside the window its
/// readers share, which keeps its place.
#[test]
fn the_newest_messages_are_read_after_the_helper_ended_with_its_window_elsewhere() {
    for published in [true, false] {
        let served = helper_shown_elsewhere();
        let (last, newest) = {
            let fixture = served.fixture.lock().unwrap();
            fixture.server.actor.close().unwrap();
            fixture.server.final_windows().unwrap()
        };
        assert!(last.has_later);
        let left = last.items.clone();
        assert!(newest.is_some());
        // As it leaves the helper; an older one leaves no such field.
        let newest = serde_json::from_value(json!(newest.filter(|_| published))).unwrap();
        served.actor.publish_closed_inner(last, newest, None);
        // Nothing waits for a helper on its way out: both reads are answered
        // here, whichever it left.
        let asked = || {
            let requests = served.requests.lock().unwrap();
            requests
                .iter()
                .filter(|(method, _)| matches!(method.as_str(), "snapshot" | "newest"))
                .count()
        };
        let before = asked();
        assert_eq!(served.actor.snapshot(None).unwrap().items, left);
        let read = served.actor.newest();
        assert_eq!(asked(), before);
        if published {
            let read = read.unwrap();
            assert_eq!(read.items.last().unwrap().id, "message-299");
            assert_eq!(read.items.len(), 128);
            assert!(read.has_earlier && !read.has_later);
            assert_eq!(read.history.before, 172);
            assert!(read.exited);
        } else {
            assert!(!read.unwrap_err().transient);
        }
        // A reader of a window of its own is given them too, and told that
        // nothing more comes from the process that kept them.
        let ask = own_window(served.actor.0.source.id, 128);
        let (scope, response) = served.actor.own_window(&ask).unwrap();
        assert_eq!(scope, chat::own_window::Scope::Ended);
        let crate::terminal_ipc::ServerResponse::ChatSnapshot {
            snapshot: Some(shown),
            ..
        } = response.decode().unwrap()
        else {
            panic!("what the conversation left is whole");
        };
        if published {
            assert_eq!(shown.items.last().unwrap().id, "message-299");
            assert!(!shown.has_later);
        } else {
            assert_eq!(shown.items, left);
            assert!(shown.has_later);
        }
    }
}
/// A phone that followed the conversation is shown its result, wherever a
/// window on the computer was or goes.
#[test]
fn a_reader_with_a_window_of_its_own_is_shown_the_end_of_an_ended_conversation() {
    use chat::own_window::Scope;
    let read = |served: &ServedHelper, ask: &chat::own_window::Ask| {
        let (scope, response) = served.actor.own_window(ask).unwrap();
        let crate::terminal_ipc::ServerResponse::ChatSnapshot {
            snapshot: Some(snapshot),
            ..
        } = response.decode().unwrap()
        else {
            panic!("the window is whole");
        };
        (scope, snapshot)
    };
    for published in [true, false] {
        let served = helper_shown_elsewhere();
        let (last, newest) = {
            let fixture = served.fixture.lock().unwrap();
            fixture.server.actor.close().unwrap();
            fixture.server.final_windows().unwrap()
        };
        let left = last.items.clone();
        served
            .actor
            .publish_closed_inner(last, newest.filter(|_| published), None);
        let mut ask = own_window(served.actor.0.source.id, 256);
        // It had gone back as far as one reply holds.
        ask.before = Some("message-172".into());
        let (scope, shown) = read(&served, &ask);
        assert_eq!(scope, Scope::Ended);
        if !published {
            assert_eq!(shown.items, left);
            continue;
        }
        assert_eq!(shown.items.last().unwrap().id, "message-299");
        assert!(shown.exited && shown.has_earlier && !shown.has_later);

        served.actor.submit(None, Command::Refresh).unwrap();
        served
            .actor
            .submit(None, Command::Seek { index: 50 })
            .unwrap();
        assert_eq!(served.actor.snapshot(None).unwrap().items, left);
        let (scope, moved) = read(&served, &ask);
        assert_eq!(scope, Scope::Ended);
        assert_eq!(moved.items, shown.items);
    }
}
/// At the end already, the window its readers share is published alone.
#[test]
fn a_helper_that_ended_at_the_newest_messages_publishes_them_once() {
    let served = helper_shown_elsewhere();
    let fixture = served.fixture.lock().unwrap();
    fixture.server.actor.0.store.lock().unwrap().latest();
    fixture.server.actor.close().unwrap();
    let (last, newest) = fixture.server.final_windows().unwrap();
    assert_eq!(last.items.last().unwrap().id, "message-299");
    assert!(newest.is_none());
}
#[test]
fn replacement_proxy_reclaims_an_orphaned_unknown_receipt() {
    let identity = InputIdentity {
        sequence: 1,
        id: uuid::Uuid::new_v4(),
        hash: [7; 32],
    };
    let served = ServedHelper::new(|server| {
        let mut journal = server.journal.lock().unwrap();
        journal.admit(&identity).unwrap();
        journal
            .finish(&identity, InputState::Unknown("no provider receipt".into()))
            .unwrap();
    });
    let actor = &served.actor;
    let deadline = Instant::now() + Duration::from_secs(5);
    while actor.0.recovering_inputs.load(Ordering::Acquire) {
        assert!(
            Instant::now() < deadline,
            "unknown receipt was never retired"
        );
        thread::sleep(Duration::from_millis(5));
    }
    assert_eq!(
        actor
            .call::<Option<InputReceipt>>("input_receipt", json!([identity]))
            .unwrap_err(),
        journal::RETIRED_RECEIPT
    );
    assert!(
        served
            .requests
            .lock()
            .unwrap()
            .iter()
            .all(|(method, _)| method != "input")
    );
    let next = actor.enqueue(None, Command::Refresh).unwrap();
    assert_eq!(next.recv_timeout(ACKNOWLEDGEMENT_WAIT).unwrap(), Ok(()));
    assert_eq!(served.input_request(2)[0]["sequence"], 2);
}
#[test]
fn blocking_stop_waits_for_adopted_input_recovery_while_non_blocking_refuses() {
    assert!(!RECONNECTING_INPUT.contains("Claude"));
    assert!(!RETIRING_INPUT.contains("Claude"));

    let orphaned = InputIdentity {
        sequence: 1,
        id: uuid::Uuid::new_v4(),
        hash: [5; 32],
    };
    let (arrived_tx, arrived_rx) = std::sync::mpsc::channel();
    let (release_tx, release_rx) = std::sync::mpsc::channel();
    let served = ServedHelper::with_hold(
        Some(MethodHold {
            method: "terminal_inputs",
            arrived: arrived_tx,
            release: release_rx,
        }),
        |server| {
            let mut journal = server.journal.lock().unwrap();
            journal.admit(&orphaned).unwrap();
            journal
                .finish(&orphaned, InputState::Acknowledged(Ok(())))
                .unwrap();
        },
    );
    // Must drop before `served` so panics unblock `MethodHold` before `ServedHelper::drop` joins.
    let release = release_tx;
    let actor = &served.actor;

    arrived_rx
        .recv_timeout(TIMEOUT)
        .expect("proxy did not start terminal input recovery");
    assert!(actor.0.recovering_inputs.load(Ordering::Acquire));

    // Non-blocking callers (`Duration::ZERO`) still refuse immediately.
    let refused = actor
        .enqueue_now(Command::Interrupt)
        .expect_err("non-blocking caller must refuse while recovering");
    assert_eq!(refused, RECONNECTING_INPUT);

    // Blocking Stop waits for the short final page to flush rather than
    // failing with `RECONNECTING_INPUT`, then reaches the helper cleanly.
    thread::scope(|scope| {
        let stop = scope.spawn(|| actor.submit(None, Command::Interrupt));
        thread::sleep(Duration::from_millis(25));
        let still_waiting = !stop.is_finished();
        release.send(()).unwrap();
        let outcome = stop.join().unwrap();
        assert!(
            still_waiting,
            "blocking Stop must wait for recovery instead of failing immediately"
        );
        assert_eq!(outcome, Ok(()));
    });

    assert!(!actor.0.recovering_inputs.load(Ordering::Acquire));
    assert_eq!(
        actor
            .call::<Option<InputReceipt>>("input_receipt", json!([orphaned]))
            .expect_err("orphaned receipt must already be retired"),
        journal::RETIRED_RECEIPT
    );
    assert_eq!(served.input_request(2)[0]["sequence"], 2);
    // Clearing after the short final page flushes avoids an extra empty poll
    // before the waiting input is admitted.
    let terminal_polls = served
        .requests
        .lock()
        .unwrap()
        .iter()
        .take_while(|(method, _)| method != "input")
        .filter(|(method, _)| method == "terminal_inputs")
        .count();
    assert_eq!(terminal_polls, 1);
}
#[test]
fn full_terminal_receipt_page_keeps_recovery_fence_until_empty_page() {
    let served = ServedHelper::new(|server| {
        let mut journal = server.journal.lock().unwrap();
        for sequence in 1..=journal::INPUT_RETIRE_BATCH as u64 {
            let identity = InputIdentity {
                sequence,
                id: uuid::Uuid::new_v4(),
                hash: [sequence as u8; 32],
            };
            journal.admit(&identity).unwrap();
            journal
                .finish(&identity, InputState::Acknowledged(Ok(())))
                .unwrap();
        }
    });
    let actor = &served.actor;
    let deadline = Instant::now() + Duration::from_secs(5);
    while actor.0.recovering_inputs.load(Ordering::Acquire) {
        assert!(
            Instant::now() < deadline,
            "full-page terminal receipts never finished retiring"
        );
        thread::sleep(Duration::from_millis(5));
    }
    let terminal_polls = served
        .requests
        .lock()
        .unwrap()
        .iter()
        .filter(|(method, _)| method == "terminal_inputs")
        .count();
    assert_eq!(
        terminal_polls, 2,
        "a full page of 64 receipts must confirm an empty page before lifting recovery"
    );
    assert!(
        actor
            .call::<Vec<InputReceipt>>("terminal_inputs", Value::Null)
            .unwrap()
            .is_empty()
    );
    assert_eq!(actor.submit(None, Command::Interrupt), Ok(()));
    assert_eq!(
        served.input_request(journal::INPUT_RETIRE_BATCH as u64 + 1)[0]["sequence"],
        journal::INPUT_RETIRE_BATCH as u64 + 1
    );
}
#[test]
fn retiring_inputs_pressure_waits_for_flush_and_refuses_non_blocking_or_expired() {
    let (arrived_tx, arrived_rx) = std::sync::mpsc::channel();
    let (release_tx, release_rx) = std::sync::mpsc::channel();
    let served = ServedHelper::with_hold(
        Some(MethodHold {
            method: "retire_acknowledged_inputs",
            arrived: arrived_tx,
            release: release_rx,
        }),
        |server| {
            let seed = InputIdentity {
                sequence: 1,
                id: uuid::Uuid::new_v4(),
                hash: [1; 32],
            };
            let mut journal = server.journal.lock().unwrap();
            journal.admit(&seed).unwrap();
            journal
                .finish(&seed, InputState::Acknowledged(Ok(())))
                .unwrap();
            journal.retire_terminal_inputs(&[seed]).unwrap();
        },
    );
    // Must drop before `served` so panics unblock `MethodHold` before `ServedHelper::drop` joins.
    let release = release_tx;
    let actor = &served.actor;
    assert!(!actor.0.recovering_inputs.load(Ordering::Acquire));

    {
        let mut retiring = actor.0.retiring_inputs.lock().unwrap();
        for _ in 0..journal::MAX_INPUTS {
            retiring.push(InputIdentity {
                sequence: 1,
                id: uuid::Uuid::new_v4(),
                hash: [1; 32],
            });
        }
    }
    actor.0.wake.notify();
    arrived_rx
        .recv_timeout(TIMEOUT)
        .expect("proxy did not start flushing retiring inputs");

    // Non-blocking (`Duration::ZERO`) and expired waits both refuse with `RETIRING_INPUT`.
    assert_eq!(
        actor
            .enqueue_now(Command::Refresh)
            .expect_err("non-blocking caller must refuse when retiring queue is full"),
        RETIRING_INPUT
    );
    assert_eq!(
        actor
            .enqueue_payload_within(
                InputPayload::Command {
                    run: None,
                    command: Command::Refresh,
                    decline_only: false,
                    by_agent: false,
                },
                Duration::from_millis(20),
            )
            .expect_err("expired wait must refuse with RETIRING_INPUT"),
        RETIRING_INPUT
    );

    // A blocking caller waits for `flush_input_retirements` to free room and notify.
    thread::scope(|scope| {
        let submit = scope.spawn(|| actor.submit(None, Command::Refresh));
        thread::sleep(Duration::from_millis(25));
        let still_waiting = !submit.is_finished();
        release.send(()).unwrap();
        let outcome = submit.join().unwrap();
        assert!(
            still_waiting,
            "blocking caller must wait for retirement flush rather than failing immediately"
        );
        assert_eq!(outcome, Ok(()));
    });
    assert_eq!(served.input_request(2)[0]["sequence"], 2);
}
#[test]
fn input_recovery_and_retirement_waits_wake_promptly_on_stop_and_parting() {
    // Setting `stop` directly wakes a caller waiting on `recovering_inputs`
    // within one chunk rather than waiting for the full acknowledgement timeout.
    let actor = RemoteActor::fixture();
    actor.0.recovering_inputs.store(true, Ordering::Release);
    thread::scope(|scope| {
        let waiting = scope.spawn(|| actor.enqueue(None, Command::Interrupt));
        thread::sleep(Duration::from_millis(20));
        let still_waiting = !waiting.is_finished();
        let stopped = Instant::now();
        actor.0.stop.store(true, Ordering::Release);
        let err = waiting
            .join()
            .unwrap()
            .expect_err("stopping proxy must abort recovery wait");
        assert!(still_waiting);
        assert_eq!(err, UNAVAILABLE_INPUT);
        assert!(stopped.elapsed() < ACKNOWLEDGEMENT_WAIT / 2);
    });

    // Daemon handover (`stop_waiting_for_input`) wakes recovery, retirement,
    // and unsettled-input waits promptly with clean refusal errors.
    let actor = RemoteActor::fixture();
    actor.0.recovering_inputs.store(true, Ordering::Release);
    thread::scope(|scope| {
        let waiting = scope.spawn(|| actor.enqueue(None, Command::Interrupt));
        thread::sleep(Duration::from_millis(20));
        let still_waiting = !waiting.is_finished();
        let parted = Instant::now();
        actor.stop_waiting_for_input();
        let err = waiting
            .join()
            .unwrap()
            .expect_err("parting must end recovery wait with clean refusal");
        assert!(still_waiting);
        assert_eq!(err, RECONNECTING_INPUT);
        assert!(parted.elapsed() < ACKNOWLEDGEMENT_WAIT / 2);
    });

    let actor = RemoteActor::fixture();
    {
        let mut retiring = actor.0.retiring_inputs.lock().unwrap();
        for sequence in 1..=journal::MAX_INPUTS as u64 {
            retiring.push(InputIdentity {
                sequence,
                id: uuid::Uuid::new_v4(),
                hash: [0; 32],
            });
        }
    }
    thread::scope(|scope| {
        let waiting = scope.spawn(|| actor.enqueue(None, Command::Interrupt));
        thread::sleep(Duration::from_millis(20));
        let still_waiting = !waiting.is_finished();
        let parted = Instant::now();
        actor.stop_waiting_for_input();
        let err = waiting
            .join()
            .unwrap()
            .expect_err("parting must end retirement wait with clean refusal");
        assert!(still_waiting);
        assert_eq!(err, RETIRING_INPUT);
        assert!(parted.elapsed() < ACKNOWLEDGEMENT_WAIT / 2);
    });

    let actor = RemoteActor::fixture();
    let _first = actor.enqueue(None, Command::Refresh).unwrap();
    thread::scope(|scope| {
        let waiting = scope.spawn(|| actor.enqueue(None, Command::Interrupt));
        thread::sleep(Duration::from_millis(20));
        let still_waiting = !waiting.is_finished();
        let parted = Instant::now();
        actor.stop_waiting_for_input();
        let err = waiting
            .join()
            .unwrap()
            .expect_err("parting must end unsettled-input wait with clean refusal");
        assert!(still_waiting);
        assert_eq!(err, UNSETTLED_INPUT);
        assert!(parted.elapsed() < ACKNOWLEDGEMENT_WAIT / 2);
    });
}
/// #2242: an input the helper refused without a receipt fenced every
/// later input of the conversation for good.
#[test]
fn refused_input_is_settled_and_the_next_input_is_admitted() {
    // The helper refuses input before installation, without a receipt.
    let served = ServedHelper::new(|server| server.installed = false);
    let (actor, fixture) = (&served.actor, &served.fixture);
    let installed = |installed| fixture.lock().unwrap().server.installed = installed;
    // A refusal that ends while its caller waits is still delivered.
    let model = Command::SetModel {
        model: "haiku".into(),
        reasoning: None,
    };
    let delivered = actor.enqueue(None, model).unwrap();
    thread::sleep(RETRANSMIT_DELAY * 3);
    installed(true);
    assert_eq!(
        delivered.recv_timeout(ACKNOWLEDGEMENT_WAIT).unwrap(),
        Ok(())
    );
    // A refusal that lasts until its caller stops waiting is settled: the
    // caller hears it, rather than an unknown outcome, and the
    // conversation takes the next input.
    installed(false);
    let refused = actor.enqueue(None, Command::Refresh).unwrap();
    actor
        .0
        .uncertain_input
        .lock()
        .unwrap()
        .as_mut()
        .expect("the refused input is fenced")
        .acknowledgement_deadline = Instant::now();
    match refused.recv_timeout(Duration::from_secs(3)) {
        Ok(Err(Rejection::Refused(reason))) => assert_eq!(
            reason, UNCONFIRMED_INPUT,
            "the helper's own reason stays in the logs"
        ),
        outcome => panic!("the refused input was never settled: {outcome:?}"),
    }
    assert!(actor.0.uncertain_input.lock().unwrap().is_none());
    installed(true);
    let next = actor.enqueue(None, Command::Refresh).unwrap();
    assert_eq!(next.recv_timeout(ACKNOWLEDGEMENT_WAIT).unwrap(), Ok(()));
    // A late copy of the refused frame never runs: it is answered with
    // the refusal or, once the proxy retired that, refused as retired.
    match served
        .invoke_input(served.input_request(2))
        .map(serde_json::from_value::<InputReceipt>)
    {
        Ok(Ok(InputReceipt {
            state: InputState::Acknowledged(Err(_)),
            ..
        })) => {}
        Err(refusal) if refusal.contains("never replay") => {}
        late => panic!("a late copy of a refused input was admitted: {late:?}"),
    }
    assert!(fixture.lock().unwrap().server.pending.is_empty());
}
/// A refusal that waiting cannot change is reported at once with its own
/// next step, rather than retransmitted until the caller gives up and
/// reported as a delay.
#[test]
fn a_refusal_that_cannot_clear_is_reported_at_once() {
    type Toggle = fn(&mut Server, bool);
    let stopping: Toggle = |server, on| server.session_stopping = on;
    let preserved: Toggle = |server, on| server.attachment_preserved = on;
    for (toggle, expected) in [(stopping, CLOSING_INPUT), (preserved, HANDOVER_INPUT)] {
        let served = ServedHelper::new(|server| toggle(server, true));
        let actor = &served.actor;
        let started = Instant::now();
        let refused = actor.enqueue(None, Command::Refresh).unwrap();
        assert_eq!(
            refused.recv_timeout(ACKNOWLEDGEMENT_WAIT),
            Ok(Err(Rejection::Refused(expected.into())))
        );
        // Well before the caller's wait would end with retransmission.
        assert!(
            started.elapsed() < ACKNOWLEDGEMENT_WAIT / 2,
            "reported at once"
        );
        assert!(
            actor.0.uncertain_input.lock().unwrap().is_none(),
            "the refusal lifts the fence"
        );
        // The refusal is the input's outcome: a late copy of its frame
        // returns it even after the refusal's cause has cleared. Once the
        // caller has heard it, the proxy retires that receipt on its own
        // worker, and from then on a late copy is refused as retired.
        toggle(&mut served.fixture.lock().unwrap().server, false);
        match served.invoke_input(served.input_request(1)) {
            Ok(late) => assert_eq!(
                serde_json::from_value::<InputReceipt>(late).unwrap().state,
                InputState::Acknowledged(Err(expected.into()))
            ),
            Err(refusal) => assert!(refusal.contains("never replay"), "{refusal}"),
        }
        // The next input is admitted.
        let next = actor.enqueue(None, Command::Refresh).unwrap();
        assert_eq!(next.recv_timeout(ACKNOWLEDGEMENT_WAIT).unwrap(), Ok(()));
        assert!(served.fixture.lock().unwrap().server.pending.is_empty());
    }
}
/// A damaged frame, a request this helper's protocol does not describe,
/// and input after a continuity loss are each refused for good, without
/// running, with their own outcome.
#[test]
fn inputs_that_can_never_run_are_refused_as_their_outcome() {
    let served = ServedHelper::new(|_| {});
    let actor = &served.actor;
    let delivered = actor.enqueue(None, Command::Refresh).unwrap();
    assert_eq!(
        delivered.recv_timeout(ACKNOWLEDGEMENT_WAIT).unwrap(),
        Ok(())
    );
    let refused = |sequence: u64, payload: Value, hash: Option<[u8; 32]>| {
        let mut args = served.input_request(1);
        let hash = hash.unwrap_or_else(|| payload_digest(&serde_json::to_vec(&payload).unwrap()));
        args[0]["sequence"] = json!(sequence);
        args[0]["id"] = json!(uuid::Uuid::new_v4());
        args[0]["hash"] = json!(hash);
        args[1] = payload;
        serde_json::from_value::<InputReceipt>(served.invoke_input(args).unwrap())
            .unwrap()
            .state
    };
    let original: InputIdentity =
        serde_json::from_value(served.input_request(1)[0].clone()).unwrap();
    assert_eq!(
        refused(
            2,
            json!({"IdlePrompt": {"text": "altered"}}),
            Some(original.hash)
        ),
        InputState::Acknowledged(Err(DAMAGED_INPUT.into()))
    );
    assert_eq!(
        refused(3, json!({"FromANewerProtocol": {}}), None),
        InputState::Acknowledged(Err(UNSUPPORTED_INPUT.into()))
    );
    assert!(served.fixture.lock().unwrap().server.pending.is_empty());
    // After a continuity loss the proxy's caller hears it at once.
    served
        .fixture
        .lock()
        .unwrap()
        .server
        .journal
        .lock()
        .unwrap()
        .record_loss("fixture loss")
        .unwrap();
    *actor.0.input_sequence.lock().unwrap() = 4;
    let started = Instant::now();
    let lost = actor.enqueue(None, Command::Refresh).unwrap();
    assert_eq!(
        lost.recv_timeout(ACKNOWLEDGEMENT_WAIT),
        Ok(Err(Rejection::Refused(DISCONTINUOUS_INPUT.into())))
    );
    assert!(
        started.elapsed() < ACKNOWLEDGEMENT_WAIT / 2,
        "reported at once"
    );
    assert!(served.fixture.lock().unwrap().server.pending.is_empty());
}
#[test]
fn a_new_input_waits_for_an_unconfirmed_one_to_settle() {
    let actor = RemoteActor::fixture();
    let _first = actor.enqueue(None, Command::Refresh).unwrap();
    let first = actor.pending_inputs().pop().unwrap();
    thread::scope(|scope| {
        let next = scope.spawn(|| actor.enqueue(None, Command::Interrupt));
        // The second caller waits rather than being refused.
        thread::sleep(RETRANSMIT_DELAY * 2);
        assert!(!next.is_finished());
        assert_eq!(actor.pending_inputs(), vec![first.clone()]);
        actor.apply_receipts(&[InputReceipt {
            identity: first.clone(),
            state: InputState::Accepted,
        }]);
        next.join().unwrap().unwrap();
    });
    let pending = actor.pending_inputs();
    assert_eq!(pending.len(), 2);
    assert_eq!(pending[1].sequence, 2);
}
#[test]
fn lost_input_reply_keeps_the_original_envelope_and_fences_new_input() {
    let actor = RemoteActor::fixture();
    let response = actor.enqueue(None, Command::Interrupt).unwrap();
    let identity = actor.pending_inputs().pop().unwrap();
    assert_eq!(identity.sequence, 1);
    assert!(actor.enqueue_now(Command::Interrupt).is_err());
    assert_eq!(actor.pending_inputs(), vec![identity.clone()]);
    let directory = tempfile::tempdir_in("/var/tmp").unwrap();
    let mut journal = Journal::open(directory.path()).unwrap();
    let receipt = journal.admit(&identity).unwrap();
    assert_eq!(journal.admit(&identity).unwrap().identity, identity);
    actor.apply_receipts(&[receipt]);
    assert!(actor.0.uncertain_input.lock().unwrap().is_none());
    journal
        .finish(&identity, InputState::Acknowledged(Ok(())))
        .unwrap();
    actor.apply_receipts(&[journal.input(&identity).unwrap().unwrap()]);
    assert_eq!(response.try_recv(), Ok(Ok(())));
    assert!(actor.pending_inputs().is_empty());
    assert_eq!(*actor.0.input_sequence.lock().unwrap(), 2);
}
#[cfg(target_os = "linux")] // Beneath a private subreaper, which only Linux has.
#[test]
fn adopted_real_helper_reclaims_prior_acknowledgements_before_more_than_capacity_commands() {
    if crate::retained_fixture::run_isolated() {
        return;
    }
    const CHILD: &str = "CAGENTS_ACTOR_RECEIPT_RETIREMENT_TEST";
    if std::env::var_os(CHILD).is_none() {
        let root = tempfile::tempdir_in("/var/tmp").unwrap();
        let test = thread::current()
            .name()
            .expect("test harness name")
            .to_owned();
        let output = std::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", &test, "--nocapture"])
            .env(CHILD, "1")
            .env("XDG_RUNTIME_DIR", root.path())
            .env("XDG_DATA_HOME", root.path().join("data"))
            .env("XDG_CONFIG_HOME", root.path().join("config"))
            .env("XDG_CACHE_HOME", root.path().join("cache"))
            .env("HOME", root.path().join("home"))
            .env("CAGENTS_LOCAL_DEBUG", "0")
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "stdout={} stderr={}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        return;
    }
    // Each wait below is for a real event; under load the helper's RPCs
    // and journal writes can take seconds, so the bound only turns a
    // wedged actor into a failure instead of a hung test.
    const HANG_GUARD: Duration = Duration::from_secs(120);
    let root = tempfile::tempdir_in("/var/tmp").unwrap();
    std::fs::create_dir(root.path().join("claude")).unwrap();
    let mut source = fixture_source();
    source.launch.provider = crate::agent::Provider::Claude;
    source.launch.session_id = None;
    source.launch.recipe = crate::model::LaunchRecipe {
        program: "/bin/sh".into(),
        arguments: Vec::new(),
        working_directory: root.path().into(),
        environment: BTreeMap::from([
            ("HOME".into(), root.path().to_string_lossy().into_owned()),
            (
                "CLAUDE_CONFIG_DIR".into(),
                root.path().join("claude").to_string_lossy().into_owned(),
            ),
        ]),
        unset_environment: Default::default(),
    };
    source.owned_codex_listener = None;
    source.terminal = None;
    source.native_continuity = chat::NativeContinuity::ReconnectOnly;
    source.proof.as_mut().unwrap().boot_id = crate::daemon::read_boot_id().unwrap();
    let paths = crate::daemon::RuntimePaths::discover().unwrap();
    let _lease = crate::daemon::HostLease::acquire(&paths, source.proof.as_ref().unwrap()).unwrap();
    let script = r#"while IFS= read -r frame; do
  case "$frame" in
    *'"type":"control_request"'*)
      id=${frame#*'"request_id":"'}; id=${id%%'"'*}
      printf '{"type":"control_response","response":{"subtype":"success","request_id":"%s","response":{}}}\n' "$id"
      ;;
    *'"type":"user"'*) printf 'unexpected prompt\n' >> prompts ;;
  esac
done"#;
    let (_, adapter) = chat::protocol::create(&source.launch).unwrap();
    let prepared = chat::protocol::Prepared::of(&source.launch, adapter.as_ref()).unwrap();
    let mut spec = ProcessSpec::from(&source.launch.recipe);
    spec.arguments = vec!["-c".into(), script.into()];
    let actor = RemoteActor::spawn(
        spec,
        source.clone(),
        prepared,
        BTreeMap::new(),
        Vec::new(),
        |_| {},
    )
    .unwrap();
    struct Owner(RemoteActor);
    impl Drop for Owner {
        fn drop(&mut self) {
            let _ = self.0.close();
            let _ = self.0.finish_close();
        }
    }
    let owner = Owner(actor);
    let actor = &owner.0;
    actor.commit_installation().unwrap();
    let deadline = Instant::now() + HANG_GUARD;
    while !actor.state().ready {
        assert!(Instant::now() < deadline);
        thread::sleep(Duration::from_millis(5));
    }
    // Suspend only this test's metadata pump before admitting a command.
    // Preserve itself fences new helper input, so manufacturing a command
    // after preserve would test a forbidden ordering rather than a lost ACK.
    actor.0.stop.store(true, Ordering::Release);
    // An idle pump waits for readiness without a timer. Wake this exact
    // observer before joining it, as production preservation does.
    actor.0.wake.notify();
    let pump = actor.0.worker.lock().unwrap().take();
    pump.expect("metadata pump").join().unwrap();
    let identity = InputIdentity {
        sequence: 1,
        id: uuid::Uuid::new_v4(),
        hash: payload_digest(
            &serde_json::to_vec(
                &serde_json::to_value(InputPayload::Command {
                    run: None,
                    command: Command::Refresh,
                    decline_only: false,
                    by_agent: false,
                })
                .unwrap(),
            )
            .unwrap(),
        ),
    };
    let payload = serde_json::to_value(InputPayload::Command {
        run: None,
        command: Command::Refresh,
        decline_only: false,
        by_agent: false,
    })
    .unwrap();
    let _: InputReceipt = actor.call("input", json!([identity, payload])).unwrap();
    let deadline = Instant::now() + HANG_GUARD;
    loop {
        let receipt: Option<InputReceipt> = actor.call("input_receipt", json!([identity])).unwrap();
        if receipt.is_some_and(|receipt| matches!(receipt.state, InputState::Acknowledged(_))) {
            break;
        }
        assert!(Instant::now() < deadline);
        thread::sleep(Duration::from_millis(5));
    }
    let orphaned: Vec<InputReceipt> = actor.call("acknowledged_inputs", Value::Null).unwrap();
    assert_eq!(orphaned.len(), 1);
    assert_eq!(orphaned[0].identity, identity);
    fixture_preserve_and_join(actor);
    let record = actor.identity().record;
    drop(_lease);
    let mut proof = source.proof.clone().unwrap();
    proof.host_incarnation = crate::model::HostIncarnation::new(uuid::Uuid::new_v4().to_string());
    let _replacement_lease = crate::daemon::HostLease::acquire(&paths, &proof).unwrap();
    // The private v1 helper contract is incompatible with this actor
    // generation. Refusal cannot adopt, restart, or dispose the owner.
    let mut legacy_record = record.clone();
    legacy_record
        .build
        .as_mut()
        .unwrap()
        .capabilities
        .retain(|capability| capability != CAPABILITY);
    legacy_record
        .build
        .as_mut()
        .unwrap()
        .capabilities
        .push("claude-actor-v1".into());
    assert!(!RemoteActor::is_record(&legacy_record));
    assert!(RemoteActor::adopt(&legacy_record, source.clone(), proof.clone(), |_| {}).is_err());
    assert!(record.root.is_current());
    let mut legacy_source = source.clone();
    legacy_source.native_continuity = chat::NativeContinuity::RetainedClaudeActor { protocol: 1 };
    assert!(RemoteActor::adopt(&record, legacy_source, proof.clone(), |_| {}).is_err());
    assert!(
        record.root.is_current(),
        "mixed-version refusal preserves the exact provider"
    );
    // A new daemon cannot silently rebind the retained provider's account
    // after the same pathname resolves to a different physical directory.
    let original_home = root.path().join("claude");
    let retained_home = root.path().join("retained-claude");
    std::fs::rename(&original_home, &retained_home).unwrap();
    std::fs::create_dir(&original_home).unwrap();
    let rejection = RemoteActor::adopt(&record, source.clone(), proof.clone(), |_| {})
        .err()
        .expect("replaced physical account home must refuse adoption");
    assert!(rejection.contains("replaced"));
    assert!(
        record.root.is_current(),
        "refusal preserves the original provider"
    );
    std::fs::remove_dir(&original_home).unwrap();
    std::fs::rename(&retained_home, &original_home).unwrap();
    let replacement = RemoteActor::adopt(&record, source.clone(), proof.clone(), |_| {}).unwrap();
    let replacement_owner = Owner(replacement);
    let actor = &replacement_owner.0;
    let deadline = Instant::now() + HANG_GUARD;
    while actor.0.recovering_inputs.load(Ordering::Acquire) {
        assert!(Instant::now() < deadline);
        thread::sleep(Duration::from_millis(5));
    }
    let reclaimed: Vec<InputReceipt> = actor.call("acknowledged_inputs", Value::Null).unwrap();
    assert!(reclaimed.is_empty());
    assert!(
        actor
            .call::<InputReceipt>("input", json!([identity, payload]))
            .is_err(),
        "a retired old-proxy command cannot execute again"
    );
    source.proof = Some(proof);
    source.native_continuity = actor.state().native_continuity.clone();
    actor
        .call::<()>(
            "update_source",
            json!([
                source,
                Option::<crate::model::LaunchRecipe>::None,
                Option::<crate::terminal::holder::Record>::None
            ]),
        )
        .unwrap();
    let mut total = 0usize;
    while total < journal::MAX_INPUTS + 33 {
        let count = 32.min(journal::MAX_INPUTS + 33 - total);
        let mut replies: Vec<crossbeam_channel::Receiver<_>> = Vec::new();
        while replies.len() < count {
            match actor.enqueue(None, Command::Refresh) {
                Ok(reply) => replies.push(reply),
                // A helper slower than this caller's whole wait leaves
                // the newest input unconfirmed. The metadata pump
                // settles it; then this command is admitted again.
                Err(error) if error == UNSETTLED_INPUT => {
                    let deadline = Instant::now() + HANG_GUARD;
                    while actor.0.uncertain_input.lock().unwrap().is_some() {
                        assert!(Instant::now() < deadline, "{error}");
                        thread::sleep(Duration::from_millis(10));
                    }
                }
                Err(error) => panic!("{error}"),
            }
        }
        for reply in replies {
            match reply.recv_timeout(HANG_GUARD).unwrap() {
                // Settled as never sent after its caller stopped waiting.
                Err(Rejection::Refused(reason)) if reason == UNCONFIRMED_INPUT => {}
                outcome => outcome.unwrap(),
            }
        }
        total += count;
    }
    let deadline = Instant::now() + HANG_GUARD;
    while !actor.0.retiring_inputs.lock().unwrap().is_empty() {
        assert!(Instant::now() < deadline);
        thread::sleep(Duration::from_millis(5));
    }
    assert!(actor.pending_inputs().is_empty());
    assert_eq!(*actor.0.input_sequence.lock().unwrap(), total as u64 + 2);
    assert!(
        !root.path().join("prompts").exists(),
        "receipt retirement must never enqueue a provider prompt"
    );
    actor.close().unwrap();
    actor.finish_close().unwrap();
}

#[test]
fn submitted_input_preserves_refusal_and_uncertain_completion_types() {
    use super::super::super::handle::RetainedInputOutcome;
    for outcome in [
        RetainedInputOutcome::Acknowledged(Err("explicit refusal".into())),
        RetainedInputOutcome::Unknown("provider effect is unknown".into()),
        RetainedInputOutcome::Unavailable,
        RetainedInputOutcome::Disconnected,
    ] {
        let refused = matches!(&outcome, RetainedInputOutcome::Acknowledged(Err(_)));
        let actor = RemoteActor::fixture();
        let submitter = actor.clone();
        let delivery = thread::spawn(move || submitter.submit(None, Command::Refresh));
        assert_eq!(actor.settle_input_fixture(outcome), 1);
        let result = delivery.join().unwrap();
        assert!(if refused {
            matches!(result, Err(Rejection::Refused(_)))
        } else {
            matches!(result, Err(Rejection::Unacknowledged(_)))
        });
        assert_eq!(*actor.0.input_sequence.lock().unwrap(), 2);
    }
}

#[test]
fn lost_retirement_reply_keeps_bounded_ack_metadata_and_never_resends_input() {
    let actor = RemoteActor::fixture();
    let response = actor.enqueue(None, Command::Refresh).unwrap();
    let identity = actor.pending_inputs().pop().unwrap();
    actor.apply_receipts(&[InputReceipt {
        identity: identity.clone(),
        state: InputState::Acknowledged(Ok(())),
    }]);
    assert_eq!(response.try_recv(), Ok(Ok(())));
    assert!(actor.pending_inputs().is_empty());
    assert_eq!(
        *actor.0.retiring_inputs.lock().unwrap(),
        vec![identity.clone()]
    );
    assert!(actor.flush_input_retirements().is_err());
    assert_eq!(
        *actor.0.retiring_inputs.lock().unwrap(),
        vec![identity.clone()]
    );
    assert!(
        actor.pending_inputs().is_empty(),
        "a failed metadata ACK never restores a provider envelope"
    );
    // Accepted input keeps its waiter until a terminal outcome arrives.
    let response = actor.enqueue(None, Command::Refresh).unwrap();
    let other = actor.pending_inputs().pop().unwrap();
    actor.apply_receipts(&[InputReceipt {
        identity: other.clone(),
        state: InputState::Accepted,
    }]);
    assert!(response.try_recv().is_err());
    assert_eq!(actor.pending_inputs(), vec![other.clone()]);
    actor.apply_receipts(&[InputReceipt {
        identity: other.clone(),
        state: InputState::Unknown("uncertain".into()),
    }]);
    assert_eq!(
        response.try_recv(),
        Ok(Err(Rejection::Unacknowledged("uncertain".into())))
    );
    assert_eq!(
        *actor.0.retiring_inputs.lock().unwrap(),
        vec![identity, other]
    );
    assert!(actor.pending_inputs().is_empty());
}

#[test]
fn unavailable_proxy_settles_pending_input_and_stops_reporting_healthy_metadata() {
    let actor = RemoteActor::fixture();
    let provider = actor.state().provider_process.clone().unwrap();
    assert!(actor.hosts_live_provider(&provider));
    let response = actor.enqueue(None, Command::Interrupt).unwrap();
    actor.publish_unavailable("Retained actor attachment was superseded");
    let state = actor.state();
    assert!(!state.ready);
    assert!(!state.idle);
    assert!(state.failure.is_some());
    assert_eq!(state.activity, crate::agent::ActivityState::Unknown);
    assert!(
        state.owns_work,
        "disconnection is not provider cleanup proof"
    );
    assert_eq!(state.provider_process.as_ref(), Some(&provider));
    assert!(!actor.hosts_live_provider(&provider));
    assert!(matches!(
        response.try_recv().unwrap(),
        Err(Rejection::Unacknowledged(error)) if error == STOPPED_INPUT
    ));
}

#[test]
fn a_provider_with_a_stale_holder_lifetime_is_not_hosted() {
    let mut actor = RemoteActor::fixture();
    let provider = actor.state().provider_process.clone().unwrap();
    let remote = Arc::get_mut(&mut actor.0).unwrap();
    remote.identity.record.holder.start += 1;
    assert!(actor.owns_work());
    assert!(!actor.hosts_live_provider(&provider));
}

#[test]
fn connection_loss_requires_death_or_positive_authority_loss_evidence() {
    assert!(terminal_endpoint_error("connection reset", false));
    assert!(terminal_endpoint_error(
        "Retained actor attachment was superseded; stale input and ACKs are refused",
        true
    ));
    for detail in [
        "daemon lease does not match its discovery proof",
        "daemon ownership is not held",
    ] {
        let error = authority_result::<(), _>(Err(std::io::Error::other(detail))).unwrap_err();
        assert!(error.contains(detail));
        assert!(terminal_endpoint_error(&error, true));
    }
    assert!(!terminal_endpoint_error(
        "Resource temporarily unavailable (os error 11)",
        true
    ));
    assert!(!terminal_endpoint_error("timed out", true));
    // A helper that can't read the lease for want of descriptors or memory
    // refuses the request, and has not lost its daemon. One that finds the
    // lease or its process gone has.
    let lease =
        |code| lease_result::<()>(Err(std::io::Error::from_raw_os_error(code).into())).unwrap_err();
    for shortage in [libc::EMFILE, libc::ENFILE, libc::ENOMEM, libc::ENOBUFS] {
        assert!(!terminal_endpoint_error(&lease(shortage), true));
    }
    for gone in [libc::ENOENT, libc::ESRCH, libc::EACCES] {
        assert!(terminal_endpoint_error(&lease(gone), true));
    }
    let not_held = std::io::Error::other("daemon ownership is not held");
    let error = lease_result::<()>(Err(not_held.into())).unwrap_err();
    assert!(terminal_endpoint_error(&error, true));
}

#[test]
fn a_helper_from_before_courier_steers_reads_every_courier_input_it_is_sent() {
    // Only a steer names the field, so a prompt or mailbox frame stays the
    // one an older helper reads.
    let prompt = InputPayload::IdlePrompt {
        text: "from a peer".into(),
        steer: false,
    };
    assert_eq!(
        serde_json::to_value(&prompt).unwrap(),
        json!({"IdlePrompt": {"text": "from a peer"}})
    );
    let mailbox = serde_json::to_value(InputPayload::Mailbox {
        run: None,
        text: "from a peer".into(),
        evidence: crate::agent_execution::mailbox::FrameEvidence {
            digest: [7; 32],
            lengths: vec![11],
        },
        steer: false,
    })
    .unwrap();
    assert!(mailbox["Mailbox"].get("steer").is_none(), "{mailbox}");
    // Who answers goes to the helper only when it is an agent, and a daemon
    // from before the mark sends none.
    let answered = |by_agent| {
        serde_json::to_value(InputPayload::Command {
            run: None,
            command: Command::Refresh,
            decline_only: false,
            by_agent,
        })
        .unwrap()
    };
    assert!(answered(false)["Command"].get("by_agent").is_none());
    assert_eq!(answered(true)["Command"]["by_agent"], true);
    assert!(matches!(
        serde_json::from_value(answered(false)).unwrap(),
        InputPayload::Command {
            by_agent: false,
            ..
        }
    ));
    let steered = serde_json::to_value(InputPayload::IdlePrompt {
        text: "from a peer".into(),
        steer: true,
    })
    .unwrap();
    assert!(matches!(
        serde_json::from_value(steered).unwrap(),
        InputPayload::IdlePrompt { steer: true, .. }
    ));

    // And a helper that predates either field is never asked to steer, nor
    // taken for one whose turns take messages.
    let mut resident = serde_json::to_value(RemoteActor::fixture().state().as_ref()).unwrap();
    for field in ["steers_courier", "takes_courier_steers"] {
        let known = resident.as_object_mut().unwrap().remove(field);
        assert!(known.is_some(), "{field}");
    }
    let older = serde_json::from_value::<Resident>(resident).unwrap();
    assert!(!older.steers_courier && !older.takes_courier_steers);
}

/// The helper sends how its provider reads each pending request, so a
/// retained conversation offers one-tap answers as a local one does; a
/// helper that predates sending them offers none.
#[test]
fn a_helpers_reading_of_its_requests_reaches_the_daemon() {
    let choice = |id: &str| chat::Choice {
        id: id.into(),
        label: id.into(),
        description: String::new(),
    };
    let request = chat::Request {
        kind: chat::RequestKind::Approval,
        id: "toolu_1".into(),
        title: "Claude: Bash".into(),
        description: "```sh\ncargo test\n```".into(),
        fields: Vec::new(),
        actions: vec![choice("allow"), choice("deny")],
        subject: None,
    };
    let reading = chat::RequestReading {
        line: Some(chat::ApprovalLine {
            tool: "Bash".into(),
            target: chat::ApprovalTarget::Command("cargo test".into()),
            whole: true,
        }),
        answers: std::collections::BTreeMap::from([
            ("allow".to_string(), chat::PlainAnswer::Allow),
            ("deny".to_string(), chat::PlainAnswer::Refuse),
        ]),
    };
    let mut resident = RemoteActor::fixture().state().as_ref().clone();
    resident.requests = vec![request.clone()];
    resident.request_readings =
        std::collections::BTreeMap::from([(request.id.clone(), reading.clone())]);
    resident.request_asked_at =
        std::collections::BTreeMap::from([(request.id.clone(), 1_700_000_000_000)]);
    let sent = serde_json::to_value(&resident).unwrap();
    assert_eq!(
        sent["request_asked_at"][&request.id],
        serde_json::json!(1_700_000_000_000_u64)
    );
    let received: Resident = serde_json::from_value(sent.clone()).unwrap();
    assert_eq!(received.request_readings.get("toolu_1"), Some(&reading));
    assert_eq!(
        received.request_asked_at.get("toolu_1"),
        Some(&1_700_000_000_000)
    );
    let summary = request
        .summary(None, received.request_readings.get("toolu_1"))
        .unwrap();
    assert_eq!(summary.quick.len(), 2);

    let mut old = sent;
    old.as_object_mut().unwrap().remove("request_readings");
    old.as_object_mut().unwrap().remove("request_asked_at");
    let received: Resident = serde_json::from_value(old).unwrap();
    assert!(received.request_readings.is_empty());
    assert!(received.request_asked_at.is_empty());

    // Empty request_asked_at is omitted from serialized JSON so older readers
    // never see a new field unless a request is actually stamped.
    let empty_resident = RemoteActor::fixture().state().as_ref().clone();
    let empty_json = serde_json::to_value(&empty_resident).unwrap();
    assert!(empty_json.get("request_asked_at").is_none());
}

/// A Muse helper from before allowing everything turned the sandbox off calls
/// that mode by the name that now means no sandbox. Every window and phone is
/// told what it is instead, and choosing it reaches the helper under its name.
#[test]
fn a_transcript_of_an_older_muse_helper_says_that_its_sandbox_is_on() {
    use crate::agent::muse::SANDBOXED_ALLOW_ALL;
    use crate::terminal_ipc::ServerResponse;
    let mut source = fixture_source();
    source.launch.provider = crate::agent::Provider::Muse;
    let (actor, helper) = scripted_helper::ScriptedHelper::start(
        &source,
        Err("the fixture has no account".into()),
        Arc::new(|_| {}),
    );
    let bypass = chat::ANTIGRAVITY_BYPASS;
    let shown = |own: bool| {
        let pending = helper.hold_next_presentation();
        let response = thread::scope(|scope| {
            let reading = scope.spawn(|| {
                if own {
                    actor
                        .own_window(&own_window(source.id, 256))
                        .map(|(_, response)| response)
                } else {
                    actor.presentation_wire(source.id, None)
                }
            });
            let mut snapshot = Snapshot {
                generation: 7,
                permission_mode: Some(bypass.into()),
                next_permission_mode: Some("auto".into()),
                ..Default::default()
            };
            snapshot.capabilities.permission_modes = vec!["auto".into(), bypass.into()];
            pending
                .recv_timeout(crate::test_timing::EVENTUALLY)
                .unwrap()
                .send(ServerResponse::ChatSnapshot {
                    chat_id: source.id,
                    snapshot: Some(snapshot),
                })
                .unwrap();
            let Ok(response) = reading.join().unwrap() else {
                panic!("the transcript was not read")
            };
            response.decode().unwrap()
        });
        let ServerResponse::ChatSnapshot {
            snapshot: Some(shown),
            ..
        } = response
        else {
            panic!("{response:?}")
        };
        assert_eq!(shown.next_permission_mode.as_deref(), Some("auto"));
        (
            shown.permission_mode.unwrap(),
            shown.capabilities.permission_modes,
        )
    };
    let sandboxed = (
        SANDBOXED_ALLOW_ALL.to_owned(),
        vec!["auto".to_owned(), SANDBOXED_ALLOW_ALL.to_owned()],
    );
    assert_eq!(shown(false), sandboxed);
    assert_eq!(shown(true), sandboxed);
    let Ok(InputPayload::Command { command, .. }) = actor.input(
        None,
        Command::SetPermissionMode {
            mode: SANDBOXED_ALLOW_ALL.into(),
        },
        false,
        false,
    ) else {
        panic!("the choice goes as a command")
    };
    assert_eq!(
        command,
        Command::SetPermissionMode {
            mode: bypass.into()
        }
    );

    // One that says how its sandbox is means what it says.
    helper.script.lock().unwrap().sandbox_lifted = Some(true);
    actor.refresh_state().unwrap();
    let lifted = (
        bypass.to_owned(),
        vec!["auto".to_owned(), bypass.to_owned()],
    );
    assert_eq!(shown(false), lifted);
    assert_eq!(shown(true), lifted);
}

/// A helper that shows its provider's own ids has them replaced before anyone
/// reads its requests, in its state and its transcript alike, and is told
/// its own id for an answer to the prompt that was read.
#[test]
fn an_answer_through_a_helper_that_shows_its_providers_ids_reaches_only_the_prompt_read() {
    let choice = |id: &str| chat::Choice {
        id: id.into(),
        label: id.into(),
        description: String::new(),
    };
    let asks = |description: &str| chat::Request {
        kind: chat::RequestKind::Approval,
        id: "0".into(),
        title: "Command approval".into(),
        description: description.into(),
        fields: Vec::new(),
        actions: vec![choice("accept"), choice("acceptForSession")],
        subject: None,
    };
    let readings = BTreeMap::from([(
        "0".to_owned(),
        chat::RequestReading {
            line: None,
            answers: BTreeMap::from([("accept".to_owned(), chat::PlainAnswer::Allow)]),
        },
    )]);
    let source = fixture_source();
    let (actor, helper) = scripted_helper::ScriptedHelper::start(
        &source,
        Err("the fixture has no account".into()),
        Arc::new(|_| {}),
    );
    let ask = |description: &str| {
        helper.script.lock().unwrap().unbound_requests =
            Some((vec![asks(description)], readings.clone()));
    };
    let answer = |request: &str, action: &str| Command::Answer {
        request_id: request.into(),
        action: action.into(),
        answers: Vec::new(),
    };
    let refusal = |command| actor.input(None, command, false, false).err();

    ask("ls");
    actor.refresh_state().unwrap();
    let state = actor.state();
    let [read] = state.requests.as_slice() else {
        panic!("{:?}", state.requests)
    };
    assert_ne!(read.id, "0");
    assert_eq!(read.description, "ls");
    assert!(state.request_readings.contains_key(&read.id));

    // Its transcript shows the prompt under the same id.
    let pending = helper.hold_next_presentation();
    let shown = thread::scope(|scope| {
        let reading = scope.spawn(|| actor.presentation_wire(source.id, None));
        pending
            .recv_timeout(crate::test_timing::EVENTUALLY)
            .unwrap()
            .send(crate::terminal_ipc::ServerResponse::ChatSnapshot {
                chat_id: source.id,
                snapshot: Some(Snapshot {
                    generation: 7,
                    requests: vec![asks("ls")],
                    ..Default::default()
                }),
            })
            .unwrap();
        let Ok(response) = reading.join().unwrap() else {
            panic!("the transcript was not read")
        };
        response.decode().unwrap()
    });
    let crate::terminal_ipc::ServerResponse::ChatSnapshot {
        snapshot: Some(shown),
        ..
    } = shown
    else {
        panic!("{shown:?}")
    };
    assert_eq!(shown.requests, state.requests);

    // The provider's own id answers nothing.
    assert_eq!(
        refusal(answer("0", "accept")).as_deref(),
        Some(chat::PROMPT_GONE)
    );
    // An answer the helper can compare with the prompt goes with all of it.
    let Ok(InputPayload::Pending(sent)) =
        actor.input(None, answer(&read.id, "accept"), false, false)
    else {
        panic!("a plain answer goes with the prompt it was read from")
    };
    assert_eq!(sent.expected, asks("ls"));
    assert_eq!(sent.answer, answer("0", "accept"));
    let Ok(InputPayload::Command {
        command,
        decline_only: false,
        ..
    }) = actor.input(None, answer(&read.id, "acceptForSession"), false, false)
    else {
        panic!("a lasting answer goes as a command")
    };
    assert_eq!(command, answer("0", "acceptForSession"));

    // An agent's answer goes to the same prompt, and one that lasts past it
    // goes nowhere.
    let Ok(InputPayload::Pending(sent)) =
        actor.input(None, answer(&read.id, "accept"), false, true)
    else {
        panic!("an agent's plain answer goes with the prompt it was read from")
    };
    assert_eq!(sent.expected, asks("ls"));
    assert_eq!(sent.answer, answer("0", "accept"));
    assert_eq!(
        actor
            .input(None, answer(&read.id, "acceptForSession"), false, true)
            .err()
            .as_deref(),
        Some(chat::REVIEW_LASTING)
    );
    assert!(matches!(
        actor.answer_by_agent(answer("0", "accept")),
        Err(Rejection::Refused(reason)) if reason == chat::PROMPT_GONE
    ));

    // Another prompt under the provider's id is not the one that was read.
    ask("rm -r build");
    for action in ["accept", "acceptForSession"] {
        assert_eq!(
            refusal(answer(&read.id, action)).as_deref(),
            Some(chat::PROMPT_GONE)
        );
    }
    assert!(matches!(
        actor.answer_pending(chat::PendingAnswer {
            answer: answer(&read.id, "accept"),
            expected: read.clone(),
            expires_at_ms: chat::now_ms().unwrap() + 60_000,
        }),
        Err(Rejection::Refused(reason)) if reason == chat::REVIEW_SUPERSEDED
    ));
    let now = actor.state();
    assert_eq!(now.requests[0].description, "rm -r build");
    assert_ne!(now.requests[0].id, read.id);

    // No agent answers one that can't be allowed for it alone.
    let mut lasts = asks("make");
    lasts.actions.remove(0);
    helper.script.lock().unwrap().unbound_requests = Some((vec![lasts], BTreeMap::new()));
    actor.refresh_state().unwrap();
    let shown = actor.state().requests[0].id.clone();
    let command = answer(&shown, "acceptForSession");
    assert_eq!(
        actor
            .input(None, command.clone(), false, true)
            .err()
            .as_deref(),
        Some(chat::REVIEW_LASTING)
    );
    // It may turn the request down, which the helper checks that this does.
    assert!(matches!(
        actor.input(None, command.clone(), true, false),
        Ok(InputPayload::Command {
            decline_only: true,
            by_agent: false,
            ..
        })
    ));
    assert_eq!(refusal(command), None);

    // Nor one that its provider marks for a person, even for it alone.
    let mut marked = asks("make install");
    marked.subject = Some(Box::new(chat::Subject {
        notes: vec![chat::subject::PERSON_DECIDES.into()],
        ..Default::default()
    }));
    helper.script.lock().unwrap().unbound_requests = Some((vec![marked], BTreeMap::new()));
    actor.refresh_state().unwrap();
    let shown = actor.state().requests[0].id.clone();
    assert_eq!(
        actor
            .input(None, answer(&shown, "accept"), false, true)
            .err()
            .as_deref(),
        Some(chat::PERSON_ONLY)
    );
}

/// A helper says that it makes its requests' ids only when it does, so what
/// one that predates that sends reads as the provider's own.
#[test]
fn a_helper_that_does_not_say_it_makes_its_request_ids_does_not() {
    let mut resident = RemoteActor::fixture().state().as_ref().clone();
    let mut sent = serde_json::to_value(&resident).unwrap();
    assert_eq!(sent["binds_requests"], json!(true));
    sent.as_object_mut().unwrap().remove("binds_requests");
    let received: Resident = serde_json::from_value(sent).unwrap();
    assert!(!received.binds_requests);
    resident.binds_requests = false;
    let sent = serde_json::to_value(&resident).unwrap();
    assert!(sent.get("binds_requests").is_none());
}

/// The daemon keeps an exited conversation's schedule, which a retained
/// helper shows when the reader stops some of it, and a helper that has
/// closed leaves to the attachment's last snapshot.
#[test]
fn an_exited_conversation_shows_the_schedule_the_daemon_keeps() {
    let schedule = chat::Schedule {
        wakeup: Some(chat::Wakeup {
            at: chat::now_ms().unwrap() + 600_000,
            reason: "watching CI".into(),
            prompt: "Check the build".into(),
            missed: false,
        }),
        paused: true,
        ..Default::default()
    };

    let mut fixture = resident_fixture();
    let server = &mut fixture.server;
    server
        .actor
        .0
        .state
        .lock()
        .unwrap()
        .capabilities
        .stops_schedule = true;
    let (proof, epoch) = (server.proof.clone(), server.epoch);
    let request = || Invocation {
        proof: proof.clone(),
        epoch: Some(epoch),
        method: "show_schedule".into(),
        args: json!([schedule]),
    };
    // A running conversation is shown its schedule by command.
    assert_eq!(server.invoke(request()).unwrap(), json!(false));
    server.actor.close().unwrap();
    assert!(server.actor.is_completed());
    assert_eq!(server.invoke(request()).unwrap(), json!(true));
    assert_eq!(server.actor.schedule_outline(), schedule.outline());

    // The proxy asks its helper while that runs...
    let root = tempfile::tempdir_in("/var/tmp").unwrap();
    let socket = root.path().join("schedule.sock");
    let listener = crate::descriptor::bind(&socket).unwrap();
    let mut actor = RemoteActor::fixture();
    Arc::get_mut(&mut actor.0).unwrap().socket = socket;
    assert!(!actor.show_settled_schedule(schedule.clone()));
    {
        let mut state = actor.0.state.lock().unwrap();
        let state = Arc::make_mut(&mut state);
        state.completed = true;
        state.stops_schedule = true;
    }
    let expected = schedule.clone();
    let epoch = actor.0.epoch;
    let peer = thread::spawn(move || {
        let (control, _) = crate::descriptor::accept(&listener).unwrap();
        let request: Invocation = receive(&control, TIMEOUT).unwrap();
        assert_eq!(request.method, "show_schedule");
        assert_eq!(request.epoch, Some(epoch));
        let (shown,): (chat::Schedule,) = serde_json::from_value(request.args).unwrap();
        assert_eq!(shown, expected);
        send(&control, &Ok::<Value, String>(json!(true)), TIMEOUT).unwrap();
    });
    assert!(actor.show_settled_schedule(schedule.clone()));
    peer.join().unwrap();

    // ...and shows it itself once the helper has closed.
    *actor.0.final_snapshot.lock().unwrap() = Some(Arc::new(Snapshot {
        exited: true,
        ..Default::default()
    }));
    assert!(actor.show_settled_schedule(schedule.clone()));
    let snapshot = actor.0.final_snapshot.lock().unwrap().clone().unwrap();
    assert_eq!(snapshot.schedule, schedule);
    assert_eq!(snapshot.generation, 1);
    assert_eq!(actor.state().schedule, schedule.outline());
    assert!(actor.show_settled_schedule(schedule));
}

#[test]
fn a_helper_makes_the_adapter_prepared_for_every_json_lines_provider_and_none_for_codex() {
    use crate::agent::Provider;
    use chat::protocol::{Prepared, create_prepared};

    let home = tempfile::tempdir().unwrap();
    let make_launch = |provider: Provider, program: &str| chat::Launch {
        provider,
        recipe: crate::model::LaunchRecipe {
            program: program.into(),
            arguments: Vec::new(),
            working_directory: "/var/tmp".into(),
            environment: BTreeMap::from([(
                "HOME".into(),
                home.path().to_string_lossy().into_owned(),
            )]),
            unset_environment: Default::default(),
        },
        session_id: None,
        draft_model: None,
    };
    let mut claude_identity = None;
    for (provider, program) in [
        (Provider::Claude, "claude"),
        (Provider::Omp, "/fixture/omp"),
        (Provider::Antigravity, "agy"),
        (Provider::Muse, "muse"),
    ] {
        assert!(supports_retained_json_lines(provider));
        let launch = make_launch(provider, program);
        let (spec, adapter) = chat::protocol::create_for_start(&launch).unwrap();
        let prepared = Prepared::of(&launch, adapter.as_ref()).unwrap();
        let (made, _) = create_prepared(prepared.clone()).unwrap();
        assert!(
            matches!(made.transport, TransportSpec::JsonLines),
            "expected JsonLines transport for {provider:?}"
        );
        assert_eq!(made.arguments, spec.arguments, "{provider:?}");
        // Only Oh My Pi's command line says all that was decided for it.
        let undecided = Prepared {
            claude: None,
            acp: None,
            ..prepared.clone()
        };
        assert_eq!(
            create_prepared(undecided).is_ok(),
            provider == Provider::Omp,
            "{provider:?}"
        );
        if provider == Provider::Claude {
            claude_identity = prepared.claude;
        }
    }

    // Codex uses the Unix WebSocket native holder and is rejected here.
    assert!(!supports_retained_json_lines(Provider::Codex));
    assert!(
        create_prepared(Prepared {
            launch: make_launch(Provider::Codex, "codex"),
            claude: None,
            acp: None,
        })
        .is_err()
    );

    // Startup::prepared_identity preserves legacy non-Option JSON shape for Some(..)
    // and round-trips None cleanly for non-Claude JsonLines providers.
    let mut claude_startup = Startup {
        protocol: PROTOCOL,
        source: fixture_source(),
        program: "/bin/cat".into(),
        arguments: Vec::new(),
        prepared_identity: claude_identity,
        launch: None,
        acp: None,
        environment: BTreeMap::new(),
        working_directory: "/var/tmp".into(),
        directory_fd: None,
        directory_identity: None,
        mailbox_recognition: None,
        mailbox_batches: 0,
        provider_directory_observed: false,
        recovery_environment: BTreeMap::new(),
        opening: Vec::new(),
    };
    let encoded_some = serde_json::to_value(&claude_startup).unwrap();
    assert!(encoded_some["prepared_identity"].is_object());
    assert!(encoded_some.get("opening").is_none());
    let decoded_some: Startup = serde_json::from_value(encoded_some).unwrap();
    assert!(decoded_some.prepared_identity.is_some());

    // An older daemon names no row to open with, and a named one arrives whole.
    assert!(decoded_some.opening.is_empty());
    let opening = chat::Item {
        id: "opening".into(),
        role: chat::Role::System,
        content: chat::ItemContent::Delivery {
            kind: chat::DeliveryKind::Notice,
            from: String::new(),
            sender: String::new(),
            summary: "Summary".into(),
            body: "Body".into(),
        },
        started_at: None,
        at: None,
    };
    claude_startup.opening = vec![opening.clone()];
    let encoded = serde_json::to_vec(&claude_startup).unwrap();
    let decoded: Startup = serde_json::from_slice(&encoded).unwrap();
    assert_eq!(decoded.opening, [opening]);

    claude_startup.source.launch.provider = Provider::Omp;
    claude_startup.prepared_identity = None;
    let encoded_none = serde_json::to_value(&claude_startup).unwrap();
    assert!(encoded_none["prepared_identity"].is_null());
    let decoded_none: Startup = serde_json::from_value(encoded_none).unwrap();
    assert!(decoded_none.prepared_identity.is_none());
}

#[test]
fn resident_background_stop_capabilities_default_true_for_legacy_helpers_and_round_trip() {
    let dir = tempfile::tempdir().unwrap();
    let actor = RemoteActor::fixture_at(dir.path().join("actor.sock"));
    let mut state = (*actor.state()).clone();
    assert!(state.stop_subagent);
    assert!(state.interrupt_stops_background);

    // Legacy protocol-2 Claude helpers omitted these fields; absent must default to true.
    let mut legacy = serde_json::to_value(&state).unwrap();
    let map = legacy.as_object_mut().unwrap();
    map.remove("stop_subagent");
    map.remove("interrupt_stops_background");
    let decoded_legacy: Resident = serde_json::from_value(legacy).unwrap();
    assert!(decoded_legacy.stop_subagent);
    assert!(decoded_legacy.interrupt_stops_background);

    // Non-Claude providers can report false and round-trip accurately.
    state.stop_subagent = false;
    state.interrupt_stops_background = false;
    let encoded = serde_json::to_value(&state).unwrap();
    let decoded: Resident = serde_json::from_value(encoded).unwrap();
    assert!(!decoded.stop_subagent);
    assert!(!decoded.interrupt_stops_background);
}

/// What a retained conversation left running reaches the daemon beside a
/// state that a daemon from before background work can read, since one can
/// adopt a newer helper.
#[test]
fn a_retained_helper_reports_what_was_left_running_in_states_older_daemons_read() {
    use crate::agent::{
        ActivityState,
        background::{Task, Tasks},
    };
    let fixture = resident_fixture();
    let resident = |change: &dyn Fn(&mut chat::Snapshot)| {
        change(&mut fixture.server.actor.0.state.lock().unwrap());
        let sent = serde_json::to_value(fixture.server.resident().unwrap()).unwrap();
        let read: Resident = serde_json::from_value(sent.clone()).unwrap();
        (sent, read)
    };
    let (sent, idle) = resident(&|state| state.busy = false);
    assert_eq!(idle.status(), (ActivityState::Idle, None));
    assert!(sent.get("background").is_none());

    let build = Tasks::new([Task::new(None, "cargo build", true)]);
    let (sent, finished) = resident(&|state| state.left_running = build.clone());
    assert_eq!(sent["activity"], "Idle");
    assert_eq!(sent["close"]["activity"], "Idle");
    let (activity, background) = finished.status();
    assert_eq!(activity, ActivityState::LeftRunning);
    assert_eq!(background.unwrap().tasks, build);

    // Its own turn is held open by the build, so what was asked goes on.
    let (sent, waits) = resident(&|state| {
        state.busy = true;
        state.detail = chat::WAITING_ON_BACKGROUND_WORK.into();
    });
    assert_eq!(sent["activity"], "Working");
    let (activity, background) = waits.status();
    assert_eq!(activity, ActivityState::Background);
    assert_eq!(background.unwrap().tasks, build);

    // A helper from before the field says only what it always did.
    let mut older = sent;
    older.as_object_mut().unwrap().remove("background");
    let older: Resident = serde_json::from_value(older).unwrap();
    assert_eq!(older.status(), (ActivityState::Working, None));
}

/// A command that ends, or a different one that starts, changes what a
/// conversation says though its state stays the same.
#[test]
fn a_change_to_what_was_left_running_is_told_though_the_state_is_not() {
    use crate::agent::{
        ActivityState,
        background::{Task, Tasks},
    };
    let told = Arc::new(Mutex::new(Vec::new()));
    let sink = told.clone();
    let mut actor = RemoteActor::fixture();
    Arc::get_mut(&mut actor.0).unwrap().notify = Arc::new(move |update| {
        if let Update::Activity {
            state, background, ..
        } = update
        {
            let says = background.map(|left| left.sentence(state, 0));
            sink.lock().unwrap().push((state, says));
        }
    });
    let mut next = actor.state().as_ref().clone();
    next.completed = false;
    next.activity = ActivityState::Idle;
    for command in ["cargo build", "cargo test"] {
        next.changed += 1;
        next.background = Some(Background {
            tasks: Tasks::new([Task::new(None, command, true)]),
            ..Default::default()
        });
        assert!(actor.publish_resident(next.clone()));
    }
    next.changed += 1;
    next.background = None;
    assert!(actor.publish_resident(next));
    let runs = |command: &str| {
        (
            ActivityState::LeftRunning,
            Some(format!("A background command is still running: {command}")),
        )
    };
    let told = told.lock().unwrap();
    assert_eq!(
        told[told.len() - 3..],
        [
            runs("cargo build"),
            runs("cargo test"),
            (ActivityState::Idle, None)
        ]
    );
}

#[test]
fn resident_parent_turn_defaults_to_none_for_older_helpers_and_round_trips() {
    let dir = tempfile::tempdir().unwrap();
    let actor = RemoteActor::fixture_at(dir.path().join("actor.sock"));
    let mut state = (*actor.state()).clone();
    state.parent_turn = Some(true);
    let mut encoded = serde_json::to_value(&state).unwrap();
    let decoded: Resident = serde_json::from_value(encoded.clone()).unwrap();
    assert_eq!(decoded.parent_turn, Some(true));
    encoded.as_object_mut().unwrap().remove("parent_turn");
    let older: Resident = serde_json::from_value(encoded).unwrap();
    assert_eq!(older.parent_turn, None);
}

/// A daemon that stops before it noted that a helper had its message gives it
/// again. The helper takes it once, however often it is given.
#[test]
fn a_helper_takes_what_is_named_only_once() {
    let mut fixture = resident_fixture();
    let server = &mut fixture.server;
    let identify = |server: &Server, payload: &Value| InputIdentity {
        sequence: server.journal.lock().unwrap().next_input().unwrap(),
        id: uuid::Uuid::new_v4(),
        hash: payload_digest(&serde_json::to_vec(payload).unwrap()),
    };
    let give = |server: &mut Server, payload: &InputPayload| -> InputReceipt {
        let payload = serde_json::to_value(payload).unwrap();
        let identity = identify(server, &payload);
        let receipt = server
            .invoke(Invocation {
                proof: server.proof.clone(),
                epoch: Some(server.epoch),
                method: "input".into(),
                args: json!([identity, payload]),
            })
            .unwrap();
        serde_json::from_value(receipt).unwrap()
    };
    let taken = |server: &mut Server, names: &[&str]| -> Vec<String> {
        let taken = server
            .invoke(Invocation {
                proof: server.proof.clone(),
                epoch: Some(server.epoch),
                method: "taken".into(),
                args: json!([names]),
            })
            .unwrap();
        serde_json::from_value(taken).unwrap()
    };
    let taken_or_pending = |server: &mut Server, names: &[&str]| -> (Vec<String>, Vec<String>) {
        let answer = server
            .invoke(Invocation {
                proof: server.proof.clone(),
                epoch: Some(server.epoch),
                method: "taken_or_pending".into(),
                args: json!([names]),
            })
            .unwrap();
        serde_json::from_value(answer).unwrap()
    };
    let named = |names: &[&str]| InputPayload::Once {
        names: names.iter().map(ToString::to_string).collect(),
        input: Box::new(InputPayload::Command {
            run: None,
            command: Command::Refresh,
            decline_only: false,
            by_agent: false,
        }),
    };
    let settle = |server: &mut Server| {
        let deadline = Instant::now() + TIMEOUT;
        while !server.pending.is_empty() {
            assert!(Instant::now() < deadline);
            server.finish_inputs();
            thread::sleep(Duration::from_millis(1));
        }
    };
    let already = InputState::Acknowledged(Err(ALREADY_TAKEN.into()));

    assert_eq!(
        give(server, &named(&["a", "b"])).state,
        InputState::Accepted
    );
    // Until its outcome is known, it is neither taken again nor settled,
    // while `taken_or_pending` reports it in flight so crash recovery defers.
    assert_eq!(give(server, &named(&["b", "c"])).state, already);
    assert!(taken(server, &["a", "b", "c"]).is_empty());
    assert_eq!(
        taken_or_pending(server, &["a", "b", "c"]),
        (Vec::new(), vec!["a".into(), "b".into()])
    );
    settle(server);
    assert_eq!(taken(server, &["a", "b", "c"]), ["a", "b"]);
    assert_eq!(
        taken_or_pending(server, &["a", "b", "c"]),
        (vec!["a".into(), "b".into()], Vec::new())
    );
    assert_eq!(give(server, &named(&["a"])).state, already);
    assert_eq!(give(server, &named(&["c"])).state, InputState::Accepted);
    settle(server);

    // What was refused may be given again under its name.
    let identity = identify(server, &Value::Null);
    {
        let mut journal = server.journal.lock().unwrap();
        journal.admit(&identity).unwrap();
        journal.remember_names(&identity, vec!["d".into()]).unwrap();
        assert!(journal.was_given(&["d".into()]));
        journal
            .finish(&identity, InputState::Acknowledged(Err("busy".into())))
            .unwrap();
        assert!(!journal.was_given(&["d".into()]));
        assert!(journal.was_given(&["c".into()]));
    }

    let again = InputPayload::Once {
        names: vec!["e".into()],
        input: Box::new(named(&["f"])),
    };
    assert_eq!(
        give(server, &again).state,
        InputState::Acknowledged(Err(UNSUPPORTED_INPUT.into()))
    );
}

/// A helper that predates names says nothing of them, so it is given its
/// input as it reads it.
#[test]
fn an_older_helper_is_given_its_input_without_names() {
    let actor = RemoteActor::fixture();
    let mut encoded = serde_json::to_value(actor.state().as_ref()).unwrap();
    assert_eq!(encoded["takes_once"], json!(true));
    encoded.as_object_mut().unwrap().remove("takes_once");
    let older: Resident = serde_json::from_value(encoded).unwrap();
    assert!(!older.takes_once);

    let prompt = || InputPayload::IdlePrompt {
        text: "News".into(),
        steer: false,
    };
    let names = || vec!["message".to_owned()];
    let InputPayload::Once { names: given, .. } = actor.once(names(), prompt()) else {
        panic!("a helper that keeps names is given them")
    };
    assert_eq!(given, names());
    assert!(matches!(
        actor.once(Vec::new(), prompt()),
        InputPayload::IdlePrompt { .. }
    ));
    *actor.0.state.lock().unwrap() = Arc::new(older);
    assert!(matches!(
        actor.once(names(), prompt()),
        InputPayload::IdlePrompt { .. }
    ));
}

/// A helper that can't stop only one turn says nothing of it, so it is never
/// sent the stop it doesn't know.
#[test]
fn an_older_helper_is_not_taken_to_stop_only_one_turn() {
    let actor = RemoteActor::fixture();
    let mut encoded = serde_json::to_value(actor.state().as_ref()).unwrap();
    assert_eq!(encoded["stops_one_turn"], json!(true));
    encoded.as_object_mut().unwrap().remove("stops_one_turn");
    assert!(
        !serde_json::from_value::<Resident>(encoded)
            .unwrap()
            .stops_one_turn
    );
    assert_eq!(
        serde_json::to_value(InputPayload::InterruptTurn {
            generation: 3,
            by: None
        })
        .unwrap(),
        json!({"InterruptTurn": {"generation": 3}})
    );
}

#[test]
fn an_older_helper_is_not_taken_to_stop_one_command() {
    let actor = RemoteActor::fixture();
    let mut encoded = serde_json::to_value(actor.state().as_ref()).unwrap();
    assert_eq!(encoded["stops_one_task"], json!(true));
    encoded.as_object_mut().unwrap().remove("stops_one_task");
    assert!(
        !serde_json::from_value::<Resident>(encoded)
            .unwrap()
            .stops_one_task
    );
    assert_eq!(
        serde_json::to_value(InputPayload::StopTask("call".into())).unwrap(),
        json!({"StopTask": "call"})
    );
}

#[test]
fn an_older_helper_is_not_taken_to_branch_before_a_message() {
    let actor = RemoteActor::fixture();
    let mut encoded = serde_json::to_value(actor.state().as_ref()).unwrap();
    assert_eq!(encoded["branches_before"], json!(true));
    encoded.as_object_mut().unwrap().remove("branches_before");
    assert!(
        !serde_json::from_value::<Resident>(encoded)
            .unwrap()
            .branches_before
    );
    assert_eq!(
        serde_json::to_value(InputPayload::BranchBefore {
            item: "message:0".into(),
            name: "Name".into(),
        })
        .unwrap(),
        json!({"BranchBefore": {"item": "message:0", "name": "Name"}})
    );
}

#[test]
fn resident_ended_turn_defaults_to_none_for_older_helpers_and_round_trips() {
    let dir = tempfile::tempdir().unwrap();
    let actor = RemoteActor::fixture_at(dir.path().join("actor.sock"));
    let mut state = (*actor.state()).clone();
    let ended = chat::EndedTurn {
        turn: 2,
        generation: 9,
    };
    state.ended_turn = Some(ended);
    let mut encoded = serde_json::to_value(&state).unwrap();
    let decoded: Resident = serde_json::from_value(encoded.clone()).unwrap();
    assert_eq!(decoded.ended_turn, Some(ended));
    encoded.as_object_mut().unwrap().remove("ended_turn");
    let older: Resident = serde_json::from_value(encoded).unwrap();
    assert_eq!(older.ended_turn, None);
}

#[test]
fn resident_scheduled_turn_defaults_to_none_for_older_helpers_and_round_trips() {
    let dir = tempfile::tempdir().unwrap();
    let actor = RemoteActor::fixture_at(dir.path().join("actor.sock"));
    let mut state = (*actor.state()).clone();
    assert_eq!(state.scheduled_turn, Some(false));

    let mut older = serde_json::to_value(&state).unwrap();
    older.as_object_mut().unwrap().remove("scheduled_turn");
    assert!(older.get("turn_outcome").is_none());
    let decoded_older: Resident = serde_json::from_value(older).unwrap();
    assert_eq!(decoded_older.scheduled_turn, None);
    assert_eq!(decoded_older.turn_outcome, None);

    state.scheduled_turn = Some(true);
    state.turn_outcome = Some(crate::notifications::Kind::Failed);
    let encoded = serde_json::to_value(&state).unwrap();
    let decoded: Resident = serde_json::from_value(encoded).unwrap();
    assert_eq!(decoded.scheduled_turn, Some(true));
    assert_eq!(
        decoded.turn_outcome,
        Some(crate::notifications::Kind::Failed)
    );
}

#[cfg(target_os = "macos")]
#[test]
fn pre_11296_macos_helper_skips_watch_socket_and_polls() {
    let dir = tempfile::tempdir().unwrap();
    let mut actor = RemoteActor::fixture_at(dir.path().join("never-connected.sock"));
    Arc::get_mut(&mut actor.0)
        .expect("fresh fixture")
        .identity
        .record
        .build
        .as_mut()
        .unwrap()
        .version = "0.2.19".into();
    assert!(
        actor.watch().unwrap().is_none(),
        "pre-#11296 macOS helper must fall back to polling without calling watch"
    );
}

#[test]
fn exited_recovery_queue_respects_explicit_none_and_unconfirmed_receipt() {
    const CHILD: &str = "CAGENTS_EXITED_QUEUE_NONE_TEST";
    if std::env::var_os(CHILD).is_none() {
        let root = tempfile::tempdir_in("/var/tmp").unwrap();
        let test = thread::current().name().unwrap().to_owned();
        let output = ChildCommand::new(std::env::current_exe().unwrap())
            .args(["--exact", &test, "--nocapture"])
            .env(CHILD, "1")
            .env("XDG_RUNTIME_DIR", root.path())
            .env("XDG_DATA_HOME", root.path().join("data"))
            .env("XDG_CONFIG_HOME", root.path().join("config"))
            .env("XDG_CACHE_HOME", root.path().join("cache"))
            .env("HOME", root.path().join("home"))
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "stdout={} stderr={}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        return;
    }
    let mut child = ChildCommand::new("/bin/cat")
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .spawn()
        .unwrap();
    let dead_root = Process::read(child.id() as i32).unwrap();
    child.kill().unwrap();
    child.wait().unwrap();

    let root = tempfile::tempdir_in("/var/tmp").unwrap();
    let socket = root.path().join("queue.sock");
    let listener = crate::descriptor::bind(&socket).unwrap();
    let mut actor = RemoteActor::fixture_at(socket);
    let (identity, proof, source) = {
        let remote = Arc::get_mut(&mut actor.0).unwrap();
        remote.identity.record.root = dead_root;
        remote.source.id = remote.identity.record.terminal;
        remote.source.proof = Some(remote.proof.clone());
        remote.source.native_continuity =
            chat::NativeContinuity::RetainedClaudeActor { protocol: PROTOCOL };
        Arc::make_mut(remote.state.get_mut().unwrap()).completed = true;
        (
            remote.identity.clone(),
            remote.proof.clone(),
            remote.source.clone(),
        )
    };
    crate::secure_file::prepare_private_directory(&registry::directory(Kind::Native).unwrap())
        .unwrap();
    let queued = chat::QueuedMessage {
        editable: true,
        ..chat::QueuedMessage::new("held".into(), "queued follow-up".into())
    };
    let snapshot = Snapshot {
        exited: true,
        queued_messages: vec![queued.clone()],
        ..Default::default()
    };
    final_snapshot::save(
        true,
        &identity,
        &proof,
        &source,
        &[],
        None,
        Err("fixture"),
        None,
        &snapshot,
        None,
        None,
        true,
        None,
        None,
        #[cfg(target_os = "macos")]
        true,
    )
    .unwrap();

    // Explicit `Ok(None)` from a live helper must return `None` without
    // falling back to the on-disk final receipt.
    let peer = thread::spawn(move || {
        let (stream, _) = crate::descriptor::accept(&listener).unwrap();
        let request: Invocation = receive(&stream, TIMEOUT).unwrap();
        assert_eq!(request.method, "exit_recovery_queue");
        send(&stream, &Ok::<Option<[u8; 32]>, String>(None), TIMEOUT).unwrap();
    });
    assert_eq!(
        actor.exited_recovery_queue(),
        None,
        "explicit Ok(None) must not fall back to final_snapshot"
    );
    peer.join().unwrap();

    // Once the helper is unreachable (RPC Err), fallback must still refuse an
    // unconfirmed optimistic queue in `.final`.
    final_snapshot::save(
        true,
        &identity,
        &proof,
        &source,
        &[],
        None,
        Err("fixture"),
        None,
        &snapshot,
        None,
        None,
        false,
        None,
        None,
        #[cfg(target_os = "macos")]
        true,
    )
    .unwrap();
    assert_eq!(
        actor.exited_recovery_queue(),
        None,
        "RPC error fallback must not recover an unconfirmed snapshot queue"
    );

    // When the helper did attest `queue_confirmed = true`, RPC error fallback
    // recovers the exact queued messages.
    final_snapshot::save(
        true,
        &identity,
        &proof,
        &source,
        &[],
        None,
        Err("fixture"),
        None,
        &snapshot,
        None,
        None,
        true,
        None,
        None,
        #[cfg(target_os = "macos")]
        true,
    )
    .unwrap();
    assert_eq!(actor.exited_recovery_queue(), Some(vec![queued]));
}

#[test]
fn a_paused_chat_closed_again_to_be_resumed_keeps_its_readers_place() {
    const CHILD: &str = "CAGENTS_CLOSED_AGAIN_TEST";
    if std::env::var_os(CHILD).is_none() {
        let root = tempfile::tempdir_in("/var/tmp").unwrap();
        let test = thread::current().name().unwrap().to_owned();
        let output = ChildCommand::new(std::env::current_exe().unwrap())
            .args(["--exact", &test, "--nocapture"])
            .env(CHILD, "1")
            .env("XDG_RUNTIME_DIR", root.path())
            .env("XDG_DATA_HOME", root.path().join("data"))
            .env("XDG_CONFIG_HOME", root.path().join("config"))
            .env("XDG_CACHE_HOME", root.path().join("cache"))
            .env("HOME", root.path().join("home"))
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "stdout={} stderr={}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        return;
    }
    let mut child = ChildCommand::new("/bin/cat")
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .spawn()
        .unwrap();
    let dead_root = Process::read(child.id() as i32).unwrap();
    child.kill().unwrap();
    child.wait().unwrap();

    let root = tempfile::tempdir_in("/var/tmp").unwrap();
    let mut actor = RemoteActor::fixture_at(root.path().join("ended.sock"));
    let remote = Arc::get_mut(&mut actor.0).unwrap();
    remote.identity.record.root = dead_root;
    remote.source.id = remote.identity.record.terminal;
    remote.source.proof = Some(remote.proof.clone());
    remote.source.native_continuity =
        chat::NativeContinuity::RetainedClaudeActor { protocol: PROTOCOL };
    crate::secure_file::prepare_private_directory(&registry::directory(Kind::Native).unwrap())
        .unwrap();
    let window = |before: u64, has_later: bool| Snapshot {
        exited: true,
        provider_parked: true,
        has_earlier: before > 0,
        has_later,
        history: chat::HistoryExtent {
            before,
            ..Default::default()
        },
        ..Default::default()
    };
    final_snapshot::save(
        true,
        &actor.0.identity,
        &actor.0.proof,
        &actor.0.source,
        &[],
        None,
        Err("fixture"),
        None,
        &window(500, false),
        None,
        None,
        true,
        None,
        None,
        #[cfg(target_os = "macos")]
        true,
    )
    .unwrap();

    actor.close().unwrap();
    let ended = actor.snapshot(None).unwrap();
    assert_eq!(ended.history.before, 500);
    // The reader goes on into what the provider saved.
    let read = Snapshot {
        generation: ended.generation + 1,
        ..window(20, true)
    };
    *actor.0.final_snapshot.lock().unwrap() = Some(Arc::new(read));

    actor.close().unwrap();
    let kept = actor.snapshot(None).unwrap();
    assert_eq!(kept.history.before, 20);
    assert_eq!(kept.generation, ended.generation + 1);
    assert!(actor.state().provider_parked);
}

#[test]
fn side_answer_eviction_starts_only_on_state_delivery_not_inspect_attach_or_close() {
    const CHILD: &str = "CAGENTS_SIDE_ANSWER_CLOCK_TEST";
    if std::env::var_os(CHILD).is_none() {
        let root = tempfile::tempdir_in("/var/tmp").unwrap();
        let test = thread::current().name().unwrap().to_owned();
        let output = ChildCommand::new(std::env::current_exe().unwrap())
            .args(["--exact", &test, "--nocapture"])
            .env(CHILD, "1")
            .env("XDG_RUNTIME_DIR", root.path())
            .env("XDG_DATA_HOME", root.path().join("data"))
            .env("XDG_CONFIG_HOME", root.path().join("config"))
            .env("XDG_CACHE_HOME", root.path().join("cache"))
            .env("HOME", root.path().join("home"))
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "stdout={} stderr={}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        return;
    }
    let mut fixture = resident_fixture();
    crate::secure_file::prepare_private_directory(&registry::directory(Kind::Native).unwrap())
        .unwrap();
    let answer = chat::SideAnswer::answered("side-1", "concise answer");
    remember_side_answer(&fixture.server.side_answers, answer.clone());

    let inspected: ActorInspection = serde_json::from_value(
        fixture
            .server
            .invoke(Invocation {
                proof: fixture.server.proof.clone(),
                epoch: None,
                method: "inspect".into(),
                args: Value::Null,
            })
            .unwrap(),
    )
    .unwrap();
    assert_eq!(inspected.state.side_answers, vec![answer.clone()]);
    assert!(
        fixture.server.side_answers.lock().unwrap()[0].0.is_none(),
        "inspect must not start the side-answer eviction clock"
    );

    let attached = fixture.server.attached().unwrap();
    assert_eq!(attached.resident.side_answers, vec![answer.clone()]);
    assert!(
        fixture.server.side_answers.lock().unwrap()[0].0.is_none(),
        "attach must not start the side-answer eviction clock"
    );

    assert_eq!(
        fixture.server.resident().unwrap().side_answers,
        vec![answer.clone()]
    );
    assert!(
        fixture.server.side_answers.lock().unwrap()[0].0.is_none(),
        "read-only resident snapshot must not start the side-answer eviction clock"
    );

    fixture.server.actor.close().unwrap();
    let closed = fixture.server.publish_close().unwrap();
    assert_eq!(closed.resident.side_answers, vec![answer.clone()]);
    assert!(
        fixture.server.side_answers.lock().unwrap()[0].0.is_none(),
        "publish_close must not start the side-answer eviction clock"
    );

    let delivered: Option<Resident> = serde_json::from_value(
        fixture
            .server
            .invoke(Invocation {
                proof: fixture.server.proof.clone(),
                epoch: Some(fixture.server.epoch),
                method: "state".into(),
                args: json!([0]),
            })
            .unwrap(),
    )
    .unwrap();
    assert_eq!(delivered.unwrap().side_answers, vec![answer.clone()]);
    let first_reported = fixture.server.side_answers.lock().unwrap()[0]
        .0
        .expect("state delivery must start the side-answer eviction clock");

    assert_eq!(
        pending_side_answers_at(
            &fixture.server.side_answers,
            true,
            first_reported + (SIDE_ANSWER_KEPT_FOR - Duration::from_secs(1)),
        ),
        vec![answer]
    );
    assert_eq!(
        fixture.server.side_answers.lock().unwrap()[0].0,
        Some(first_reported),
        "subsequent state polls must not extend the side-answer eviction clock"
    );

    assert!(
        pending_side_answers_at(
            &fixture.server.side_answers,
            true,
            first_reported + SIDE_ANSWER_KEPT_FOR + Duration::from_secs(1),
        )
        .is_empty()
    );
    assert!(fixture.server.side_answers.lock().unwrap().is_empty());

    let after_expiry: Option<Resident> = serde_json::from_value(
        fixture
            .server
            .invoke(Invocation {
                proof: fixture.server.proof.clone(),
                epoch: Some(fixture.server.epoch),
                method: "state".into(),
                args: json!([0]),
            })
            .unwrap(),
    )
    .unwrap();
    assert!(after_expiry.unwrap().side_answers.is_empty());
}

#[test]
fn adopted_actor_delivers_pre_attach_account_usage_and_side_answers_once() {
    let root = tempfile::tempdir_in("/var/tmp").unwrap();
    let socket = root.path().join("pre-attach-reports.sock");
    let listener = crate::descriptor::bind(&socket).unwrap();
    let fixture = RemoteActor::fixture();
    let usage = Update::AccountUsage {
        report: crate::account::LiveReport::Claude(crate::account::claude::LiveUpdate {
            windows: Vec::new(),
            status: None,
        }),
        observed_at: 456,
    };
    let first_answer = chat::SideAnswer::answered("side-pre", "before attach");
    let second_answer = chat::SideAnswer::answered("side-post", "after attach");

    let mut initial = fixture.state().as_ref().clone();
    initial.changed = 5;
    initial.account_reports = vec![usage.clone()];
    initial.side_answers = vec![first_answer.clone()];

    let first_state = initial.clone();
    let mut second_state = initial.clone();
    second_state.changed = 6;
    second_state.side_answers.push(second_answer.clone());

    let (settled, wait_settled) = crossbeam_channel::bounded(1);
    let (stop, stopped) = crossbeam_channel::bounded(1);
    let peer = thread::spawn(move || {
        let (watch, _) = crate::descriptor::accept(&listener).unwrap();
        let request: Invocation = receive(&watch, TIMEOUT).unwrap();
        assert_eq!(request.method, "watch");
        send(&watch, &Err::<Value, _>(UNKNOWN_METHOD.to_owned()), TIMEOUT).unwrap();

        // First poll must pass `after = 0` to deliver pre-attach reports even
        // when `changed` has not advanced since `Attached`.
        let (poll, _) = crate::descriptor::accept(&listener).unwrap();
        let request: Invocation = receive(&poll, TIMEOUT).unwrap();
        assert_eq!(request.method, "state");
        assert_eq!(request.args, json!([0]));
        send(
            &poll,
            &Ok::<Value, String>(serde_json::to_value(Some(first_state)).unwrap()),
            TIMEOUT,
        )
        .unwrap();

        // Second poll resumes the normal `changed` cursor (`5`) and carries
        // the already-delivered reports plus one new side answer.
        let (poll, _) = crate::descriptor::accept(&listener).unwrap();
        let request: Invocation = receive(&poll, TIMEOUT).unwrap();
        assert_eq!(request.method, "state");
        assert_eq!(request.args, json!([5]));
        send(
            &poll,
            &Ok::<Value, String>(serde_json::to_value(Some(second_state)).unwrap()),
            TIMEOUT,
        )
        .unwrap();

        let (poll, _) = crate::descriptor::accept(&listener).unwrap();
        let request: Invocation = receive(&poll, TIMEOUT).unwrap();
        assert_eq!(request.method, "state");
        assert_eq!(request.args, json!([6]));
        send(&poll, &Ok::<Value, String>(Value::Null), TIMEOUT).unwrap();
        settled.send(()).unwrap();
        let _ = stopped.recv_timeout(TIMEOUT);
    });

    let (published, publications) = crossbeam_channel::unbounded();
    let actor = RemoteActor::from_attached_at(
        Attached {
            protocol: PROTOCOL,
            close_only: false,
            identity: fixture.identity(),
            epoch: uuid::Uuid::new_v4(),
            resident: initial,
            source: fixture.0.source.clone(),
            launch_account_scope: Err("fixture".into()),
            execution_environment: Default::default(),
            recovery_environment: BTreeMap::new(),
        },
        fixture.0.proof.clone(),
        None,
        socket,
        move |update| {
            let _ = published.send(update);
        },
    )
    .unwrap();

    wait_settled.recv_timeout(TIMEOUT).unwrap();
    actor.0.stop.store(true, Ordering::Release);
    let _ = stop.send(());
    peer.join().unwrap();

    let updates: Vec<_> = publications.try_iter().collect();
    assert_eq!(
        updates.iter().filter(|update| **update == usage).count(),
        1,
        "pre-attach AccountUsage must be delivered exactly once: {updates:?}"
    );
    assert_eq!(
        updates
            .iter()
            .filter(|update| **update == Update::SideAnswer(first_answer.clone()))
            .count(),
        1,
        "pre-attach SideAnswer must be delivered exactly once: {updates:?}"
    );
    assert_eq!(
        updates
            .iter()
            .filter(|update| **update == Update::SideAnswer(second_answer.clone()))
            .count(),
        1,
        "post-attach SideAnswer must be delivered exactly once: {updates:?}"
    );
    assert_eq!(actor.account_reports(), vec![usage]);
    assert_eq!(actor.side_answers(), vec![first_answer, second_answer]);
}

#[test]
fn early_serve_and_start_failures_close_actor_and_remove_discovery() {
    #[cfg(target_os = "linux")]
    if crate::retained_fixture::run_isolated() {
        return;
    }
    const CHILD: &str = "CAGENTS_EARLY_SERVE_FAILURE_TEST";
    if std::env::var_os(CHILD).is_none() {
        let root = tempfile::tempdir_in("/var/tmp").unwrap();
        let test = thread::current().name().unwrap().to_owned();
        let output = ChildCommand::new(std::env::current_exe().unwrap())
            .args(["--exact", &test, "--nocapture"])
            .env(CHILD, "1")
            .env("XDG_RUNTIME_DIR", root.path())
            .env("XDG_DATA_HOME", root.path().join("data"))
            .env("XDG_CONFIG_HOME", root.path().join("config"))
            .env("XDG_CACHE_HOME", root.path().join("cache"))
            .env("HOME", root.path().join("home"))
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "stdout={} stderr={}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        return;
    }
    #[cfg(target_os = "macos")]
    crate::daemon::adopted_orphans::become_sweeper();

    let root = tempfile::tempdir_in("/var/tmp").unwrap();
    let cwd = root.path().join("cwd");
    let home = root.path().join("claude");
    std::fs::create_dir(&cwd).unwrap();
    std::fs::create_dir(&home).unwrap();
    let mut proof = fixture_source().proof.unwrap();
    proof.boot_id = crate::daemon::read_boot_id().unwrap();
    let paths = crate::daemon::RuntimePaths::discover().unwrap();
    let _lease = crate::daemon::HostLease::acquire(&paths, &proof).unwrap();

    let make_startup = |terminal: crate::model::TerminalId| {
        let mut source = fixture_source();
        source.id = terminal;
        source.proof = Some(proof.clone());
        source.launch.recipe.working_directory = cwd.clone();
        source.launch.recipe.environment = BTreeMap::from([
            ("HOME".into(), root.path().to_string_lossy().into_owned()),
            (
                "CLAUDE_CONFIG_DIR".into(),
                home.to_string_lossy().into_owned(),
            ),
        ]);
        let (_, adapter) = chat::protocol::create(&source.launch).unwrap();
        let prepared = adapter
            .provider_metadata()
            .prepared_claude_identity()
            .unwrap();
        Startup {
            protocol: PROTOCOL,
            source: source.clone(),
            program: "/bin/sh".into(),
            arguments: vec!["-c".into(), "while IFS= read -r _; do :; done".into()],
            prepared_identity: Some(prepared),
            launch: None,
            acp: None,
            environment: source.launch.recipe.environment.clone(),
            working_directory: cwd.clone(),
            directory_fd: None,
            directory_identity: None,
            mailbox_recognition: None,
            mailbox_batches: 0,
            provider_directory_observed: false,
            recovery_environment: BTreeMap::new(),
            opening: Vec::new(),
        }
    };

    // 1. Failing in `serve()` before/at sending `Attached` must close the
    //    provider, unlink the socket, and remove `{terminal}.json`.
    let (control, parent) = UnixStream::pair().unwrap();
    let mut server = Server::start(
        make_startup(crate::model::TerminalId::new()),
        &control,
        || Ok(()),
        || {},
    )
    .unwrap();
    let directory = registry::directory(Kind::Native).unwrap();
    let socket = server.socket.clone();
    let record = server.identity.record.clone();
    let record_path = directory.join(format!("{}.json", record.terminal));
    assert!(record.root.is_current());
    assert!(socket.exists() && record_path.exists());

    drop(parent);
    let _error = server
        .serve(control, None)
        .expect_err("closing the startup peer must fail serve before Attached");
    assert!(server.actor.is_completed());
    assert!(
        !record.root.is_current(),
        "early serve failure must close and reap the provider"
    );
    assert!(
        !socket.exists() && !record_path.exists(),
        "early serve failure must unlink the socket and remove discovery"
    );

    // 2. Failing in `Server::start()` after binding the socket (collision on
    //    `{terminal}.json`) must close the provider and unlink the bound socket.
    let colliding = crate::model::TerminalId::new();
    let existing_record = directory.join(format!("{colliding}.json"));
    std::fs::write(&existing_record, b"{}").unwrap();
    let (control, _parent) = UnixStream::pair().unwrap();
    assert!(
        Server::start(make_startup(colliding), &control, || Ok(()), || {}).is_err(),
        "existing discovery record must fail Server::start"
    );
    assert!(
        !registry::socket(&directory, colliding).exists(),
        "Server::start failure must unlink any socket it bound"
    );
    let _ = std::fs::remove_file(&existing_record);
}

#[test]
fn retire_removes_socket_and_record_before_reply_delivery_finishes() {
    #[cfg(target_os = "linux")]
    if crate::retained_fixture::run_isolated() {
        return;
    }
    const CHILD: &str = "CAGENTS_RETIRE_DISCOVERY_ORDER_TEST";
    if std::env::var_os(CHILD).is_none() {
        let root = tempfile::tempdir_in("/var/tmp").unwrap();
        let test = thread::current().name().unwrap().to_owned();
        let output = ChildCommand::new(std::env::current_exe().unwrap())
            .args(["--exact", &test, "--nocapture"])
            .env(CHILD, "1")
            .env("XDG_RUNTIME_DIR", root.path())
            .env("XDG_DATA_HOME", root.path().join("data"))
            .env("XDG_CONFIG_HOME", root.path().join("config"))
            .env("XDG_CACHE_HOME", root.path().join("cache"))
            .env("HOME", root.path().join("home"))
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "stdout={} stderr={}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        return;
    }
    #[cfg(target_os = "macos")]
    crate::daemon::adopted_orphans::become_sweeper();

    let root = tempfile::tempdir_in("/var/tmp").unwrap();
    let cwd = root.path().join("cwd");
    let home = root.path().join("claude");
    std::fs::create_dir(&cwd).unwrap();
    std::fs::create_dir(&home).unwrap();
    let mut source = fixture_source();
    source.launch.recipe.working_directory = cwd.clone();
    source.launch.recipe.environment = BTreeMap::from([
        ("HOME".into(), root.path().to_string_lossy().into_owned()),
        (
            "CLAUDE_CONFIG_DIR".into(),
            home.to_string_lossy().into_owned(),
        ),
    ]);
    source.proof.as_mut().unwrap().boot_id = crate::daemon::read_boot_id().unwrap();
    let proof = source.proof.clone().unwrap();
    let paths = crate::daemon::RuntimePaths::discover().unwrap();
    let _lease = crate::daemon::HostLease::acquire(&paths, &proof).unwrap();
    let (_, adapter) = chat::protocol::create(&source.launch).unwrap();
    let prepared = adapter
        .provider_metadata()
        .prepared_claude_identity()
        .unwrap();
    let startup = Startup {
        protocol: PROTOCOL,
        source: source.clone(),
        program: "/bin/sh".into(),
        arguments: vec![
            "-c".into(),
            r#"IFS= read -r frame || exit 0
id=${frame#*\"request_id\":\"}
id=${id%%\"*}
printf '{"type":"control_response","response":{"subtype":"success","request_id":"%s","response":{"current_permission_mode":"default"}}}\n' "$id"
while IFS= read -r _; do :; done
"#
            .into(),
        ],
        prepared_identity: Some(prepared),
        launch: None,
        acp: None,
        environment: source.launch.recipe.environment.clone(),
        working_directory: cwd,
        directory_fd: None,
        directory_identity: None,
        mailbox_recognition: None,
        mailbox_batches: 0,
        provider_directory_observed: false,
        recovery_environment: BTreeMap::new(),
        opening: Vec::new(),
    };

    let (control, parent) = UnixStream::pair().unwrap();
    let mut server = Server::start(startup, &control, || Ok(()), || {}).unwrap();
    let directory = registry::directory(Kind::Native).unwrap();
    let socket = server.socket.clone();
    let record = server.identity.record.clone();
    let record_path = directory.join(format!("{}.json", record.terminal));
    let worker = thread::spawn(move || server.serve(control, None));

    let attached: Attached = receive::<Result<Attached, String>>(&parent, TIMEOUT)
        .unwrap()
        .unwrap();
    let call = |method: &str, args: Value| -> Result<Value, String> {
        let stream = UnixStream::connect(&socket).unwrap();
        send(
            &stream,
            &Invocation {
                proof: proof.clone(),
                epoch: Some(attached.epoch),
                method: method.into(),
                args,
            },
            TIMEOUT,
        )
        .unwrap();
        receive(&stream, TIMEOUT).unwrap()
    };

    call("commit", Value::Null).unwrap();
    call("close", Value::Null).unwrap();
    let state: Option<Resident> =
        serde_json::from_value(call("state", json!([0])).unwrap()).unwrap();
    let state = state.unwrap();
    if state.outbox_latest > state.outbox_ack {
        call("ack_outbox", json!([state.outbox_latest])).unwrap();
    }
    assert!(socket.exists() && record_path.exists());

    call("retire", Value::Null).unwrap();
    // Discovery must already be removed by the time the client receives the
    // `retire` reply, before `serve()` finishes teardown.
    assert!(
        !socket.exists() && !record_path.exists(),
        "socket and discovery record must be removed before the retire reply arrives"
    );
    worker.join().unwrap().unwrap();
}

/// Who stopped a turn crosses from the daemon to the helper beside what a
/// released helper reads, which passes over it: v0.2.21 knows `by_owner` and
/// the `close` arguments by position, and nothing of the cause.
#[test]
fn a_stop_cause_reaches_the_helper_and_a_released_one_passes_over_it() {
    use crate::chat::StopCause;
    #[derive(Deserialize)]
    enum Released {
        Interrupt {
            #[allow(dead_code)]
            run: Option<crate::model::RunId>,
            including_subagents: bool,
            #[serde(default)]
            by_owner: bool,
        },
        InterruptTurn {
            generation: u64,
        },
    }
    let sent = br#"{"Interrupt":{"run":null,"including_subagents":true,"by_owner":true,"by":{"agent":{"name":"lead"}}}}"#;
    assert_eq!(
        serde_json::to_vec(&InputPayload::Interrupt {
            run: None,
            including_subagents: true,
            by_owner: true,
            by: Some(StopCause::agent("lead")),
        })
        .unwrap(),
        sent
    );
    let Released::Interrupt {
        including_subagents: true,
        by_owner: true,
        ..
    } = serde_json::from_slice(sent).unwrap()
    else {
        panic!("a released helper reads the stop it always did");
    };
    let InputPayload::Interrupt { by, .. } = serde_json::from_slice(sent).unwrap() else {
        panic!("an interrupt");
    };
    assert_eq!(by, Some(StopCause::agent("lead")));
    // What a released daemon sends says no one.
    let InputPayload::Interrupt { by: None, .. } = serde_json::from_slice(
        br#"{"Interrupt":{"run":null,"including_subagents":false,"by_owner":true}}"#,
    )
    .unwrap() else {
        panic!("a released daemon's stop names no one");
    };

    let sent = br#"{"InterruptTurn":{"generation":3,"by":"person"}}"#;
    assert_eq!(
        serde_json::to_vec(&InputPayload::InterruptTurn {
            generation: 3,
            by: Some(StopCause::Person),
        })
        .unwrap(),
        sent
    );
    let Released::InterruptTurn { generation: 3 } = serde_json::from_slice(sent).unwrap() else {
        panic!("a released helper reads the turn it stops");
    };
    // A cause a later daemon names still stops the turn, as no one's.
    let InputPayload::Interrupt {
        including_subagents: true,
        by_owner: true,
        by: None,
        ..
    } = serde_json::from_slice(
        br#"{"Interrupt":{"run":null,"including_subagents":true,"by_owner":true,"by":"visitor"}}"#,
    )
    .unwrap()
    else {
        panic!("a later cause stops the turn");
    };
    let InputPayload::InterruptTurn {
        generation: 4,
        by: None,
    } = serde_json::from_slice(br#"{"InterruptTurn":{"generation":4,"by":{"visitor":{}}}}"#)
        .unwrap()
    else {
        panic!("a later cause stops the turn");
    };

    // `close`: the cause follows what a helper reads by position, the scope
    // a macOS helper reads second included.
    let close_cause = super::server::close_cause;
    assert_eq!(
        close_cause(&json!([true, "retained-close-scope-1", {"stopped_by": "person"}])),
        Some(StopCause::Person)
    );
    assert_eq!(
        close_cause(&json!([false, {"stopped_by": {"agent": {"name": "lead"}}}])),
        Some(StopCause::agent("lead"))
    );
    assert_eq!(close_cause(&json!([true])), None);
    // A cause of a later version is no cause.
    assert_eq!(close_cause(&json!([true, {"stopped_by": "visitor"}])), None);
}
