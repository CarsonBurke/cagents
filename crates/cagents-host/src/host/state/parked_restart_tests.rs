//! An installed update's claimant is killed and the selected version starts
//! again. Each daemon is a process of its own, and the original terminal and
//! its holder are real, so its program records who could reach it.
use super::*;
use crate::{
    daemon::{HostLease, RuntimePaths, holder_registry::Record},
    host::fixture_test,
    model::LaunchRecipe,
    process::CommandSpec,
    terminal_ipc::TerminalCloseResult,
    test_timing::{EVENTUALLY, eventually, wait_for},
    upgrade::{
        handoff::{Phase, Store},
        recovery::ready_rehearsal::ReadyRehearsal,
    },
};
use std::{
    path::Path,
    process::{Child, Stdio},
};

const ROLE: &str = "CAGENTS_PARKED_RESTART_ROLE";
const ROOT: &str = "CAGENTS_PARKED_RESTART_ROOT";

#[test]
fn a_claimant_killed_while_initializing_leaves_its_original_one_owner_at_a_time() {
    if act() {
        return;
    }
    rehearse(
        concat!(
            module_path!(),
            "::a_claimant_killed_while_initializing_leaves_its_original_one_owner_at_a_time"
        ),
        "claimant-initializing",
        &[],
    );
}

#[test]
fn a_claimant_killed_after_restoring_leaves_its_original_one_owner_at_a_time() {
    if act() {
        return;
    }
    rehearse(
        concat!(
            module_path!(),
            "::a_claimant_killed_after_restoring_leaves_its_original_one_owner_at_a_time"
        ),
        "claimant-restoring",
        &["claimant-restoring"],
    );
}

/// Kill the claimant, then the first selected daemon after it was granted the
/// original, and let the next one finish. `granted` is what the claimant's own
/// grant let it type.
fn rehearse(test: &str, claimant: &str, granted: &[&str]) {
    let mut rehearsal = Rehearsed::start(test);
    rehearsal.assert_original(&[]);

    rehearsal.start_daemon(claimant);
    let receipts = ReadyRehearsal::load(&rehearsal.path("rehearsal.json")).unwrap();
    assert!(
        receipts.verify_selected_start().is_err(),
        "the claimant still runs"
    );
    rehearsal.run("contender-of-claimant");
    rehearsal.kill_daemon();
    receipts.verify_selected_start().unwrap();
    assert!(
        receipts.verify_unselected_retry().is_err(),
        "only the selected version may repeat this start"
    );
    rehearsal.assert_original(granted);

    rehearsal.start_daemon("selected-killed");
    rehearsal.run("contender-of-selected");
    rehearsal.kill_daemon();
    receipts.verify_selected_start().unwrap();
    let mut typed = granted.to_vec();
    typed.push("selected-killed");
    rehearsal.assert_original(&typed);

    rehearsal.run("selected-finishing");
    typed.push("selected-finishing");
    rehearsal.assert_program(&typed);
    let owner = rehearsal.owner.as_ref().unwrap();
    eventually("the closed original to exit", || {
        !owner.root.is_current() && !owner.holder.is_current()
    });
}

struct Rehearsed {
    directory: tempfile::TempDir,
    test: String,
    owner: Option<Record>,
    daemon: Option<Child>,
}

impl Rehearsed {
    fn start(test: &str) -> Self {
        // Darwin's socket addresses are short.
        let directory = fixture_test::root("pr.", Path::new("/private/tmp"));
        let mut rehearsal = Self {
            directory,
            test: fixture_test::libtest_name(test).to_owned(),
            owner: None,
            daemon: None,
        };
        rehearsal.run("source");
        let owner = fs::read(rehearsal.path("owner.json")).unwrap();
        rehearsal.owner = Some(serde_json::from_slice(&owner).unwrap());
        rehearsal
    }

    fn path(&self, name: &str) -> PathBuf {
        self.directory.path().join(name)
    }

    fn command(&self, role: &str) -> CommandSpec {
        let root = self.directory.path();
        let command = CommandSpec::new(std::env::current_exe().unwrap());
        let command = fixture_test::exact(command, &self.test);
        let command = fixture_test::retain_env(command, fixture_test::DELEGATED_ENV);
        fixture_test::private_paths(command, root, &root.join("run"))
            .env("PATH", "/usr/bin:/bin")
            .env(ROOT, root)
            .env(ROLE, role)
            .timeout(2 * EVENTUALLY)
    }

    /// Run a daemon that ends by itself. The holder can outlive it with its
    /// output still open, so that goes to files.
    fn run(&self, role: &str) {
        let command = self.command(role);
        fixture_test::run_logged(
            &command,
            self.directory.path(),
            &format!("{role}.out"),
            &format!("{role}.err"),
        )
        .assert_passed(&command);
    }

    /// Start a daemon that then waits, still owning what it took.
    fn start_daemon(&mut self, role: &str) {
        let log = fs::File::create(self.path(&format!("{role}.log"))).unwrap();
        let child = self
            .command(role)
            .to_command()
            .stdin(Stdio::null())
            .stdout(log.try_clone().unwrap())
            .stderr(log)
            .spawn()
            .unwrap();
        let daemon = self.daemon.insert(child);
        let root = self.directory.path();
        wait_for("the daemon to take its originals", || {
            if let Some(status) = daemon.try_wait().unwrap() {
                let log = fs::read_to_string(root.join(format!("{role}.log")));
                panic!("{role} ended with {status}: {}", log.unwrap_or_default());
            }
            root.join(format!("{role}.ready")).exists().then_some(())
        });
    }

    fn kill_daemon(&mut self) {
        let mut daemon = self.daemon.take().unwrap();
        daemon.kill().unwrap();
        daemon.wait().unwrap();
    }

    /// The original still runs under its first holder.
    fn assert_original(&self, typed: &[&str]) {
        let owner = self.owner.as_ref().unwrap();
        assert!(owner.root.is_current() && owner.holder.is_current());
        self.assert_program(typed);
    }

    /// The program was launched once and read each owner's line once.
    fn assert_program(&self, typed: &[&str]) {
        let launches = fs::read_to_string(self.path("launches")).unwrap();
        assert_eq!(launches, "launch\n", "the recipe ran again");
        let received = fs::read_to_string(self.path("received")).unwrap();
        assert_eq!(received.lines().collect::<Vec<_>>(), typed);
    }
}

impl Drop for Rehearsed {
    fn drop(&mut self) {
        if let Some(daemon) = &mut self.daemon {
            let _ = daemon.kill();
            let _ = daemon.wait();
        }
        // Only this rehearsal created these exact processes.
        for process in self
            .owner
            .iter()
            .flat_map(|owner| [&owner.holder, &owner.root])
        {
            if process.is_current() {
                unsafe { libc::kill(process.pid, libc::SIGKILL) };
            }
        }
    }
}

/// Play this process's part, if it was started for one.
fn act() -> bool {
    let Ok(role) = std::env::var(ROLE) else {
        return false;
    };
    let root = PathBuf::from(std::env::var_os(ROOT).unwrap());
    let paths = RuntimePaths::discover().unwrap();
    let proof = crate::daemon::new_host_session_proof().unwrap();
    let host = {
        let mut state = HostState::new(proof.clone());
        state.enable_holder_recovery();
        Arc::new(crate::host::state::HostLock::new(state))
    };
    if role.starts_with("contender") {
        refuse_a_second_owner(&host, &paths, &proof);
        return true;
    }
    let _lease = HostLease::acquire(&paths, &proof).unwrap();
    let receipts = root.join("rehearsal.json");
    match role.as_str() {
        "source" => leave_ready(&host, &proof, &root),
        "claimant-initializing" => {
            let admission = ReadyRehearsal::load(&receipts)
                .unwrap()
                .claim(&proof)
                .unwrap();
            park(&host);
            admission.begin_workspace_effects().unwrap();
            admission.begin_workspace_initialization().unwrap();
            // Everything committed, but the receipt that says so.
            let _services = initialize(&host, &paths);
            wait_to_be_killed(&root, &role);
        }
        "claimant-restoring" => {
            let admission = ReadyRehearsal::load(&receipts)
                .unwrap()
                .claim(&proof)
                .unwrap();
            park(&host);
            admission.begin_workspace_effects().unwrap();
            admission.begin_workspace_initialization().unwrap();
            let _services = initialize(&host, &paths);
            admission.finish_workspace_initialization().unwrap();
            admission.begin_workspace_restore().unwrap();
            grant(&host, &root, &role);
            wait_to_be_killed(&root, &role);
        }
        "selected-killed" | "selected-finishing" => {
            ReadyRehearsal::load(&receipts)
                .unwrap()
                .verify_selected_start()
                .unwrap();
            park(&host);
            let _services = initialize(&host, &paths);
            let original = grant(&host, &root, &role);
            if role == "selected-killed" {
                wait_to_be_killed(&root, &role);
            }
            assert_eq!(original.close_checked(true), TerminalCloseResult::Closed);
        }
        role => panic!("unknown role {role}"),
    }
    true
}

/// Start the original and leave it with its holder and a Ready checkpoint.
fn leave_ready(host: &SharedHost, proof: &HostSessionProof, root: &Path) {
    let recipe = LaunchRecipe {
        program: "/bin/sh".into(),
        arguments: vec![
            "-c".into(),
            "echo launch >> launches; : > received; \
             while IFS= read -r line; do printf '%s\\n' \"$line\" >> received; done"
                .into(),
        ],
        working_directory: root.to_owned(),
        environment: BTreeMap::new(),
        unset_environment: Default::default(),
    };
    let source = TerminalSession {
        id: TerminalId::new(),
        launch: recipe.clone(),
        continuity: TerminalContinuity::RelaunchAvailable {
            recipe,
            last_exit: None,
        },
        resume_hint: None,
        transcript_path: None,
        owned_codex_listener: None,
        recovery_origin: None,
        predecessor: None,
    };
    let id = source.id;
    spawn_terminal(host, 0, source, TerminalSpawnOptions::default()).unwrap();
    let owner = host.lock().unwrap().terminals[&id]
        .handle
        .holder_identity()
        .unwrap()
        .clone();
    fs::write(root.join("owner.json"), serde_json::to_vec(&owner).unwrap()).unwrap();
    eventually("the original to start", || root.join("received").exists());

    let capability = host
        .lock()
        .unwrap()
        .shutdown_preflight(Instant::now())
        .unwrap()
        .capability;
    let holders = holder_directory().unwrap();
    prepare_upgrade_with_carry_policy(
        host,
        capability,
        false,
        Some(&holders),
        true,
        Store::discover,
    )
    .unwrap();
    let (shutdown, _) = host.lock().unwrap().graceful_shutdown();
    super::super::finish_chat_shutdown(host).unwrap();
    for handle in shutdown {
        let _ = handle.shutdown();
    }
    let store = Store::discover().unwrap();
    assert_eq!(store.load().unwrap().unwrap().phase, Phase::Ready);
    let state = root.join("update");
    crate::secure_file::prepare_private_directory(&state).unwrap();
    ReadyRehearsal::new(&state, proof.clone(), &store.path)
        .unwrap()
        .save(&root.join("rehearsal.json"))
        .unwrap();
}

/// Take the original as an installed start does, without reaching it yet.
fn park(host: &SharedHost) {
    let store = Store::discover().unwrap();
    let checkpoint = store.load().unwrap().unwrap();
    let parked = stage_installed_carried_terminals(host, store, &checkpoint).unwrap();
    assert!(parked.is_some(), "the checkpoint lost its exact original");
    assert_eq!(
        host.lock()
            .unwrap()
            .parked_update_inventory()
            .unwrap()
            .len(),
        1
    );
    assert!(
        original(host).input(b"parked\n".to_vec()).is_err(),
        "a parked original accepts no input"
    );
}

fn original(host: &SharedHost) -> TerminalHandle {
    let state = host.lock().unwrap();
    assert_eq!(state.terminals.len(), 1);
    state.terminals.values().next().unwrap().handle.clone()
}

/// Open the workspace strictly while the original is parked. The services
/// stop when dropped.
fn initialize(host: &SharedHost, paths: &RuntimePaths) -> impl Sized + use<> {
    let (notifications, activity, record, durable) =
        super::super::initialize_serving_host(host, paths, false, true, false, Default::default())
            .unwrap();
    assert!(durable);
    (notifications, activity, record)
}

/// Promote the original, then prove it reads this daemon's input.
fn grant(host: &SharedHost, root: &Path, line: &str) -> TerminalHandle {
    host.lock().unwrap().grant_parked_update().unwrap();
    eventually("the original to be promoted", || {
        host.lock()
            .unwrap()
            .parked_update_promotions_confirmed()
            .unwrap()
    });
    let original = original(host);
    original.input(format!("{line}\n").into_bytes()).unwrap();
    eventually("the original to read its new owner's line", || {
        fs::read_to_string(root.join("received"))
            .unwrap()
            .lines()
            .any(|received| received == line)
    });
    original
}

/// While another daemon runs, the lease refuses this one, and the holder
/// refuses it even without asking the lease.
fn refuse_a_second_owner(host: &SharedHost, paths: &RuntimePaths, proof: &HostSessionProof) {
    assert!(HostLease::acquire(paths, proof).is_err());
    let store = Store::discover().unwrap();
    let checkpoint = store.load().unwrap().unwrap();
    let parked = stage_installed_carried_terminals(host, store, &checkpoint);
    // An empty answer would only say that the roster differed.
    assert!(parked.is_err(), "the holder did not refuse a second daemon");
    assert!(host.lock().unwrap().terminals.is_empty());
}

fn wait_to_be_killed(root: &Path, role: &str) -> ! {
    fs::write(root.join(format!("{role}.ready")), "").unwrap();
    thread::sleep(2 * EVENTUALLY);
    panic!("{role} was never killed");
}
