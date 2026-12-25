//! An Antigravity conversation in a real helper, served by the fake agent.
use super::*;
use std::{
    fs,
    os::unix::fs::PermissionsExt as _,
    path::{Component, Path},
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
fn start(source: &chat::Session, meanwhile: impl FnOnce()) -> Owner {
    let (spec, adapter) = chat::protocol::create_for_start(&source.launch).unwrap();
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
            None,
            |_| {},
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
    let owner = start(&source, || save_settings(&root, "always-proceed"));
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
    assert!(private_settings(&bypassing, &source.launch).is_none());
    assert!(!first.exists());
    // The bypass keeps the account's rules, and only those.
    assert_eq!(restrictions(), [Restriction::PermissionRules]);
    let asking = switch("default", 3);
    let second = private_settings(&asking, &source.launch).expect("the chat asks again");
    assert_eq!(settings_in(&second)["toolPermission"], "strict");
    assert_eq!(restrictions(), [Restriction::StrictReview]);

    owner.0.close().unwrap();
    owner.0.finish_close().unwrap();
    assert!(!second.exists());
}
