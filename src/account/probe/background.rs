//! Opportunistic routing probes and ownership of their short-lived children.

use std::{
    collections::BTreeSet,
    io::{self, Read, Write},
    os::{
        fd::{AsRawFd, FromRawFd},
        unix::{net::UnixStream, process::CommandExt},
    },
    sync::{Arc, Condvar, Mutex, MutexGuard},
};

use super::*;

const SPAWN_SHUTDOWN_WAIT: Duration = Duration::from_secs(2);
const PROBE_LAUNCHER: &str = "--internal-account-probe-launch";
const LAUNCH: &[u8] = b"1";

tokio::task_local! {
    static PROCESSES: Processes;
}

pub(super) fn prepare(
    account: &Account,
    cache: &Cache,
    program: PathBuf,
    key: Option<String>,
    ran: Option<String>,
    now: u64,
) -> Prepared {
    let Some(key) = key else {
        return Prepared::Done(Outcome::Busy);
    };
    // Do filesystem reads before taking the same home lock urgent readers
    // need. A racing read may make this pass redundant.
    if let Some(entry) = cache.load(now).remove(&key)
        && entry.inventory_observed_at == Some(entry.snapshot.observed_at)
        && crate::account::routing::fresh(&entry.snapshot, now)
    {
        let mut snapshot = entry.snapshot;
        snapshot.source = UsageSource::Cache;
        return Prepared::Done(answered(entry.identity, snapshot));
    }
    match cache.try_account_probe_lock(account, Some(&key)) {
        Ok(Some(lock)) if lock.has_home() => Prepared::Probe {
            program,
            key: Some(key),
            lock: Some(lock),
            fingerprint: None,
            ran,
        },
        _ => Prepared::Done(Outcome::Busy),
    }
}

pub(super) fn publishable(
    provider: Provider,
    identity: Option<&Identity>,
    snapshot: &UsageSnapshot,
    quota: Option<&AntigravityProbe>,
) -> bool {
    // That no plan pays for the work is a complete answer without figures.
    if snapshot.plan_unused() {
        return true;
    }
    if snapshot.status == UsageStatus::Unavailable || snapshot.unread_resets().is_some() {
        return false;
    }
    if snapshot.status == UsageStatus::NeedsLogin {
        return true;
    }
    if provider == Provider::Antigravity {
        return quota.is_some_and(|quota| quota.quota_complete && quota.sign_in.is_some());
    }
    crate::account::resets::may_act_for(identity, identity)
}

#[derive(Clone, Default)]
pub struct BackgroundProbes {
    state: Arc<Mutex<RefreshState>>,
}

#[derive(Default)]
struct RefreshState {
    closed: bool,
    active: Option<Processes>,
}

struct Active {
    processes: Processes,
}

impl Drop for Active {
    fn drop(&mut self) {
        self.processes.close();
    }
}

impl BackgroundProbes {
    fn lock(&self) -> MutexGuard<'_, RefreshState> {
        self.state.lock().unwrap_or_else(|error| error.into_inner())
    }

    fn start(&self) -> Option<Active> {
        let mut state = self.lock();
        if state.closed
            || state
                .active
                .as_ref()
                .is_some_and(|active| !active.is_finished())
        {
            return None;
        }
        let processes = Processes::default();
        state.active = Some(processes.clone());
        Some(Active { processes })
    }

    /// Take one opportunistic reading. The daemon supplies a dedicated runtime
    /// whose blocking workers stay alive for the duration of a probe.
    pub async fn run(&self, account: Account, cache: Cache) -> Outcome {
        self.run_with_timeout(account, cache, ROUTING_TIMEOUT).await
    }

    async fn run_with_timeout(&self, account: Account, cache: Cache, timeout: Duration) -> Outcome {
        let Some(active) = self.start() else {
            return Outcome::Busy;
        };
        let second_home = second_home(&account, &|name| std::env::var(name).ok());
        let deadline = Instant::now() + timeout;
        PROCESSES
            .scope(active.processes.clone(), async move {
                let refresh = async {
                    let Some(key) = tokio::task::spawn_blocking({
                        let account = account.clone();
                        move || account.cache_key()
                    })
                    .await
                    .ok()
                    .flatten() else {
                        return Outcome::Busy;
                    };
                    let key = Arc::<str>::from(key);
                    if !no_routing_intent(&cache, &key).await {
                        return Outcome::Busy;
                    }
                    tokio::select! {
                        outcome = run_reading(
                            account,
                            Some(cache.clone()),
                            Reuse::Background,
                            second_home,
                            Some(deadline),
                        ) => outcome,
                        () = wait_for_routing(&cache, &key) => Outcome::Busy,
                    }
                };
                tokio::time::timeout_at(deadline, refresh)
                    .await
                    .unwrap_or_else(|_| {
                        Outcome::Failed("Account usage did not refresh in time".into())
                    })
            })
            .await
    }

    /// Close admission and signal existing groups. An unfinished spawn gets
    /// a short grace period to kill its group before the daemon can exit.
    pub fn shutdown(&self) {
        let processes = {
            let mut state = self.lock();
            state.closed = true;
            state.active.clone()
        };
        if let Some(processes) = processes {
            processes.close();
            processes.wait_for_spawns();
        }
    }

    pub fn is_closed(&self) -> bool {
        self.lock().closed
    }
}

async fn no_routing_intent(cache: &Cache, key: &Arc<str>) -> bool {
    let cache = cache.clone();
    let key = Arc::clone(key);
    tokio::task::spawn_blocking(move || {
        cache
            .routing_intent(&key, libc::LOCK_EX | libc::LOCK_NB)
            .is_ok_and(|lock| lock.is_some())
    })
    .await
    .unwrap_or(false)
}

async fn wait_for_routing(cache: &Cache, key: &Arc<str>) {
    loop {
        tokio::time::sleep(Duration::from_millis(100)).await;
        if !no_routing_intent(cache, key).await {
            return;
        }
    }
}

#[derive(Default)]
struct State {
    closed: bool,
    spawning: usize,
    groups: BTreeSet<i32>,
    #[cfg(test)]
    before_spawn: Option<Box<dyn FnOnce() + Send>>,
    #[cfg(test)]
    after_spawn: Option<AfterSpawn>,
}

#[cfg(test)]
type AfterSpawn = Box<dyn FnOnce(&mut Child) + Send>;

#[derive(Default)]
struct Registry {
    state: Mutex<State>,
    spawn_finished: Condvar,
}

#[derive(Clone, Default)]
pub(super) struct Processes(Arc<Registry>);

impl Processes {
    fn lock(&self) -> MutexGuard<'_, State> {
        self.0
            .state
            .lock()
            .unwrap_or_else(|error| error.into_inner())
    }

    fn is_finished(&self) -> bool {
        let state = self.lock();
        state.closed && state.spawning == 0
    }

    fn close(&self) {
        let mut state = self.lock();
        state.closed = true;
        // Keep the lock until after signaling so the owners cannot reap
        // their leaders and release the group IDs in the meantime.
        for id in std::mem::take(&mut state.groups) {
            kill_group(id);
        }
    }

    fn wait_for_spawns(&self) {
        drop(
            self.0
                .spawn_finished
                .wait_timeout_while(self.lock(), SPAWN_SHUTDOWN_WAIT, |state| state.spawning > 0),
        );
    }

    pub(super) fn spawn(&self, command: &Command, piped_stdin: bool) -> io::Result<Child> {
        let (mut launcher, mut parent, peer) = launcher(command, piped_stdin)?;
        let mut state = self.lock();
        if state.closed {
            return Err(io::Error::from(io::ErrorKind::Interrupted));
        }
        state.spawning += 1;
        #[cfg(test)]
        let (before_spawn, after_spawn) = (state.before_spawn.take(), state.after_spawn.take());
        drop(state);

        #[cfg(test)]
        if let Some(hook) = before_spawn {
            hook();
        }
        let spawned = launcher.spawn();
        drop(peer);
        #[cfg(test)]
        let spawned = spawned.map(|mut child| {
            if let Some(hook) = after_spawn {
                hook(&mut child);
            }
            child
        });

        let mut state = self.lock();
        state.spawning -= 1;
        self.0.spawn_finished.notify_all();
        let child = spawned?;
        let id = child.id().expect("a new launcher has not been reaped") as i32;
        if state.closed {
            kill_group(id);
            drop(state);
            return Err(io::Error::from(io::ErrorKind::Interrupted));
        }
        state.groups.insert(id);
        let released = parent.write_all(LAUNCH);
        drop(state);
        // Successful exec closes the helper's control FD. Keep the account
        // lease and unreaped group until exec reports success or failure.
        match released.and_then(|()| exec_result(&mut parent)) {
            Ok(()) => Ok(child),
            Err(error) => {
                self.kill(id);
                Err(error)
            }
        }
    }

    pub(super) fn kill(&self, id: i32) {
        let mut state = self.lock();
        if state.groups.remove(&id) {
            kill_group(id);
        }
    }
}

pub(super) fn current() -> Option<Processes> {
    PROCESSES.try_with(Clone::clone).ok()
}

// Start an inert group leader. Command::spawn can finish exec after shutdown's
// deadline. Only an already registered leader may execute the provider.
fn launcher(command: &Command, piped_stdin: bool) -> io::Result<(Command, UnixStream, UnixStream)> {
    let original = command.as_std();
    let (parent_socket, peer_socket) = UnixStream::pair()?;
    parent_socket.set_write_timeout(Some(Duration::from_millis(10)))?;
    let peer = peer_socket.as_raw_fd();
    #[cfg(not(test))]
    let mut launch = {
        #[cfg(target_os = "linux")]
        let executable = PathBuf::from("/proc/self/exe");
        #[cfg(not(target_os = "linux"))]
        let executable = std::env::current_exe()?;
        let mut launch = Command::new(executable);
        launch.args([PROBE_LAUNCHER, &peer.to_string()]);
        launch
    };
    #[cfg(test)]
    let mut launch = {
        let mut launch = Command::new("/usr/bin/python3");
        launch.args([
            "-I", "-S", "-c",
            "import os, sys\nfd = int(sys.argv[1])\nif os.read(fd, 1) == b'1':\n os.close(fd)\n os.execvp(sys.argv[2], sys.argv[2:])",
            &peer.to_string(),
        ]);
        launch
    };
    launch.arg(original.get_program()).args(original.get_args());
    for (key, value) in original.get_envs() {
        match value {
            Some(value) => launch.env(key, value),
            None => launch.env_remove(key),
        };
    }
    if let Some(directory) = original.get_current_dir() {
        launch.current_dir(directory);
    }
    launch
        .stdin(if piped_stdin {
            Stdio::piped()
        } else {
            Stdio::null()
        })
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .process_group(0)
        .kill_on_drop(true);
    // SAFETY: peer stays open until spawn returns. The hook does only
    // async-signal-safe descriptor and parent-death setup.
    unsafe {
        #[cfg(target_os = "linux")]
        let parent = libc::getpid();
        launch.pre_exec(move || {
            crate::daemon::seal_inherited_descriptors()?;
            if libc::fcntl(peer, libc::F_SETFD, 0) < 0 {
                return Err(io::Error::last_os_error());
            }
            #[cfg(target_os = "linux")]
            {
                if libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGKILL) != 0 {
                    return Err(io::Error::last_os_error());
                }
                if libc::getppid() != parent {
                    return Err(io::Error::from_raw_os_error(libc::ECHILD));
                }
            }
            Ok(())
        });
    }
    Ok((launch, parent_socket, peer_socket))
}

fn exec_result(parent: &mut UnixStream) -> io::Result<()> {
    let mut errno = [0; size_of::<i32>()];
    let count = loop {
        match parent.read(&mut errno) {
            Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
            result => break result?,
        }
    };
    if count == 0 {
        return Ok(());
    }
    parent.read_exact(&mut errno[count..])?;
    Err(io::Error::from_raw_os_error(i32::from_ne_bytes(errno)))
}

/// Internal cagentsd entry point, before it opens daemon state.
pub fn run_probe_launcher() -> Option<std::process::ExitCode> {
    let mut args = std::env::args_os().skip(1);
    if args.next()?.as_os_str() != PROBE_LAUNCHER {
        return None;
    }
    let run = || -> io::Result<()> {
        let fd = args
            .next()
            .and_then(|arg| arg.to_str()?.parse::<libc::c_int>().ok())
            .filter(|fd| *fd > libc::STDERR_FILENO)
            .ok_or(io::ErrorKind::InvalidInput)?;
        crate::descriptor::validate_connected_unix_stream(fd)?;
        // SAFETY: the helper owns the inherited control socket, validated above.
        let mut peer = unsafe { UnixStream::from_raw_fd(fd) };
        peer.set_read_timeout(Some(ROUTING_TIMEOUT))?;
        let mut permission = [0; LAUNCH.len()];
        peer.read_exact(&mut permission)?;
        if permission != LAUNCH {
            return Err(io::Error::from(io::ErrorKind::Interrupted));
        }
        // SAFETY: the descriptor belongs to this socket. Provider exec
        // closes it, so the parent sees EOF only once the launch is settled.
        if unsafe { libc::fcntl(fd, libc::F_SETFD, libc::FD_CLOEXEC) } < 0 {
            return Err(io::Error::last_os_error());
        }
        let program = args.next().ok_or(io::ErrorKind::InvalidInput)?;
        let error = std::process::Command::new(program).args(args).exec();
        peer.write_all(&error.raw_os_error().unwrap_or(libc::EIO).to_ne_bytes())
    };
    let _ = run();
    Some(std::process::ExitCode::FAILURE)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    fn waiting_command() -> Command {
        let mut command = Command::new("/bin/sh");
        command
            .args(["-c", "/bin/sleep 30 & printf 'ready\n'; wait"])
            .stdout(Stdio::piped());
        command
    }

    #[tokio::test]
    async fn daemon_shutdown_kills_a_running_probe_and_its_helper() {
        let probes = BackgroundProbes::default();
        let active = probes.start().unwrap();
        let mut group = PROCESSES
            .scope(active.processes.clone(), Group::spawn(waiting_command()))
            .await
            .unwrap();
        let mut stdout = BufReader::new(group.stdout().unwrap());
        let mut line = String::new();
        tokio::time::timeout(Duration::from_secs(5), stdout.read_line(&mut line))
            .await
            .expect("the provider forked a helper")
            .unwrap();
        assert_eq!(line, "ready\n");
        probes.shutdown();
        assert_eq!(
            tokio::time::timeout(Duration::from_secs(5), stdout.read_line(&mut line))
                .await
                .expect("the entire group closed the output pipe")
                .unwrap(),
            0
        );
        group.wait().await.unwrap();
    }

    #[tokio::test]
    async fn a_launcher_returning_after_shutdown_cannot_start_the_provider() {
        let probes = BackgroundProbes::default();
        let active = probes.start().unwrap();
        let (spawned, stdout) = tokio::sync::oneshot::channel();
        let (resume, paused) = std::sync::mpsc::channel();
        active.processes.lock().after_spawn = Some(Box::new(move |child| {
            if let Some(stdout) = child.stdout.take()
                && spawned.send(stdout).is_ok()
            {
                let _ = paused.recv();
            }
        }));
        let spawning = tokio::spawn(
            PROCESSES.scope(active.processes.clone(), Group::spawn(waiting_command())),
        );
        let mut stdout = BufReader::new(
            tokio::time::timeout(Duration::from_secs(5), stdout)
                .await
                .expect("the launcher spawned")
                .unwrap(),
        );
        let mut line = String::new();
        let shutdown = tokio::task::spawn_blocking({
            let probes = probes.clone();
            move || probes.shutdown()
        });
        tokio::time::timeout(SPAWN_SHUTDOWN_WAIT + Duration::from_secs(2), shutdown)
            .await
            .expect("shutdown must finish before the launcher returns")
            .unwrap();
        resume.send(()).unwrap();
        assert!(spawning.await.unwrap().is_err());
        assert_eq!(
            tokio::time::timeout(Duration::from_secs(5), stdout.read_line(&mut line))
                .await
                .unwrap()
                .unwrap(),
            0,
            "the provider ran without launch permission"
        );
        assert!(
            PROCESSES
                .scope(active.processes.clone(), Group::spawn(waiting_command()))
                .await
                .is_err()
        );
        drop(active);
        assert!(probes.start().is_none());
    }

    #[tokio::test]
    async fn daemon_shutdown_is_bounded_while_spawn_is_stuck() {
        let probes = BackgroundProbes::default();
        let active = probes.start().unwrap();
        let (entered, waiting) = tokio::sync::oneshot::channel();
        let (resume, paused) = std::sync::mpsc::channel();
        active.processes.lock().before_spawn = Some(Box::new(move || {
            let _ = entered.send(());
            let _ = paused.recv();
        }));
        let spawning = tokio::spawn(
            PROCESSES.scope(active.processes.clone(), Group::spawn(waiting_command())),
        );
        tokio::time::timeout(Duration::from_secs(5), waiting)
            .await
            .unwrap()
            .unwrap();

        let shutdown = tokio::task::spawn_blocking({
            let probes = probes.clone();
            move || {
                // A timed-out probe still owns its unfinished spawn.
                drop(active);
                assert!(probes.start().is_none());
                probes.shutdown();
            }
        });
        tokio::time::timeout(SPAWN_SHUTDOWN_WAIT + Duration::from_secs(2), shutdown)
            .await
            .expect("shutdown must finish while spawn is still blocked")
            .unwrap();
        assert!(probes.is_closed());

        resume.send(()).unwrap();
        assert!(spawning.await.unwrap().is_err());
    }

    #[test]
    fn failed_and_preempted_background_reads_leave_routing_admitted() {
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .thread_keep_alive(ROUTING_TIMEOUT * 2)
            .build()
            .unwrap()
            .block_on(exercise_background_routing());
    }

    async fn exercise_background_routing() {
        const ROOT: &str = "CAGENTS_TEST_BACKGROUND_PROBE_ROOT";
        let Some(root) = std::env::var_os(ROOT).map(PathBuf::from) else {
            let directory = tempfile::tempdir().unwrap();
            let root = directory.path();
            let mut child = Command::new(std::env::current_exe().unwrap());
            child
                .args([
                    "--exact",
                    "account::probe::background::tests::failed_and_preempted_background_reads_leave_routing_admitted",
                ])
                .env(ROOT, root)
                .env("HOME", root)
                .env("CODEX_HOME", root.join("codex-home"))
                .env("XDG_CONFIG_HOME", root.join("config"))
                .env("XDG_DATA_HOME", root.join("data"))
                .env("XDG_CACHE_HOME", root.join("cache"))
                .env("XDG_RUNTIME_DIR", root.join("runtime"))
                .env("TMPDIR", root)
                .kill_on_drop(true);
            assert!(
                tokio::time::timeout(Duration::from_secs(40), child.status())
                    .await
                    .unwrap()
                    .unwrap()
                    .success()
            );
            return;
        };
        let program = root.join("codex");
        std::fs::write(&program, r#"#!/bin/sh
if [ -f "$CODEX_HOME/fail" ]; then exit 3; fi
if [ -f "$CODEX_HOME/hold" ]; then
    : > "$CODEX_HOME/started"
    exec /bin/sleep 30
fi
while IFS= read -r request; do
    case "$request" in
        *'"method":"initialize"'*) printf '%s\n' '{"id":1,"result":{}}' ;;
        *'"method":"account/read"'*) printf '%s\n' '{"id":2,"result":{"account":{"type":"chatgpt","email":"codex@example.invalid","planType":"plus"}}}' ;;
        *'"method":"account/rateLimits/read"'*) printf '%s\n' '{"id":3,"result":{"ordinaryUsageAllowed":true}}' ;;
        *'"method":"model/list"'*) printf '%s\n' '{"id":4,"result":{"data":[]}}' ;;
        *'"method":"config/read"'*) printf '%s\n' '{"id":5,"result":{}}' ;;
    esac
done
"#).unwrap();
        std::fs::set_permissions(&program, std::fs::Permissions::from_mode(0o700)).unwrap();
        set_fixture_search_path(root.clone().into_os_string());
        let account = Account::system(Provider::Codex);
        let home = account.resolved_home().unwrap();
        std::fs::create_dir(&home).unwrap();
        let cache = Cache::at(root.join("usage"));
        let failed = home.join("fail");
        std::fs::write(&failed, "").unwrap();
        let probes = BackgroundProbes::default();
        assert!(matches!(
            probes.run(account.clone(), cache.clone()).await,
            Outcome::Failed(_)
        ));
        std::fs::remove_file(&failed).unwrap();

        let hold = home.join("hold");
        std::fs::write(&hold, "").unwrap();
        let routing = async {
            tokio::time::timeout(Duration::from_secs(5), async {
                while !home.join("started").exists() {
                    tokio::time::sleep(Duration::from_millis(10)).await;
                }
            })
            .await
            .expect("the background read started");
            std::fs::remove_file(hold).unwrap();
            run_for_routing(account.clone(), cache.clone()).await
        };
        let (background, routing) =
            tokio::join!(probes.run(account.clone(), cache.clone()), routing);
        assert!(matches!(background, Outcome::Busy));
        assert!(
            matches!(routing, Outcome::Answered { snapshot, .. } if snapshot.status == UsageStatus::Ok)
        );

        let cache = Cache::at(root.join("timeout-usage"));
        let hold = home.join("hold");
        std::fs::remove_file(home.join("started")).unwrap();
        std::fs::write(&hold, "").unwrap();
        assert!(matches!(
            probes
                .run_with_timeout(account.clone(), cache.clone(), Duration::from_secs(2))
                .await,
            Outcome::Failed(failure) if failure.message == "Account usage did not refresh in time"
        ));
        assert!(home.join("started").exists());
        std::fs::remove_file(hold).unwrap();
        assert!(
            matches!(run_for_routing(account, cache).await, Outcome::Answered { snapshot, .. }
                if snapshot.status == UsageStatus::Ok)
        );
    }
}
