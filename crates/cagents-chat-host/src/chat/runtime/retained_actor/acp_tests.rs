//! An Antigravity conversation in a real helper, served by the fake agent.
use super::*;
use std::{
    collections::HashSet,
    fs,
    os::unix::fs::PermissionsExt as _,
    path::{Component, Path},
    sync::mpsc,
};

/// Each wait is for a real event, so this only ends a test that hangs.
const HANG_GUARD: Duration = Duration::from_secs(120);

struct Owner(RemoteActor);
impl Drop for Owner {
    fn drop(&mut self) {
        let _ = self.0.close();
        let _ = self.0.finish_close();
    }
}

impl Owner {
    /// Asks the agent for `text` and waits for its answer.
    fn ask(&self, text: &str) {
        let prompt = Command::Prompt {
            text: text.into(),
            attachments: Vec::new(),
            mode: chat::PromptMode::Send,
        };
        self.0.submit(None, prompt).unwrap();
        eventually(&self.0, |state| state.finished_at.is_some());
    }

    /// Ends the helper once every outcome it has to tell is taken, as the
    /// daemon does.
    fn finish(&self) {
        while let Some(last) = self.0.uncommitted_outcomes().unwrap().last() {
            self.0
                .call::<()>("ack_outbox", json!([last.sequence]))
                .unwrap();
        }
        self.0.finish_close().unwrap();
    }
}

/// Runs the calling test in a process of its own, with private directories.
/// True in the processes that only started it.
fn isolated() -> bool {
    if crate::retained_fixture::run_isolated() {
        return true;
    }
    const CHILD: &str = "CAGENTS_RETAINED_ACP_TEST";
    if std::env::var_os(CHILD).is_some() {
        return false;
    }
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
    true
}

/// The account's settings, which every conversation reads unless it was
/// given its own.
fn save_settings(root: &Path, permission: &str) {
    let path = crate::agent::antigravity::settings_path(None, root);
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    let settings = json!({
        "toolPermission": permission,
        "permissions": {"deny": ["command(example)"]},
    });
    fs::write(path, settings.to_string()).unwrap();
}

/// A new conversation with the fake agent, whose home is `root`.
fn source(root: &Path) -> chat::Session {
    crate::chat::runtime::tests::prepare_python_provider_fixture(root);
    let agent = root.join("agy");
    fs::write(
        &agent,
        include_str!("../../../../../../tests/fixtures/fake-acp-agent.py"),
    )
    .unwrap();
    fs::set_permissions(&agent, fs::Permissions::from_mode(0o700)).unwrap();
    let state = root.join("state");
    fs::create_dir(&state).unwrap();
    fs::write(state.join("launches"), "").unwrap();
    let mut source = fixture_source();
    source.launch.provider = crate::agent::Provider::Antigravity;
    source.launch.recipe = crate::model::LaunchRecipe {
        program: agent.to_string_lossy().into_owned(),
        arguments: Vec::new(),
        working_directory: root.into(),
        environment: BTreeMap::from([
            ("HOME".into(), root.to_string_lossy().into_owned()),
            (
                "FAKE_ACP_STATE".into(),
                state.to_string_lossy().into_owned(),
            ),
        ]),
        unset_environment: Default::default(),
    };
    source.proof.as_mut().unwrap().boot_id = crate::daemon::read_boot_id().unwrap();
    source
}

/// Starts `source` in a helper as the daemon does, which lets go of its own
/// adapter first. `meanwhile` runs between the two.
fn start(
    source: &chat::Session,
    meanwhile: impl FnOnce(),
    notify: impl Fn(Update) + Send + Sync + 'static,
) -> Owner {
    let created = chat::protocol::create_for_start(&source.launch).unwrap();
    start_created(source, created, meanwhile, notify)
}

fn start_created(
    source: &chat::Session,
    (spec, adapter): (ProcessSpec, Box<dyn chat::protocol::Adapter>),
    meanwhile: impl FnOnce(),
    notify: impl Fn(Update) + Send + Sync + 'static,
) -> Owner {
    let prepared = chat::protocol::Prepared::of(&source.launch, adapter.as_ref()).unwrap();
    assert!(private_settings(&spec.arguments, &source.launch).is_none());
    drop(adapter);
    meanwhile();
    let owner = Owner(
        RemoteActor::spawn(
            spec,
            source.clone(),
            prepared,
            BTreeMap::new(),
            Vec::new(),
            notify,
        )
        .unwrap(),
    );
    owner.0.commit_installation().unwrap();
    eventually(&owner.0, |state| state.ready && state.idle);
    owner
}

fn eventually(actor: &RemoteActor, reached: impl Fn(&Resident) -> bool) {
    let deadline = Instant::now() + HANG_GUARD;
    loop {
        actor.refresh_state().unwrap();
        if reached(&actor.state()) {
            return;
        }
        assert!(
            Instant::now() < deadline,
            "the helper's chat didn't get there: {:?}",
            actor.state().failure
        );
        thread::sleep(Duration::from_millis(20));
    }
}

/// The command lines the agent was started with, oldest first.
fn launches(root: &Path) -> Vec<Vec<String>> {
    fs::read_to_string(root.join("state/launches"))
        .unwrap()
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect()
}

/// The settings directory `arguments` name for that process alone, found as
/// Antigravity finds it.
fn private_settings(arguments: &[String], launch: &chat::Launch) -> Option<PathBuf> {
    let at = arguments
        .iter()
        .position(|argument| argument == "--cli_dir_name")?;
    let account = crate::agent::Provider::Antigravity
        .session_root(&launch.recipe)
        .unwrap();
    let mut directory = PathBuf::new();
    for component in account.join(&arguments[at + 1]).components() {
        if component == Component::ParentDir {
            directory.pop();
        } else {
            directory.push(component);
        }
    }
    Some(directory)
}

fn settings_in(directory: &Path) -> Value {
    serde_json::from_slice(&fs::read(directory.join("settings.json")).unwrap()).unwrap()
}

#[test]
fn a_helper_writes_and_keeps_the_settings_its_antigravity_process_was_started_with() {
    if isolated() {
        return;
    }
    let root = tempfile::tempdir_in("/var/tmp").unwrap();
    let root = root.path().canonicalize().unwrap();
    let source = source(&root);
    let paths = crate::daemon::RuntimePaths::discover().unwrap();
    let _lease = crate::daemon::HostLease::acquire(&paths, source.proof.as_ref().unwrap()).unwrap();
    save_settings(&root, "strict");
    // The account approving everything from now on is for new conversations.
    let owner = start(&source, || save_settings(&root, "always-proceed"), |_| {});
    let started = launches(&root);
    assert_eq!(started.len(), 1, "{started:?}");
    let first = private_settings(&started[0], &source.launch).expect("the chat asks");
    assert_eq!(settings_in(&first)["toolPermission"], "strict");
    assert_eq!(
        settings_in(&first)["permissions"]["deny"],
        json!(["command(example)"])
    );
    let restrictions = || owner.0.delegation_restrictions();
    assert_eq!(restrictions(), [Restriction::StrictReview]);
    assert!(owner.0.supports_provider_retirement());
    // The agent keeps a conversation once something was said in it.
    owner.ask("Remember this");

    // It switches to a process that approves everything and back to one that
    // asks under the same rules, each with only its own settings.
    let switch = |mode: &str, processes: usize| {
        owner
            .0
            .submit(None, Command::SetPermissionMode { mode: mode.into() })
            .unwrap();
        // Only the new process says that it is in the new mode.
        eventually(&owner.0, |_| {
            let snapshot = owner.0.snapshot(None).unwrap();
            snapshot.permission_mode.as_deref() == Some(mode)
        });
        eventually(&owner.0, |state| state.ready && state.idle);
        let launches = launches(&root);
        assert_eq!(launches.len(), processes, "{launches:?}");
        launches.last().unwrap().clone()
    };
    let bypassing = switch(chat::ANTIGRAVITY_BYPASS, 2);
    let bypassed = private_settings(&bypassing, &source.launch).expect("a copy it can keep");
    assert!(!first.exists());
    // The bypass takes the account's rules as they are now, and only those.
    assert_eq!(settings_in(&bypassed)["toolPermission"], "always-proceed");
    assert_eq!(
        settings_in(&bypassed)["permissions"]["deny"],
        json!(["command(example)"])
    );
    assert_eq!(restrictions(), [Restriction::PermissionRules]);
    assert!(owner.0.supports_provider_retirement());
    let asking = switch("default", 3);
    assert!(!bypassed.exists());
    let second = private_settings(&asking, &source.launch).expect("the chat asks again");
    assert_eq!(settings_in(&second)["toolPermission"], "strict");
    assert_eq!(restrictions(), [Restriction::StrictReview]);
    assert!(owner.0.supports_provider_retirement());

    owner.0.close().unwrap();
    owner.finish();
    assert!(!second.exists());
}

/// What the conversation ran under outlives its helper, for the one that goes
/// on with it after its idle process was parked, under the rules its account
/// gained meanwhile too.
#[test]
fn a_parked_conversation_goes_on_under_the_settings_it_had() {
    if isolated() {
        return;
    }
    let root = tempfile::tempdir_in("/var/tmp").unwrap();
    let root = root.path().canonicalize().unwrap();
    let source = source(&root);
    let paths = crate::daemon::RuntimePaths::discover().unwrap();
    let _lease = crate::daemon::HostLease::acquire(&paths, source.proof.as_ref().unwrap()).unwrap();
    save_settings(&root, "strict");
    let owner = start(&source, || {}, |_| {});
    owner.ask("Remember this");
    let choose = |choice: Command, taken: fn(&Snapshot) -> bool| {
        owner.0.submit(None, choice).unwrap();
        eventually(&owner.0, |_| taken(&owner.0.snapshot(None).unwrap()));
    };
    choose(
        Command::SetPermissionMode {
            mode: "plan".into(),
        },
        |snapshot| snapshot.permission_mode.as_deref() == Some("plan"),
    );
    choose(
        Command::SetModel {
            model: "gemini-3.8-flash".into(),
            reasoning: Some("medium".into()),
        },
        |snapshot| {
            snapshot.selected_model.as_deref() == Some("gemini-3.8-flash")
                && snapshot.reasoning.as_deref() == Some("medium")
        },
    );
    eventually(&owner.0, |state| {
        owner
            .0
            .try_retire_idle_provider(state.generation, DetachedWork::Spare)
            .map_err(RetirementUnconfirmed::wait)
            .unwrap()
    });
    owner.finish();

    // The account approves everything by the time the conversation goes on,
    // but for one more thing that it denies.
    let changed = json!({
        "toolPermission": "always-proceed",
        "permissions": {"deny": ["command(added)"]},
    });
    let account = crate::agent::antigravity::settings_path(None, &root);
    fs::write(account, changed.to_string()).unwrap();
    let inspection =
        RemoteActor::inspect_retained_retirement(&owner.0.0.identity.record, &owner.0.0.proof)
            .unwrap();
    let RetirementInspection::Verified(retired) = inspection else {
        panic!("the parked conversation left no proof of its end");
    };
    let kept = retired.antigravity_settings().expect("what it ran under");
    assert_eq!(kept.policy.mode(), "plan");
    assert_eq!(kept.model.as_deref(), Some("gemini-3.8-flash"));
    assert_eq!(kept.reasoning.as_deref(), Some("medium"));

    let mut next = source.clone();
    next.id = crate::model::TerminalId::new();
    next.launch
        .session_id
        .clone_from(&retired.receipt().confirmed_session);
    assert!(next.launch.session_id.is_some());
    assert!(chat::apply_native_permission_mode(
        &mut next.launch.recipe,
        next.launch.provider,
        kept.policy.mode(),
    ));
    let created =
        chat::protocol::create_for_antigravity_policy_resume(&next.launch, &kept.policy).unwrap();
    let before = launches(&root).len();
    let successor = start_created(&next, created, || {}, |_| {});
    let started = launches(&root);
    assert_eq!(started.len(), before + 1, "{started:?}");
    let private = private_settings(&started[before], &next.launch).expect("the chat still asks");
    assert_eq!(settings_in(&private)["toolPermission"], "strict");
    assert_eq!(
        settings_in(&private)["permissions"]["deny"],
        json!(["command(example)", "command(added)"])
    );
    let snapshot = successor.0.snapshot(None).unwrap();
    assert_eq!(snapshot.permission_mode.as_deref(), Some("plan"));
    assert_eq!(
        successor.0.delegation_restrictions(),
        [Restriction::StrictReview]
    );
    assert_eq!(
        successor.0.state().confirmed_session,
        next.launch.session_id
    );
}

/// A job Antigravity set itself is kept nowhere but in its process, which stays
/// until the job is ended.
#[test]
fn a_process_that_keeps_a_job_is_not_parked() {
    if isolated() {
        return;
    }
    let root = tempfile::tempdir_in("/var/tmp").unwrap();
    let root = root.path().canonicalize().unwrap();
    let source = source(&root);
    let paths = crate::daemon::RuntimePaths::discover().unwrap();
    let _lease = crate::daemon::HostLease::acquire(&paths, source.proof.as_ref().unwrap()).unwrap();
    save_settings(&root, "always-proceed");
    let owner = start(&source, || {}, |_| {});
    owner.ask("Set a cron");
    eventually(&owner.0, |state| {
        match owner
            .0
            .try_stop_if_idle(state.generation, DetachedWork::Spare)
        {
            Ok(stopped) => {
                assert!(!stopped, "the job was lost");
                false
            }
            // Until it has settled it refuses for other reasons.
            Err(why) => why.contains("scheduled work"),
        }
    });
    let retire = |state: &Resident| {
        owner
            .0
            .try_retire_idle_provider(state.generation, DetachedWork::Spare)
            .map_err(RetirementUnconfirmed::wait)
            .unwrap()
    };
    owner.0.refresh_state().unwrap();
    assert!(!retire(&owner.0.state()));
    // One that ended as soon as it had started wouldn't be believed.
    std::thread::sleep(Duration::from_secs(1));
    owner.ask("Now end the cron");
    eventually(&owner.0, retire);
    owner.finish();
}

/// One that bypasses permissions comes back in that mode under the sandbox and
/// rules it had, whatever the account's settings lost since, and under the
/// rules they gained before it was prepared. It asks under those it last asked
/// under, and the ones gained since.
#[test]
fn a_parked_conversation_that_bypasses_permissions_keeps_its_rules() {
    if isolated() {
        return;
    }
    let root = tempfile::tempdir_in("/var/tmp").unwrap();
    let root = root.path().canonicalize().unwrap();
    let mut source = source(&root);
    let paths = crate::daemon::RuntimePaths::discover().unwrap();
    let _lease = crate::daemon::HostLease::acquire(&paths, source.proof.as_ref().unwrap()).unwrap();
    let account = crate::agent::antigravity::settings_path(None, &root);
    save_settings(&root, "strict");
    let mut owner = start(&source, || {}, |_| {});
    owner.ask("Remember this");
    let switch = |owner: &Owner, mode: &str| {
        owner
            .0
            .submit(None, Command::SetPermissionMode { mode: mode.into() })
            .unwrap();
        eventually(&owner.0, |_| {
            let snapshot = owner.0.snapshot(None).unwrap();
            snapshot.permission_mode.as_deref() == Some(mode)
        });
        eventually(&owner.0, |state| state.ready && state.idle);
    };
    let restricted = json!({
        "toolPermission": "always-proceed",
        "enableTerminalSandbox": true,
        "permissions": {"deny": ["command(other)"]},
    });
    fs::write(&account, restricted.to_string()).unwrap();
    switch(&owner, chat::ANTIGRAVITY_BYPASS);
    let rules = [Restriction::Sandbox, Restriction::PermissionRules];
    assert_eq!(owner.0.delegation_restrictions(), rules);

    // It keeps them however often it is parked. A rule that the account gains
    // once a resume was prepared counts from the next one.
    let gains = |rules: Value| {
        let changed = json!({
            "toolPermission": "always-proceed",
            "permissions": {"deny": rules},
        });
        fs::write(&account, changed.to_string()).unwrap();
    };
    for (gained, late, denied) in [
        (
            json!(["command(added)"]),
            json!(["command(added)", "command(late)"]),
            json!(["command(other)", "command(added)"]),
        ),
        (
            json!(["command(added)", "command(late)"]),
            json!(["command(added)", "command(late)"]),
            json!(["command(other)", "command(added)", "command(late)"]),
        ),
    ] {
        eventually(&owner.0, |state| {
            owner
                .0
                .try_retire_idle_provider(state.generation, DetachedWork::Spare)
                .map_err(RetirementUnconfirmed::wait)
                .unwrap()
        });
        owner.finish();
        gains(gained);
        let inspection =
            RemoteActor::inspect_retained_retirement(&owner.0.0.identity.record, &owner.0.0.proof)
                .unwrap();
        let RetirementInspection::Verified(retired) = inspection else {
            panic!("the parked conversation left no proof of its end");
        };
        let kept = retired.antigravity_settings().expect("what it ran under");
        assert_eq!(kept.policy.mode(), chat::ANTIGRAVITY_BYPASS);
        assert!(kept.policy.preserves_tool_rules());

        let mut next = source.clone();
        next.id = crate::model::TerminalId::new();
        next.launch
            .session_id
            .clone_from(&retired.receipt().confirmed_session);
        assert!(next.launch.session_id.is_some());
        assert!(chat::apply_native_permission_mode(
            &mut next.launch.recipe,
            next.launch.provider,
            kept.policy.mode(),
        ));
        let created =
            chat::protocol::create_for_antigravity_policy_resume(&next.launch, &kept.policy)
                .unwrap();
        let before = launches(&root).len();
        owner = start_created(&next, created, || gains(late), |_| {});
        let started = launches(&root);
        assert_eq!(started.len(), before + 1, "{started:?}");
        assert!(
            started[before]
                .iter()
                .any(|argument| argument == crate::agent::antigravity::BYPASS_SWITCH)
        );
        let private = private_settings(&started[before], &next.launch).expect("its own copy");
        let mut kept = restricted.clone();
        kept["permissions"]["deny"] = denied;
        assert_eq!(settings_in(&private), kept);
        assert_eq!(
            owner.0.snapshot(None).unwrap().permission_mode.as_deref(),
            Some(chat::ANTIGRAVITY_BYPASS)
        );
        assert_eq!(owner.0.delegation_restrictions(), rules);
        source = next;
        owner.ask("Go on");
    }

    switch(&owner, "default");
    let started = launches(&root);
    let asking = started.last().unwrap();
    assert!(
        !asking
            .iter()
            .any(|argument| argument == crate::agent::antigravity::BYPASS_SWITCH)
    );
    let private = private_settings(asking, &source.launch).expect("the chat asks");
    assert_eq!(settings_in(&private)["toolPermission"], "strict");
    assert_eq!(
        settings_in(&private)["permissions"]["deny"],
        json!(["command(example)", "command(added)", "command(late)"])
    );
}

/// What the conversation's work is listed from reaches a daemon that doesn't
/// hold the conversation: every item, soon after it changes, and all of them
/// again for the daemon after it.
#[test]
fn a_helper_tells_whoever_lists_its_work_what_changed() {
    const ANSWER: &str = "Listed the files and updated notes.md.";
    if isolated() {
        return;
    }
    let root = tempfile::tempdir_in("/var/tmp").unwrap();
    let root = root.path().canonicalize().unwrap();
    let source = source(&root);
    let paths = crate::daemon::RuntimePaths::discover().unwrap();
    let _lease = crate::daemon::HostLease::acquire(&paths, source.proof.as_ref().unwrap()).unwrap();
    save_settings(&root, "strict");
    let (tell, changed) = mpsc::channel();
    let owner = start(
        &source,
        || {},
        move |update| {
            if matches!(update, Update::RecordChanged) {
                let _ = tell.send(());
            }
        },
    );
    let read = |again: &[String]| owner.0.unread(again).unwrap().0.items;
    let ids = |items: &[chat::Item]| -> HashSet<String> {
        items.iter().map(|item| item.id.clone()).collect()
    };

    let mut seen = ids(&read(&[]));
    let prompt = Command::Prompt {
        text: "tools".into(),
        attachments: Vec::new(),
        mode: chat::PromptMode::Send,
    };
    owner.0.submit(None, prompt).unwrap();
    // It reads again only when it is told of a change, as the daemon does.
    let mut answered = false;
    while !answered {
        changed
            .recv_timeout(HANG_GUARD)
            .expect("nobody said that the conversation changed");
        let items = read(&[]);
        answered = items.iter().any(
            |item| matches!(&item.content, chat::ItemContent::Text { text, .. } if text == ANSWER),
        );
        seen.extend(ids(&items));
    }
    eventually(&owner.0, |state| state.ready && state.idle);
    seen.extend(ids(&read(&[])));
    assert!(read(&[]).is_empty());

    // The daemon after this one has read nothing yet.
    let forget = || *owner.0.0.record_reads.lock().unwrap() = RecordReads::default();
    forget();
    let whole = read(&[]);
    assert!(ids(&whole).is_subset(&seen), "{seen:?}");
    let command = whole
        .iter()
        .find(|item| {
            matches!(&item.content, chat::ItemContent::Command { output, .. }
                if output.contains("notes.md"))
        })
        .expect("the command and what it printed");
    assert!(read(&[]).is_empty());
    assert_eq!(
        read(std::slice::from_ref(&command.id)),
        std::slice::from_ref(command)
    );

    // Once it is closed there is no helper to ask, only what it left.
    owner.0.close().unwrap();
    forget();
    assert!(ids(&read(&[])).is_superset(&ids(&whole)));
    assert!(read(&[]).is_empty());
    let (asked, busy) = owner
        .0
        .unread(&[command.id.clone(), "never-was".into()])
        .unwrap();
    assert_eq!(ids(&asked.items), HashSet::from([command.id.clone()]));
    assert_eq!(asked.gone, ["never-was"]);
    assert!(!busy);
    owner.finish();
}
